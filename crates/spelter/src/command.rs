//! Commands with content-based caching. The command runs at apply time.
//! Input paths are relative to the command's working directory.

use crate::{Output, Scope};
#[cfg(not(spelter_function))]
use ring::digest::{self, Context, SHA256};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// An executable and its arguments, without implicit shell expansion.
/// Its arguments are public configuration and are persisted in state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Command {
    program: String,
    args: Vec<String>,
    cwd: PathBuf,
    inputs: Vec<PathBuf>,
    memo: bool,
    output: Option<PathBuf>,
}

/// The file or directory produced by a successful build.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Artifact {
    /// Output path relative to the process or absolute if configured that way.
    pub path: PathBuf,
    /// Digest of the output contents and their relative paths.
    pub digest: String,
}

#[cfg(not(spelter_function))]
impl Artifact {
    /// Pin an existing build output, including its location, before planning.
    pub fn from_path(path: impl AsRef<std::path::Path>) -> crate::Result<Self> {
        let path = std::path::absolute(path)?;
        Ok(Self {
            digest: digest(&path)?,
            path,
        })
    }

    /// Read and authenticate the same bytes. Opening the path a second time
    /// after a digest check would allow a concurrent build to change them.
    pub fn read_file(&self) -> crate::Result<Vec<u8>> {
        if !self.path.is_file() {
            return Err(crate::Error::invalid(format!(
                "expected an artifact file at {}",
                self.path.display()
            )));
        }
        let mut contents = Vec::new();
        let actual = hash_tree(&self.path, |_, bytes| contents.extend_from_slice(bytes))?;
        if actual != self.digest {
            return Err(crate::Error::conflict(format!(
                "artifact changed since it was pinned at {}",
                self.path.display()
            )));
        }
        Ok(contents)
    }

    /// Read a directory as relative paths and bytes. Only release the bytes
    /// that actually passed the digest check, even if a build runs concurrently.
    pub fn read_dir(&self) -> crate::Result<std::collections::BTreeMap<PathBuf, Vec<u8>>> {
        if !self.path.is_dir() {
            return Err(crate::Error::invalid(format!(
                "expected an artifact directory at {}",
                self.path.display()
            )));
        }
        let mut files = std::collections::BTreeMap::new();
        let actual = hash_tree(&self.path, |file, bytes| {
            let path = file.strip_prefix(&self.path).expect("inside artifact");
            let contents: &mut Vec<u8> = files.entry(path.to_owned()).or_default();
            contents.extend_from_slice(bytes);
        })?;
        if actual != self.digest {
            return Err(crate::Error::conflict(format!(
                "artifact changed since it was pinned at {}",
                self.path.display()
            )));
        }
        Ok(files)
    }

    /// SHA-256 of a byte sequence, for providers that compare file contents.
    pub fn content_digest(bytes: impl AsRef<[u8]>) -> String {
        hex(digest::digest(&SHA256, bytes.as_ref()))
    }

    /// The digest on disk, or None if the output has been removed.
    pub fn current_digest(&self) -> crate::Result<Option<String>> {
        self.path
            .try_exists()?
            .then(|| digest(&self.path))
            .transpose()
    }

    /// Check that the recorded file or directory still has its built contents.
    pub fn is_current(&self) -> crate::Result<bool> {
        Ok(self.current_digest()?.as_ref() == Some(&self.digest))
    }
}

