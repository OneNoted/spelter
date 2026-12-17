use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Deserialize;
use spelter::{Error, Result};

use spelter_worker::build::{Target, bindgen_version, dev_compile};

use super::{WorkerBuild, stage_modules};

mod ai;

fn fixtures(root: &Path) -> Result<Option<PathBuf>> {
    if let Some(path) = std::env::var_os("SPELTER_AI_FIXTURES") {
        return Ok(Some(path.into()));
    }
    let path = root.join("ai.fixtures.json");
    Ok(path.try_exists()?.then_some(path))
}

// Local entry modules contain the recorded inputs and replies. Check both
// the original fixture file and those cached copies before exposing assets.
pub(super) fn check_assets(root: &Path, cache: &Path, assets: &Path) -> Result<()> {
    let assets = assets.canonicalize()?;
    let cache = cache.canonicalize()?;
    if cache.starts_with(&assets) || assets.starts_with(&cache) {
        return Err(Error::invalid(
            "public assets must be separate from the Worker build cache",
        ));
    }
    if let Some(path) = fixtures(root)?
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
fn cached_local_modules_cannot_be_published_as_assets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cache = root.join("target/spelter/workers");
    let child = cache.join("a-build");
    fs::create_dir_all(&child).unwrap();
    for assets in [root, &cache, &child] {
        assert!(check_assets(root, &cache, assets).is_err());
    }
}

#[derive(Clone, serde::Serialize)]
pub(super) struct Dev {
    ai: Option<String>,
    searches: Vec<String>,
    indexes: Vec<String>,
}

impl Dev {
    pub(super) fn new(contract: &crate::contract::Contract) -> Self {
        let names = |kind: &'static str| {
            contract
                .fields
                .iter()
                .filter(move |f| f.kind == kind)
                .map(|f| f.name.clone())
        };
        Self {
            ai: names("Ai").next(),
            searches: names("AiSearch").collect(),
            indexes: names("Vectorize").collect(),
        }
    }

    pub(super) fn install(&self, root: &Path, dir: &Path) -> Result<()> {
        if self.ai.is_some() || !self.indexes.is_empty() || !self.searches.is_empty() {
            let fixtures = fixtures(root)?;
            ai::install(dir, self, fixtures.as_deref())?;
        }
        Ok(())
    }
}

impl WorkerBuild {
    pub(super) fn dev_modules(&self, staging: &Path) -> Result<()> {
        // worker-build supplies its own matching bindgen when the developer
        // doesn't have one. Keep that installation sufficient for dev.
        if let Some(version) = bindgen_version(&self.cwd) {
            let (module, compatible) = self.compile_wasm(&version)?;
            if compatible {
                let dir = staging.canonicalize()?;
                self.run(
                    Target::Worker,
                    "wasm-bindgen",
                    [
                        "--target".as_ref(),
                        "module".as_ref(),
                        "--no-typescript".as_ref(),
                        "--experimental-reset-state-function".as_ref(),
                        "--force-enable-abort-handler".as_ref(),
                        "--out-dir".as_ref(),
                        dir.as_os_str(),
                        "--out-name".as_ref(),
                        "index".as_ref(),
                        module.as_os_str(),
                    ],
                )?;
                fs::rename(dir.join("index.js"), dir.join("bindings.js"))?;
                fs::write(dir.join("index.js"), include_str!("entry.mjs"))?;
                return Ok(());
            }
        }
        let output = "target/spelter/dev-build";
        self.run(
            Target::Worker,
            "worker-build",
            ["--dev", "--no-opt", "--locked", "--out-dir", output],
        )?;
        stage_modules(&self.cwd.join(output), staging)
    }

    // Let Cargo identify the actual cdylib and its bindgen version. The
    // package name, library name and workspace directory can all differ.
    fn compile_wasm(&self, bindgen: &str) -> Result<(PathBuf, bool)> {
        #[derive(Deserialize)]
        struct Message {
            #[serde(default)]
            filenames: Vec<PathBuf>,
            package_id: Option<String>,
            manifest_path: Option<PathBuf>,
        }
        let output = dev_compile(&self.cwd)?.stderr(Stdio::inherit()).output()?;
        if !output.status.success() {
            return Err(Error::msg(format!(
                "Worker compilation failed with {}",
                output.status
            )));
        }
        let package = format!("#wasm-bindgen@{bindgen}");
        let mut compatible = false;
        let mut modules = Vec::new();
        let manifest = self.cwd.canonicalize()?.join("Cargo.toml");
        for line in output
            .stdout
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
        {
            let msg: Message = serde_json::from_slice(line)?;
            compatible |= msg.package_id.is_some_and(|id| id.ends_with(&package));
            if msg.manifest_path.as_ref() != Some(&manifest) {
                continue;
            }
            modules.extend(
                msg.filenames
                    .into_iter()
                    .filter(|path| path.extension().is_some_and(|e| e == "wasm")),
            );
        }
        if modules.len() != 1 {
            return Err(Error::invalid(
                "expected one Worker cdylib. Check [lib] crate-type in Cargo.toml",
            ));
        }
        Ok((modules.pop().unwrap(), compatible))
    }
}
