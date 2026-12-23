use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{Error, Result};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use serde::Deserialize;

/// Compiles the workload without the deployment engine, CLI or provider
/// clients.
pub const RUNTIME_FLAGS: [&str; 2] = ["--cfg", "spelter_function"];

/// A build in its own process group, killed whole if the future waiting for it
/// is dropped, so cargo and its compilers do not keep running and holding the
/// build lock.
pub struct Build {
    child: Option<tokio::process::Child>,
    unwaited_group: Option<u32>,
}

impl Build {
    /// Set its pipes first.
    pub fn start(mut command: tokio::process::Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        command.process_group(0);
        command.kill_on_drop(true);
        let child = command.spawn()?;
        Ok(Self {
            unwaited_group: child.id(),
            child: Some(child),
        })
    }

    /// Wait for the build and collect its pipe output.
    pub async fn output(mut self) -> std::io::Result<std::process::Output> {
        let child = self.child.take().expect("a build is waited for once");
        let output = child.wait_with_output().await?;
        self.unwaited_group = None;
        Ok(output)
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self
            .unwaited_group
            .and_then(|id| rustix::process::Pid::from_raw(id as i32))
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

/// The packages and binary targets of one locked Cargo workspace.
#[derive(Deserialize)]
pub struct CargoWorkspace {
    packages: Vec<Package>,
    workspace_root: PathBuf,
    target_directory: PathBuf,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
    name: String,
    #[serde(rename = "required-features", default)]
    features: Vec<String>,
}

impl CargoWorkspace {
    /// Without resolving or compiling dependencies.
    pub async fn discover(mut cargo: Command) -> Result<Self> {
        spelter_core::cargo_environment(&mut cargo);
        let output = tokio::process::Command::from(cargo)
            .args(["metadata", "--locked", "--no-deps", "--format-version=1"])
            .kill_on_drop(true)
            .output()
            .await?;
        if !output.status.success() {
            return Err(Error::invalid(format!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Keep Cargo's default location. Partition custom cache roots by the
    /// absolute workspace path, and keep that choice stable when a dev session
    /// re-enters Cargo.
    pub fn target_directory(&self) -> PathBuf {
        if self.target_directory == self.workspace_root.join("target") {
            return self.target_directory.clone();
        }
        let key =
            crate::Artifact::content_digest(self.workspace_root.as_os_str().as_encoded_bytes());
        let scope = PathBuf::from("spelter").join(key);
        if self.target_directory.ends_with(&scope) {
            self.target_directory.clone()
        } else {
            self.target_directory.join(scope)
        }
    }

    /// Build a deployable binary with this workspace's isolated outputs and
    /// [RUNTIME_FLAGS]. Set tool, target and features separately.
    pub fn runtime_build(&self, command: &mut Command) {
        spelter_core::cargo_environment(command);
        spelter_core::cargo_output_directory(command, &self.target_directory());
        // Cargo uses only the first source of rustflags (encoded, plain, target, build).
        // https://doc.rust-lang.org/cargo/reference/config.html#buildrustflags
        if let Ok(encoded) = std::env::var("CARGO_ENCODED_RUSTFLAGS") {
            let mut flags: Vec<&str> = encoded
                .split('\x1f')
                .filter(|flag| !flag.is_empty())
                .collect();
            flags.extend(RUNTIME_FLAGS);
            command.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));
        } else if let Ok(flags) = std::env::var("RUSTFLAGS") {
            command.env("RUSTFLAGS", format!("{flags} {}", RUNTIME_FLAGS.join(" ")));
        } else {
            let existing = std::env::var("CARGO_BUILD_RUSTFLAGS").unwrap_or_default();
            command.env(
                "CARGO_BUILD_RUSTFLAGS",
                format!("{existing} {}", RUNTIME_FLAGS.join(" ")).trim(),
            );
        }
    }

    fn binaries<'a>(&'a self, name: &'a OsStr) -> impl Iterator<Item = (&'a Package, &'a Target)> {
        self.packages.iter().flat_map(move |package| {
            package.targets.iter().filter_map(move |target| {
                (target.kind.iter().any(|k| k == "bin") && OsStr::new(&target.name) == name)
                    .then_some((package, target))
            })
        })
    }

    /// The package that owns binary `name`. Scope builds to it so a virtual
    /// manifest does not unify unrelated members' features.
    pub fn package_for_binary(&self, name: &str) -> Result<String> {
        let mut matches = self.binaries(OsStr::new(name));
        match (matches.next(), matches.next()) {
            (Some((package, _)), None) => Ok(package.name.clone()),
            (None, _) => Err(Error::invalid(format!("no Cargo binary named {name:?}"))),
            _ => Err(Error::invalid(format!(
                "multiple packages provide the {name:?} binary. Select a package explicitly"
            ))),
        }
    }

    /// Re-enter the running stack with its launcher or Cargo target.
    pub fn command(&self, tool: impl Fn(&OsStr) -> Command) -> Result<Command> {
        if let Some(launcher) = env::var_os("SPELTER_CARGO_LAUNCHER") {
            return Ok(tool(&launcher));
        }
        let (mut cargo, _) = self.stack_cargo(tool, "run")?;
        cargo.arg("--");
        Ok(cargo)
    }

    fn stack_cargo(
        &self,
        tool: impl Fn(&OsStr) -> Command,
        action: &str,
    ) -> Result<(Command, String)> {
        let executable = env::current_exe()?;
        let stem = executable.file_stem().unwrap_or_default().to_string_lossy();
        let stem = stem.strip_suffix(" (deleted)").unwrap_or(&stem);
        let mut matches = self.binaries(OsStr::new(stem));
        let (Some((package, target)), None) = (matches.next(), matches.next()) else {
            return Err(Error::invalid(
                "cannot identify this stack's Cargo target. Run cargo spelter dev",
            ));
        };
        let mut cargo = tool(OsStr::new("cargo"));
        spelter_core::cargo_output_directory(&mut cargo, &self.target_directory());
        cargo.args([action, "--quiet", "--locked"]);
        if action == "build" {
            cargo.arg("--message-format=json-render-diagnostics");
        }
        cargo
            .arg("--manifest-path")
            .arg(&package.manifest_path)
            .arg("--bin")
            .arg(&target.name);
        for feature in &target.features {
            cargo.arg("--features").arg(feature);
        }
        Ok((cargo, target.name.clone()))
    }

    /// Compile the stack binary without running it and return its path. Runs as
    /// a [`Build`], and dropping the future stops it.
    pub async fn compile_stack(&self, tool: impl Fn(&OsStr) -> Command) -> Result<PathBuf> {
        if let Some(launcher) = env::var_os("SPELTER_CARGO_LAUNCHER") {
            let mut command = tokio::process::Command::from(tool(&launcher));
            command
                .arg("dev")
                .env("SPELTER_BUILD_ONLY", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            let output = Build::start(command)?.output().await?;
            if !output.status.success() {
                return Err(Error::msg(format!(
                    "local build exited with {}",
                    output.status
                )));
            }
            let path = String::from_utf8(output.stdout)
                .map_err(|_| Error::invalid("launcher returned a non-UTF-8 binary path"))?;
            let path = path.trim();
            if path.is_empty() {
                return Err(Error::invalid("launcher did not report a binary path"));
            }
            return Ok(PathBuf::from(path));
        }
        let (cargo, target) = self.stack_cargo(tool, "build")?;
        let mut command = tokio::process::Command::from(cargo);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let output = Build::start(command)?.output().await?;
        if !output.status.success() {
            return Err(Error::msg(format!(
                "local build exited with {}",
                output.status
            )));
        }
        let mut built = None;
        for line in output
            .stdout
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
        {
            let Ok(message) = serde_json::from_slice::<serde_json::Value>(line) else {
                continue;
            };
            if message["reason"] == "compiler-artifact"
                && message["target"]["name"] == target.as_str()
                && message["target"]["kind"][0] == "bin"
                && let Some(path) = message["executable"].as_str()
            {
                built = Some(PathBuf::from(path));
            }
        }
        built.ok_or_else(|| Error::invalid("Cargo did not produce the stack binary"))
    }

    /// Directories of the members' manifests.
    pub fn package_roots(&self) -> impl Iterator<Item = &Path> {
        self.packages
            .iter()
            .filter_map(|p| p.manifest_path.parent())
    }
}

/// Keeps the watcher alive. Edits coalesce into one rebuild.
pub struct SourceChanges {
    watcher: notify::RecommendedWatcher,
    edits: tokio::sync::mpsc::Receiver<()>,
    changed: Arc<Mutex<BTreeSet<PathBuf>>>,
    /// An edit of a source below one of these counts.
    sources: Arc<Mutex<BTreeSet<PathBuf>>>,
}
impl CargoWorkspace {
    pub fn changes(&self) -> Result<SourceChanges> {
        self.changes_with_files([])
    }

    /// Watch the sources and these extra files, whose parents must exist.
    /// Removing or atomically replacing a file is an edit.
    pub fn changes_with_files(
        &self,
        files: impl IntoIterator<Item = PathBuf>,
    ) -> Result<SourceChanges> {
        let mut inputs = BTreeSet::new();
        let mut parents: BTreeSet<_> = self.package_roots().map(Path::to_owned).collect();
        let sources = Arc::new(Mutex::new(parents.clone()));
        let within = Arc::clone(&sources);
        for path in files {
            let path = std::path::absolute(path)?;
            let Some((parent, name)) = path.parent().zip(path.file_name()) else {
                return Err(Error::invalid("expected a file to watch"));
            };
            let parent = parent.canonicalize()?;
            inputs.insert(parent.join(name));
            parents.insert(parent);
        }
        let (tx, edits) = tokio::sync::mpsc::channel(1);
        let changed = Arc::new(Mutex::new(BTreeSet::new()));
        let recorded = Arc::clone(&changed);
        let mut watcher =
            notify::recommended_watcher(move |result: notify::Result<Event>| match result {
                Ok(event)
                    if matches!(
                        event.kind,
                        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                    ) =>
                {
                    let matched: Vec<PathBuf> = event
                        .paths
                        .into_iter()
                        .filter(|p| {
                            inputs.contains(p)
                                || (matches!(
                                    p.extension().and_then(OsStr::to_str),
                                    Some("rs" | "toml" | "sql" | "html" | "css" | "js")
                                ) && within
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .any(|root| p.starts_with(root)))
                        })
                        .collect();
                    if !matched.is_empty() {
                        recorded.lock().unwrap().extend(matched);
                        let _ = tx.try_send(());
                    }
                }
                Err(error) => eprintln!("cannot watch Cargo sources: {error}"),
                _ => {}
            })
            .map_err(|error| Error::msg(error.to_string()))?;
        for root in parents {
            watcher
                .watch(&root, RecursiveMode::NonRecursive)
                .map_err(|error| Error::msg(error.to_string()))?;
        }
        for root in self.package_roots() {
            let src = root.join("src");
            if src.is_dir() {
                watcher
                    .watch(&src, RecursiveMode::Recursive)
                    .map_err(|error| Error::msg(error.to_string()))?;
            }
        }

        Ok(SourceChanges {
            watcher,
            edits,
            changed,
            sources,
        })
    }
}
impl SourceChanges {
    /// Watch the sources in this directory too, but none below. It can be
    /// outside every package.
    pub fn watch(&mut self, directory: &Path) -> Result<()> {
        let directory = directory.canonicalize()?;
        self.sources.lock().unwrap().insert(directory.clone());
        self.watcher
            .watch(&directory, RecursiveMode::NonRecursive)
            .map_err(|error| Error::msg(error.to_string()))
    }

    pub fn has_pending(&self) -> bool {
        !self.changed.lock().unwrap().is_empty()
    }

    pub async fn changed(&mut self) -> Option<()> {
        self.changed_paths().await.map(|_| ())
    }

    /// The next coalesced batch of changed paths.
    pub async fn changed_paths(&mut self) -> Option<Vec<PathBuf>> {
        self.edits.recv().await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = self.edits.try_recv();
        let paths = std::mem::take(&mut *self.changed.lock().unwrap())
            .into_iter()
            .collect();
        Some(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn an_edit_in_a_directory_outside_every_package_counts_once_it_is_watched() {
        let home = tempfile::tempdir().unwrap();
        let (package, shared) = (home.path().join("app"), home.path().join("shared"));
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(
            package.join("Cargo.toml"),
            "[workspace]\n[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n",
        )
        .unwrap();
        std::fs::write(package.join("src/main.rs"), "fn main() {}").unwrap();
        let mut context = Command::new(env!("CARGO"));
        context.current_dir(&package);
        let workspace = CargoWorkspace::discover(context).await.unwrap();
        let mut changes = workspace.changes().unwrap();
        changes.watch(&shared).unwrap();
        std::fs::write(shared.join("0001_orders.sql"), "SELECT 1").unwrap();
        let edited = tokio::time::timeout(Duration::from_secs(10), changes.changed_paths()).await;
        let expected = shared.canonicalize().unwrap().join("0001_orders.sql");
        assert_eq!(edited.expect("the edit was not seen").unwrap(), [expected]);
    }

    #[tokio::test]
    async fn runtime_builds_in_different_workspaces_do_not_share_freshness_records() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        for name in ["one", "two"] {
            let dir = root.join(name);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::create_dir_all(dir.join(".cargo")).unwrap();
            std::fs::write(
                dir.join(".cargo/config.toml"),
                format!(
                    "[build]\ntarget-dir = {:?}\nbuild-dir = {:?}\n",
                    root.join("shared-target"),
                    root.join("shared-build")
                ),
            )
            .unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                "[workspace]\n[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n",
            )
            .unwrap();
            std::fs::write(
                dir.join("Cargo.lock"),
                "version = 4\n[[package]]\nname='app'\nversion='1.0.0'\n",
            )
            .unwrap();
            std::fs::write(
                dir.join("src/main.rs"),
                format!("fn main() {{ println!({name:?}); }}"),
            )
            .unwrap();
        }
        for name in ["one", "two", "one"] {
            let dir = root.join(name);
            let mut context = Command::new(env!("CARGO"));
            context.current_dir(&dir);
            let workspace = CargoWorkspace::discover(context).await.unwrap();
            let mut cargo = Command::new(env!("CARGO"));
            cargo.current_dir(&dir);
            workspace.runtime_build(&mut cargo);
            let output = cargo
                .args([
                    "run",
                    "--quiet",
                    "--offline",
                    "--locked",
                    "--target",
                    "host-tuple",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8(output.stdout).unwrap().trim(),
                name,
                "built in {}",
                workspace.target_directory().display()
            );
        }
    }

    #[test]
    fn reentering_a_scoped_cache_keeps_the_same_directory() {
        let mut workspace = CargoWorkspace {
            packages: Vec::new(),
            workspace_root: "project".into(),
            target_directory: PathBuf::from("project").join("target"),
        };
        assert_eq!(workspace.target_directory(), workspace.target_directory);
        workspace.target_directory = "shared".into();
        let scoped = workspace.target_directory();
        assert!(scoped.starts_with(PathBuf::from("shared").join("spelter")));
        workspace.target_directory = scoped.clone();
        assert_eq!(workspace.target_directory(), scoped);
        workspace.workspace_root = "other".into();
        assert_ne!(workspace.target_directory(), scoped);
    }

    #[test]
    fn only_a_unique_binary_selects_a_package() {
        let package = |name, kind| {
            json!({
                "name": name, "manifest_path": format!("/{name}/Cargo.toml"),
                "targets": [{"name": "worker", "kind": [kind]}]
            })
        };
        let mut metadata = json!({
            "workspace_root":"/workspace", "target_directory":"/workspace/target",
            "packages":[package("lib", "lib"), package("api","bin")]
        });
        let data = || serde_json::from_value::<CargoWorkspace>(metadata.clone()).unwrap();
        assert_eq!(data().package_for_binary("worker").unwrap(), "api");
        assert!(data().package_for_binary("missing").is_err());
        metadata["packages"]
            .as_array_mut()
            .unwrap()
            .push(package("another", "bin"));
        let ambiguous: CargoWorkspace = serde_json::from_value(metadata).unwrap();
        assert!(
            ambiguous
                .package_for_binary("worker")
                .unwrap_err()
                .to_string()
                .contains("multiple packages")
        );
    }
}
