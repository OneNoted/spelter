//! Build a Rust Worker and pin its two runtime modules. The build tool owns
//! incremental compilation. Spelter packages only what it will actually send.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use spelter::{Artifact, Error, Input, Output, Result, ResultExt};

use super::WorkerScript;

/// A second Rust crate compiled for the browser and published with static
/// assets. The output is a path relative to the assets root without a suffix.
#[derive(Clone)]
pub struct BrowserWasm {
    package: String,
    features: Vec<String>,
    output: PathBuf,
}

impl BrowserWasm {
    pub fn new(package: &str, output: impl Into<PathBuf>) -> Self {
        Self {
            package: package.into(),
            features: Vec::new(),
            output: output.into(),
        }
    }

    pub fn feature(mut self, name: &str) -> Self {
        self.features.push(name.into());
        self
    }

    fn build(&self, worker: &WorkerBuild, assets: &Path) -> Result<()> {
        if self
            .output
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(Error::invalid(
                "browser output must be inside the assets directory",
            ));
        }
        let name = self
            .output
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| identifier(s))
            .ok_or_else(|| Error::invalid("expected a browser output name without an extension"))?;
        if !identifier(&self.package) || !identifier(&worker.profile) {
            return Err(Error::invalid("invalid Rust package or profile name"));
        }
        let dir = assets.join(self.output.parent().unwrap());
        // Reject symlinked subdirectories before generating public assets.
        let mut current = worker.cwd.join(assets);
        for component in self.output.parent().unwrap().components() {
            current.push(component);
            if current.is_symlink() {
                return Err(Error::invalid(
                    "browser output directory cannot be a symbolic link",
                ));
            }
        }
        let mut args = vec![
            "build",
            "--locked",
            "--profile",
            &worker.profile,
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
            "target",
            "-p",
            &self.package,
        ];
        for feature in &self.features {
            args.extend(["--features", feature]);
        }
        worker.run("cargo", args)?;
        let profile = if worker.profile == "dev" {
            "debug"
        } else {
            &worker.profile
        };
        let module = format!(
            "target/wasm32-unknown-unknown/{}/{}.wasm",
            profile,
            self.package.replace('-', "_")
        );
        worker.run(
            "wasm-bindgen",
            [
                "--target".as_ref(),
                "web".as_ref(),
                "--no-typescript".as_ref(),
                // A source install and an official binary can stamp different
                // build IDs even when the bindgen version and code match.
                "--remove-producers-section".as_ref(),
                "--out-dir".as_ref(),
                dir.as_os_str(),
                "--out-name".as_ref(),
                name.as_ref(),
                module.as_ref(),
            ],
        )
    }
}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

#[derive(Clone)]
pub struct WorkerBuild {
    cwd: PathBuf,
    profile: String,
    optimize: bool,
    command: Option<(String, Vec<String>)>,
    assets: Option<PathBuf>,
    browser: Vec<BrowserWasm>,
}

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Package {
    pub modules: Artifact,
    pub assets: Option<Artifact>,
}

impl WorkerBuild {
    /// Run worker-build in the application directory when planning a deploy.
    pub fn rust() -> Self {
        Self {
            cwd: ".".into(),
            profile: "release".into(),
            optimize: true,
            command: None,
            browser: Vec::new(),
            assets: None,
        }
    }

    pub fn cwd(mut self, path: impl Into<PathBuf>) -> Self {
        self.cwd = path.into();
        self
    }

    /// Cargo profile for both the Worker and any browser crates.
    pub fn profile(mut self, profile: &str) -> Self {
        self.profile = profile.into();
        self
    }

    /// Build a separate Wasm module for the browser.
    pub fn browser(mut self, browser: BrowserWasm) -> Self {
        self.browser.push(browser);
        self
    }

    /// Escape hatch for a custom bundler.
    /// The command must produce build/index.js and build/index_bg.wasm.
    pub fn command(
        mut self,
        program: &str,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.command = Some((
            program.to_owned(),
            args.into_iter().map(Into::into).collect(),
        ));
        self
    }

    /// Publish this directory, relative to the project, as static assets.
    pub fn assets(mut self, path: impl Into<PathBuf>) -> Self {
        self.assets = Some(path.into());
        self
    }

    /// Declare a Worker. Both its modules and its assets come from one build.
    /// Inspecting the document, drift or state does not run the build.
    pub fn script(
        self,
        id: &str,
        account_id: impl Into<Input<String>>,
        name: impl Into<Input<String>>,
        compatibility_date: &str,
    ) -> WorkerScript {
        self.script_checked(id, account_id, name, compatibility_date, |_| Ok(()))
    }

    pub(super) fn script_checked(
        self,
        id: &str,
        account_id: impl Into<Input<String>>,
        name: impl Into<Input<String>>,
        compatibility_date: &str,
        check: impl Fn(&Artifact) -> Result<()> + Clone + Send + Sync + 'static,
    ) -> WorkerScript {
        let has_assets = self.assets.is_some();
        let package = self.output(check);
        let script = WorkerScript::new(
            id,
            account_id,
            name,
            package.map(|p| p.modules),
            compatibility_date,
        );
        if has_assets {
            script.assets(package.try_map(|p| {
                p.assets
                    .ok_or_else(|| Error::invalid("missing Worker assets"))
            }))
        } else {
            script
        }
    }

