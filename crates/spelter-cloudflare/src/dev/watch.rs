//! Rebuild both sides of the binding contract. A new native stack prepares
//! the local configs and exits. Wrangler keeps serving during compilation.
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use notify::{Event, EventKind, RecursiveMode, Watcher};
use serde::Deserialize;
use spelter::{Error, Result};
use tokio::process::Command;

use super::{local_dir, local_server};
use crate::WorkerBuild;

#[derive(Deserialize)]
struct Workspace {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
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

impl Workspace {
    fn load() -> Result<Self> {
        let output = WorkerBuild::rust()
            .tool("cargo")
            .args(["metadata", "--locked", "--no-deps", "--format-version=1"])
            .output()?;
        if !output.status.success() {
            return Err(Error::invalid("could not find the Cargo sources to watch"));
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn command(&self) -> Result<std::process::Command> {
        let build = WorkerBuild::rust();
        if let Some(launcher) = env::var_os("SPELTER_CARGO_LAUNCHER") {
            return Ok(build.tool(launcher));
        }
        // Direct 'cargo run' has no launcher. Only re-enter a unique Cargo
        // binary with this name and its declared required features.
        let executable = env::current_exe()?;
        let binary = executable.file_stem();
        let mut matches = self.packages.iter().flat_map(|package| {
            package.targets.iter().filter_map(move |target| {
                (target.kind.iter().any(|k| k == "bin") && Some(OsStr::new(&target.name)) == binary)
                    .then_some((package, target))
            })
        });
        let (Some((package, target)), None) = (matches.next(), matches.next()) else {
            return Err(Error::invalid(
                "cannot identify this stack's Cargo target. Run cargo spelter dev",
            ));
        };
        let mut cargo = build.tool("cargo");
        cargo
            .args(["run", "--quiet", "--locked", "--manifest-path"])
            .arg(&package.manifest_path)
            .arg("--bin")
            .arg(&target.name);
        for feature in &target.features {
            cargo.arg("--features").arg(feature);
        }
        cargo.arg("--");
        Ok(cargo)
    }

    fn watch(&self, watcher: &mut impl Watcher) -> Result<()> {
        // Watch parent directories for atomic saves of root spelter.rs.
        let roots: BTreeSet<_> = self
            .packages
            .iter()
            .filter_map(|p| p.manifest_path.parent())
            .collect();
        for root in roots {
            watcher
                .watch(root, RecursiveMode::NonRecursive)
                .map_err(|error| Error::msg(error.to_string()))?;
            let src = root.join("src");
            if src.is_dir() {
                watcher
                    .watch(&src, RecursiveMode::Recursive)
                    .map_err(|error| Error::msg(error.to_string()))?;
            }
        }
        Ok(())
    }
}

async fn prepare(command: &mut Command) -> Result<Vec<String>> {
    let output = command
        .stdout(Stdio::piped())
        .spawn()?
        .wait_with_output()
        .await?;
    if !output.status.success() {
        return Err(Error::msg(format!(
            "local build exited with {}",
            output.status
        )));
    }
    let configs: Vec<String> = serde_json::from_slice(&output.stdout)?;
    if configs.is_empty() {
        return Err(Error::invalid("the refreshed stack has no Workers"));
    }
    Ok(configs)
}

// A config contains the immutable module path, all bindings and settings.
// A Wrangler file watcher can lose track of atomically replaced configs.
// Compare the ordered contents to the ones we actually started, even after
// a rejected edit or a return to a previously used bundle.
fn snapshot(configs: &[String]) -> Result<Vec<Vec<u8>>> {
    configs
        .iter()
        .map(|file| Ok(std::fs::read(file)?))
        .collect()
}

pub(super) async fn serve(
    configs: Vec<String>,
    stage: &str,
    function: Option<String>,
    port: u16,
) -> Result<()> {
    let workspace = Workspace::load()?;
    let mut build = Command::from(workspace.command()?);
    build
        .args([
            "dev",
            "--stage",
            stage,
            "--provider",
            "cloudflare",
            "--prepare",
        ])
        .args(function)
        .env("SPELTER_DIR", std::path::absolute(local_dir())?)
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    for key in [
        "CARGO_PROFILE_DEV_DEBUG",
        "CARGO_INCREMENTAL",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
    ] {
        if let Some(value) = env::var_os(key) {
            build.env(key, value);
        }
    }

    let (tx, mut edits) = tokio::sync::mpsc::channel(1);
    let mut watcher =
        notify::recommended_watcher(move |result: notify::Result<Event>| match result {
            Ok(event)
                if matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                ) && event
                    .paths
                    .iter()
                    .any(|p| p.extension().is_some_and(|ext| ext == "rs")) =>
            {
                let _ = tx.try_send(());
            }
            Err(error) => eprintln!("cannot watch Worker sources: {error}"),
            _ => {}
        })
        .map_err(|error| Error::msg(error.to_string()))?;
    workspace.watch(&mut watcher)?;
    let home = tempfile::tempdir()?;
    let port = if port == 0 {
        std::net::TcpListener::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port()
    } else {
        port
    };
    let mut running = snapshot(&configs)?;
    let mut server = local_server(&configs, port, home.path()).spawn()?;
    let run = async {
        loop {
            tokio::select! {
                result = server.wait() => return super::status(result?),
                Some(()) = edits.recv() => {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let _ = edits.try_recv();
                    eprintln!("Rebuilding local Workers…");
                    let next = match prepare(&mut build).await {
                        Ok(next) => next,
                        Err(error) => {
                            eprintln!("Local build failed.\n{error}");
                            continue;
                        }
                    };
                    let updated = snapshot(&next)?;
                    if updated != running {
                        super::stop(&mut server).await?;
                        server = local_server(&next, port, home.path()).spawn()?;
                        running = updated;
                    }
                }
            }
        }
    };
    tokio::select! {
        result = run => return result,
        signal = super::shutdown() => signal?,
    }
    super::stop(&mut server).await
}