impl Command {
    /// By default, hash non-ignored files under the working directory plus
    /// the nearest dependency lockfile. Explicit inputs replace this set.
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: vec![],
            cwd: ".".into(),
            inputs: vec![],
            memo: true,
            output: None,
        }
    }
    /// Add one literal argument.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }
    /// Set the working directory.
    pub fn cwd(mut self, path: impl Into<PathBuf>) -> Self {
        self.cwd = path.into();
        self
    }
    /// Include a file or directory in the input digest. Keep outputs outside these paths.
    pub fn input(mut self, path: impl Into<PathBuf>) -> Self {
        self.inputs.push(path.into());
        self
    }

    /// Disable caching to run the command on every deploy.
    pub fn memo(mut self, enabled: bool) -> Self {
        self.memo = enabled;
        self
    }

    /// Run for side effects, without persisting stdout or stderr.
    pub fn exec(self, cx: &Scope, id: &str) -> Output<()> {
        self.register(cx, id).map(|_| ())
    }

    /// Require and hash the output. A missing or changed artifact invalidates the cache.
    pub fn build(mut self, cx: &Scope, id: &str, output: impl Into<PathBuf>) -> Output<Artifact> {
        self.output = Some(output.into());
        self.register(cx, id)
            .try_map(|result| result.ok_or_else(|| crate::Error::invalid("missing build result")))
    }

    #[cfg(spelter_function)]
    fn register(self, _: &Scope, _: &str) -> Output<Option<Artifact>> {
        Output::literal(None)
    }

    #[cfg(not(spelter_function))]
    fn register(self, cx: &Scope, id: &str) -> Output<Option<Artifact>> {
        let memo = self.memo;
        let artifact = self.output.as_ref().map(|p| self.cwd.join(p));
        let input = Output::compute(move || {
            let cmd = self.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let hashes = if !cmd.memo {
                        Vec::new()
                    } else if cmd.inputs.is_empty() {
                        vec![cmd.workspace_digest()?]
                    } else {
                        cmd.inputs
                            .iter()
                            .map(|p| digest(&cmd.cwd.join(p)))
                            .collect::<crate::Result<Vec<_>>>()?
                    };
                    Ok((cmd, hashes))
                })
                .await
                .map_err(|e| crate::Error::msg(e.to_string()))?
            }
        });
        let result = cx.action(id, input, |(cmd, _): (Self, Vec<String>)| async move {
            tokio::task::spawn_blocking(move || cmd.run())
                .await
                .map_err(|e| crate::Error::msg(e.to_string()))?
        });
        if !memo {
            cx.check_action(id, |_| Ok(false));
        } else if let Some(path) = artifact {
            cx.check_action(id, move |output| {
                let Ok(saved) = serde_json::from_value::<Artifact>(output.clone()) else {
                    return Ok(false);
                };
                Ok(saved.path == path && saved.is_current()?)
            });
        }
        result
    }

    #[cfg(not(spelter_function))]
    fn workspace_digest(&self) -> crate::Result<String> {
        let root = self.cwd.canonicalize()?;
        let output = self.output.as_ref().map(|p| root.join(p));
        let state =
            std::env::var_os("SPELTER_DIR").and_then(|p| PathBuf::from(p).canonicalize().ok());
        let walker = ignore::WalkBuilder::new(&root)
            .hidden(false)
            .require_git(false)
            .git_global(false)
            .git_exclude(false)
            .ignore(false)
            .filter_entry(move |entry| {
                entry.depth() == 0
                    || (entry.file_name() != ".git"
                        && entry.file_name() != ".spelter"
                        && Some(entry.path()) != output.as_deref()
                        && Some(entry.path()) != state.as_deref())
            })
            .build();
        let mut files = Vec::new();
        for entry in walker {
            let entry = entry.map_err(|e| crate::Error::msg(e.to_string()))?;
            if entry.file_type().is_some_and(|ty| ty.is_file()) {
                files.push(entry.into_path());
            }
        }
        files.sort();
        let mut hash = Context::new(&SHA256);
        for file in files {
            let name = file
                .strip_prefix(&root)
                .expect("file inside working directory")
                .as_os_str()
                .as_encoded_bytes();
            hash.update(&(name.len() as u64).to_le_bytes());
            hash.update(name);
            hash.update(digest(&file)?.as_bytes());
        }
        const LOCKS: &[&str] = &[
            "Cargo.lock",
            "pnpm-lock.yaml",
            "yarn.lock",
            "package-lock.json",
            "bun.lock",
            "bun.lockb",
            "uv.lock",
            "poetry.lock",
            "go.sum",
        ];
        if let Some(lock) = root
            .ancestors()
            .flat_map(|dir| LOCKS.iter().map(move |name| dir.join(name)))
            .find(|path| path.is_file())
        {
            hash.update(b"lockfile");
            hash.update(digest(&lock)?.as_bytes());
        }
        Ok(hex(hash.finish()))
    }

    #[cfg(not(spelter_function))]
    fn run(self) -> crate::Result<Option<Artifact>> {
        let status = std::process::Command::new(&self.program)
            .args(self.args)
            .current_dir(&self.cwd)
            .status()?;
        if !status.success() {
            return Err(crate::Error::msg(format!(
                "{} exited with {status}",
                self.program
            )));
        }
        self.output
            .map(|output| {
                let path = self.cwd.join(output);
                Ok(Artifact {
                    digest: digest(&path)?,
                    path,
                })
            })
            .transpose()
    }
}

#[cfg(not(spelter_function))]
fn digest(path: &std::path::Path) -> crate::Result<String> {
    hash_tree(path, |_, _| {})
}

#[cfg(not(spelter_function))]
fn hash_tree(
    path: &std::path::Path,
    mut capture: impl FnMut(&std::path::Path, &[u8]),
) -> crate::Result<String> {
    use std::{fs, io::Read, path::Path};
    fn walk(
        path: &Path,
        hasher: &mut Context,
        capture: &mut impl FnMut(&Path, &[u8]),
    ) -> crate::Result<()> {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| crate::Error::msg(format!("reading {}: {e}", path.display())))?;
        if meta.is_dir() {
            hasher.update(b"d");
            let mut names = fs::read_dir(path)?
                .map(|e| e.map(|e| e.file_name()))
                .collect::<std::io::Result<Vec<_>>>()?;
            names.sort();
            for name in names {
                let bytes = name.as_encoded_bytes();
                hasher.update(&(bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
                walk(&path.join(name), hasher, capture)?;
            }
            hasher.update(&0u64.to_le_bytes());
        } else if meta.is_file() {
            hasher.update(b"f");
            hasher.update(&meta.len().to_le_bytes());
            let mut file = fs::File::open(path)?;
            let mut buffer = [0; 8192];
            capture(path, &[]);
            loop {
                let len = file.read(&mut buffer)?;
                if len == 0 {
                    break;
                }
                hasher.update(&buffer[..len]);
                capture(path, &buffer[..len]);
            }
        } else {
            return Err(crate::Error::invalid(format!(
                "expected a regular file or directory at {}",
                path.display()
            )));
        }
        Ok(())
    }
    let mut hasher = Context::new(&SHA256);
    walk(path, &mut hasher, &mut capture)?;
    Ok(hex(hasher.finish()))
}

#[cfg(not(spelter_function))]
fn hex(digest: digest::Digest) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}