    pub(super) fn has_assets(&self) -> bool {
        self.assets.is_some()
    }

    pub(crate) fn local(mut self) -> Self {
        self.optimize = false;
        self
    }

    pub(crate) fn modules(self) -> Result<Artifact> {
        Ok(self.prepare(|_| Ok(()))?.modules)
    }

    pub(super) fn output(
        self,
        check: impl Fn(&Artifact) -> Result<()> + Clone + Send + Sync + 'static,
    ) -> Output<Package> {
        Output::compute(move || {
            let build = self.clone();
            let check = check.clone();
            async move { tokio::task::spawn_blocking(move || build.prepare(check)).await? }
        })
    }

    pub(super) fn prepare(&self, check: impl FnOnce(&Artifact) -> Result<()>) -> Result<Package> {
        let cache = self.cwd.join("target/spelter/workers");
        fs::create_dir_all(&cache)?;
        let lock = fs::File::options()
            .create(true)
            .append(true)
            .open(cache.join("build.lock"))?;
        lock.lock()?;
        // A dev build must never overwrite the pair used by a release.
        let mut output = "build";
        match &self.command {
            Some((program, args)) => self.run(program, args)?,
            None if self.optimize => {
                self.run("worker-build", ["--profile", &self.profile, "--locked"])?
            }
            None => {
                output = "target/spelter/dev-build";
                self.run(
                    "worker-build",
                    ["--dev", "--no-opt", "--locked", "--out-dir", output],
                )?;
            }
        }
        let modules = pin_modules(&self.cwd.join(output), &cache)?;
        // A rejected Worker must leave the last browser build alone.
        check(&modules)?;
        for browser in &self.browser {
            browser.build(
                self,
                self.assets
                    .as_deref()
                    .ok_or_else(|| Error::invalid("browser Wasm requires an assets directory"))?,
            )?;
        }
        Ok(Package {
            modules,
            assets: self
                .assets
                .as_ref()
                .map(|dir| Artifact::from_path(self.cwd.join(dir)))
                .transpose()?,
        })
    }

    pub(crate) fn tool(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command.current_dir(&self.cwd).env_clear();
        // A build has no use for a Cloudflare token or runtime secrets.
        // As with Cargo itself the local toolchain and build code are trusted.
        for key in [
            "PATH",
            "HOME",
            "USER",
            "TMPDIR",
            "TEMP",
            "TMP",
            "SYSTEMROOT",
            "CARGO_HOME",
            "CARGO_BUILD_JOBS",
            "CARGO_NET_OFFLINE",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
    }

    // Use one set of rustc flags for all Worker crates in a workspace.
    // Switching the remap prefix per package invalidates all dependencies.
    fn workspace_root(&self) -> Result<PathBuf> {
        #[derive(Deserialize)]
        struct Workspace {
            root: PathBuf,
        }
        let output = self
            .tool("cargo")
            .args(["locate-project", "--workspace"])
            .output()?;
        if !output.status.success() {
            return Err(Error::invalid(
                "could not locate the Cargo workspace for the Worker",
            ));
        }
        let workspace: Workspace = serde_json::from_slice(&output.stdout)?;
        Ok(workspace
            .root
            .parent()
            .ok_or_else(|| Error::invalid("Cargo returned an invalid workspace path"))?
            .canonicalize()?)
    }

    fn run(
        &self,
        program: &str,
        args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
    ) -> Result<()> {
        let mut command = self.tool(program);
        command.args(args);
        // A panic location can embed the entire checkout or Cargo registry
        // path in public Wasm. Give native builds stable source names across
        // developer machines and CI, including paths that contain spaces.
        if self.command.is_none() {
            let cargo = std::env::var_os("CARGO_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo"))
                });
            let root = self.workspace_root()?;
            let mut flags = vec![format!("--remap-path-prefix={}=/app", root.display())];
            if let Some(cargo) = cargo {
                flags.push(format!("--remap-path-prefix={}=/cargo", cargo.display()));
            }
            command.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));
            if !self.optimize {
                command.env("CARGO_PROFILE_DEV_DEBUG", "0");
            }
        }
        // Keep stdout reserved for the CLI's JSON result.
        let status = command
            .stdin(Stdio::null())
            .stdout(std::io::stderr())
            .status()
            .with_context(|| format!("running {program}"))?;
        if !status.success() {
            return Err(Error::msg(format!("{program} failed with {status}")));
        }
        Ok(())
    }
}

fn pin_modules(build: &Path, cache: &Path) -> Result<Artifact> {
    let staging = tempfile::tempdir_in(cache)?;
    for name in ["index.js", "index_bg.wasm"] {
        let path = build.join(name);
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
        {
            return Err(Error::invalid(format!(
                "expected a nonempty file at {}",
                path.display()
            )));
        }
        fs::copy(path, staging.path().join(name))?;
    }
    let pin = Artifact::from_path(staging.path())?;
    let dest = cache.join(&pin.digest);
    if !dest.exists() {
        fs::rename(staging.path(), &dest)?;
    }
    let pinned = Artifact::from_path(dest)?;
    if pinned.digest != pin.digest {
        return Err(Error::conflict(
            "Worker build cache changed. Remove target/spelter/workers and rebuild",
        ));
    }
    Ok(pinned)
}
