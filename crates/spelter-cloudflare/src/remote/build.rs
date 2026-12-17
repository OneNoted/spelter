//! Pin the two upload modules of a `Website`: the program's Worker module
//! as one JavaScript file and its WebAssembly, with the binding contract
//! the publisher checks written into the WebAssembly.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use spelter::{Artifact, BindingContract, Error, Input, Output, Result, ResultExt};

use super::WorkerScript;

/// Which build a tool runs for: the Worker, or a crate for the browser.
enum Target {
    Worker,
    Browser,
}

// Use one prefix for every package. Changing it invalidates all
// dependencies, and unremapped panic locations can ship the developer's
// paths in Wasm.
fn configure(command: &mut Command, dir: &Path, target: Target) -> Result<()> {
    #[derive(Deserialize)]
    struct Workspace {
        root: PathBuf,
    }
    let mut locate = Command::new("cargo");
    spelter::tool_environment(&mut locate);
    let output = locate
        .current_dir(dir)
        .stdin(Stdio::null())
        .args(["locate-project", "--workspace"])
        .output()?;
    if !output.status.success() {
        return Err(Error::invalid(
            "could not locate the Cargo workspace for the build",
        ));
    }
    let workspace: Workspace = serde_json::from_slice(&output.stdout)?;
    let root = workspace
        .root
        .parent()
        .ok_or_else(|| Error::invalid("Cargo returned an invalid workspace path"))?
        .canonicalize()?;
    let output = match target {
        Target::Browser => dir.canonicalize()?.join("target"),
        Target::Worker => root.join("target/spelter/wasm"),
    };
    spelter::cargo_output_directory(command, &output);
    let mut flags = vec![format!("--remap-path-prefix={}=/app", root.display())];
    if let Some(home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
    {
        flags.push(format!("--remap-path-prefix={}=/cargo", home.display()));
    }
    command.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));
    Ok(())
}

/// Local AI fixtures must never become public assets.
pub(super) fn check_assets(cache: &Path, assets: &Path) -> Result<()> {
    let assets = assets.canonicalize()?;
    let cache = cache.canonicalize()?;
    if cache.starts_with(&assets) || assets.starts_with(&cache) {
        return Err(Error::invalid(
            "public assets must be separate from the Worker build cache",
        ));
    }
    if let Some(path) = crate::local::fixtures_path()?
        && path.try_exists()?
        && path.canonicalize()?.starts_with(&assets)
    {
        return Err(Error::invalid(
            "keep local AI fixtures outside public assets",
        ));
    }
    Ok(())
}

#[test]
fn cached_modules_cannot_be_published_as_assets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cache = root.join("target/spelter/workers");
    let child = cache.join("a-build");
    fs::create_dir_all(&child).unwrap();
    for assets in [root, &cache, &child] {
        assert!(check_assets(&cache, assets).is_err());
    }
}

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
        worker.run(Target::Browser, "cargo", args)?;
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
            Target::Browser,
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
    command: Option<(String, Vec<String>)>,
    assets: Option<PathBuf>,
    browser: Vec<BrowserWasm>,
    pub(super) contract: Option<(BindingContract, String)>,
}

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Package {
    pub modules: Artifact,
    pub assets: Option<Artifact>,
}

impl WorkerBuild {
    /// Build the running program into the Worker's module when planning a
    /// deploy, as every Worker of a stack is built.
    pub fn rust() -> Self {
        Self {
            cwd: ".".into(),
            profile: "release".into(),
            command: None,
            browser: Vec::new(),
            assets: None,
            contract: None,
        }
    }

    /// Check the module against the bindings the program declares, and
    /// write the contract the publisher reads into it.
    pub(super) fn contract(mut self, declared: BindingContract, text: String) -> Self {
        self.contract = Some((declared, text));
        self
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
        let staging = tempfile::tempdir_in(&cache)?;
        match &self.command {
            Some((program, args)) => {
                self.run(Target::Worker, program, args)?;
                stage_modules(&self.cwd.join("build"), staging.path())?;
            }
            None => {
                let module = crate::build::build_program(false)?;
                let (declared, text) = self.contract.as_ref().ok_or_else(|| {
                    Error::invalid("a Website's Worker build needs its binding contract")
                })?;
                crate::build::check(&module, declared)?;
                crate::build::single_file(&module, staging.path(), text)?;
            }
        }
        let pins = &cache;
        let modules = pin_directory(staging, pins)?;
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
                .map(|dir| {
                    let path = self.cwd.join(dir);
                    check_assets(&cache, &path)?;
                    Artifact::from_path(path)
                })
                .transpose()?,
        })
    }

    pub(crate) fn tool(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command.current_dir(&self.cwd);
        spelter::tool_environment(&mut command);
        command
    }

    fn run(
        &self,
        target: Target,
        program: &str,
        args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
    ) -> Result<()> {
        let mut command = self.tool(program);
        if self.command.is_none() {
            configure(&mut command, &self.cwd, target)?;
        }
        // Keep stdout reserved for the CLI's JSON result.
        let status = command
            .stdin(Stdio::null())
            .args(args)
            .stdout(std::io::stderr())
            .status()
            .with_context(|| format!("running {program}"))?;
        if !status.success() {
            return Err(Error::msg(format!("{program} failed with {status}")));
        }
        Ok(())
    }
}

fn stage_modules(build: &Path, staging: &Path) -> Result<()> {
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
        fs::copy(path, staging.join(name))?;
    }
    Ok(())
}

fn pin_directory(staging: tempfile::TempDir, cache: &Path) -> Result<Artifact> {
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
