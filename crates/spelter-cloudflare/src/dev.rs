//! Local development: the stack's Workers in local Wrangler, with local
//! stand-ins for what they are given. Serve only configurations this
//! session's local-only engine wrote. No credentials, no production
//! provider, no application wrangler.toml.
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use spelter::{App, Dev, DevTarget, Error, LocalState, Result};
use tokio::process::{Child, Command};

use crate::Cloudflare;
use crate::local::root as local_dir;
use crate::worker::Worker;

mod edits;
mod relay;
mod watch;

/// Where a development session keeps the modules its reloads build, so
/// that none of them replaces the one a prepared configuration names.
pub(crate) const RELOAD_DIR: &str = "SPELTER_WORKER_RELOAD_DIR";

spelter::contribute!(spelter::Contribution {
    name: "cloudflare",
    dev: Some(|app, dev| Box::pin(serve(app, dev))),
    backends: &[],
    commands: &[],
});

spelter::contribute!(spelter::ProviderBuild {
    name: "cloudflare",
    build: |app, stage, out| Box::pin(build(app, stage, out)),
});

/// Build the module every Worker of the stack runs, for upload, without
/// credentials: the stack is deployed to local stand-ins in a scratch
/// directory, which builds the module and checks it against every
/// Worker's bindings. With `out`, the module's files are copied there.
/// Answers `false`, having built nothing, for a stack without a Worker.
async fn build(app: &App, stage: &str, out: Option<&Path>) -> Result<bool> {
    let scratch = tempfile::tempdir()?;
    let store = LocalState::new(scratch.path().join("state"));
    let live = crate::local::ROOT
        .scope(
            scratch.path().to_path_buf(),
            crate::build::LOCAL.scope(false, app.deploy_dev(stage, Cloudflare::local(), &store)),
        )
        .await?;
    let workers = live.resources_of::<Worker<()>>()?;
    let Some(attrs) = workers.values().next() else {
        return Ok(false);
    };
    let config = attrs
        .config
        .as_ref()
        .ok_or_else(|| Error::msg("the built Worker has no configuration"))?;
    let config: serde_json::Value = serde_json::from_slice(&std::fs::read(config)?)?;
    let module = config["main"]
        .as_str()
        .and_then(|main| Path::new(main).parent())
        .ok_or_else(|| Error::msg("the built Worker names no module"))?
        .to_path_buf();
    let names: Vec<&str> = workers.keys().copied().collect();
    match out {
        Some(out) => {
            if out.try_exists()? {
                return Err(Error::conflict(format!(
                    "{} already exists. Choose a new directory",
                    out.display()
                )));
            }
            let artifact = spelter::Artifact::from_path(&module)?;
            for (path, bytes) in artifact.read_dir()? {
                let dest = out.join(path);
                std::fs::create_dir_all(dest.parent().unwrap())?;
                std::fs::write(dest, bytes)?;
            }
            eprintln!(
                "Built the module of {} into {}",
                names.join(", "),
                out.display()
            );
        }
        None => eprintln!(
            "Built the module of {} at {}",
            names.join(", "),
            module.display()
        ),
    }
    Ok(true)
}

fn state(root: &Path) -> LocalState {
    LocalState::new(root.join("dev/state"))
}

/// Deploy the stack against local stand-ins and return the Workers'
/// configurations, the one Wrangler serves first.
async fn prepare(app: &App, stage: &str, first: Option<&str>) -> Result<Vec<String>> {
    let keys = local_dir().join("dev");
    let root = std::env::var_os(RELOAD_DIR)
        .map_or_else(local_dir, |dir| std::path::PathBuf::from(dir).join("local"));
    let directory = root.join("dev");
    let live = crate::local::ROOT
        .scope(
            root,
            crate::build::LOCAL.scope(
                true,
                app.deploy_dev_cached_in(stage, Cloudflare::local(), &directory, &keys),
            ),
        )
        .await?;
    let workers = live.resources_of::<Worker<()>>()?;
    if workers.is_empty() {
        return Err(Error::invalid("the stack declares no Worker to run"));
    }
    if let Some(id) = first
        && !workers.contains_key(id)
    {
        return Err(Error::invalid(format!("the stack has no Worker {id:?}")));
    }
    // Wrangler serves the first configuration on the port and reaches the
    // others through their bindings: the one asked for, else a public one.
    let mut ordered: Vec<_> = workers.into_iter().collect();
    ordered.sort_by_key(|(id, attrs)| (Some(*id) != first, !attrs.public, id.to_string()));
    ordered
        .into_iter()
        .map(|(id, attrs)| {
            attrs.config.ok_or_else(|| {
                Error::invalid(format!("the Worker {id} has no local configuration"))
            })
        })
        .collect()
}

async fn serve(app: &App, dev: Dev) -> Result<()> {
    let first = match &dev.target {
        DevTarget::Stack { function, .. } | DevTarget::Prepare { function } => function.clone(),
        DevTarget::Command { .. } => None,
    };
    let configs = prepare(app, &dev.stage, first.as_deref()).await?;
    let (program, args) = match dev.target {
        DevTarget::Prepare { .. } => {
            println!("{}", serde_json::to_string(&configs)?);
            return Ok(());
        }
        DevTarget::Stack { function, port } => {
            return watch::serve(configs, app.name(), &dev.stage, function, port).await;
        }
        DevTarget::Command { program, args } => (program, args),
    };
    let home = tempfile::tempdir()?;
    let mut server = local_server(&configs, 0, home.path())?;
    let ready = relay::relay(&mut server, relay::schedules(&configs));
    let result = tokio::select! {
        result = run_command(&mut server, ready, dev.stage, program, args) => result,
        signal = spelter::shutdown_signal() => signal,
    };
    stop(&mut server).await?;
    result
}

async fn run_command(
    server: &mut Child,
    ready: tokio::sync::oneshot::Receiver<u16>,
    stage: String,
    program: std::ffi::OsString,
    args: Vec<std::ffi::OsString>,
) -> Result<()> {
    let port = tokio::time::timeout(Duration::from_secs(60), ready)
        .await
        .map_err(|_| Error::msg("timed out waiting for Wrangler"))?
        .map_err(|_| Error::msg("Wrangler stopped before it was ready"))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env_remove("SPELTER_CARGO_LAUNCHER")
        .env("SPELTER_STAGE", stage)
        .env("SPELTER_URL", format!("http://127.0.0.1:{port}"))
        .kill_on_drop(true);
    tokio::select! {
        result = command.status() => result.map_err(Error::from).and_then(status),
        _ = server.wait() => Err(Error::msg("Wrangler stopped during the dev command")),
    }
}

fn status(result: std::process::ExitStatus) -> Result<()> {
    if !result.success() {
        return Err(Error::msg(format!("dev process exited with {result}")));
    }
    Ok(())
}

pub(crate) fn wrangler_error(error: std::io::Error) -> Error {
    Error::msg(format!(
        "Could not start wrangler ({error}). Run npm install -g wrangler@4"
    ))
}

fn local_server(configs: &[String], port: u16, home: &Path) -> Result<Child> {
    let mut wrangler = Command::new("wrangler");
    #[cfg(unix)]
    wrangler.process_group(0);
    wrangler
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    wrangler.args([
        "dev",
        "--local",
        "--ip",
        "127.0.0.1",
        "--port",
        &port.to_string(),
    ]);
    for config in configs {
        wrangler.arg("--config").arg(config);
    }
    // A project .env, .dev.vars or cached account must not supply undeclared
    // bindings. Each configuration lives under its own generated directory.
    wrangler
        .env_clear()
        .current_dir(std::path::Path::new(&configs[0]).parent().unwrap())
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env("CLOUDFLARE_CF_FETCH_ENABLED", "false")
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_HIDE_BANNER", "true")
        .kill_on_drop(true);
    for key in ["PATH", "SYSTEMROOT", "TMP", "TEMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            wrangler.env(key, value);
        }
    }
    wrangler.spawn().map_err(wrangler_error)
}

// Wrangler's npm launcher spawns the actual server. Killing only the
// launcher can leave workerd listening after a test or during a restart.
async fn stop(server: &mut Child) -> Result<()> {
    if server.try_wait()?.is_some() {
        return Ok(());
    }
    #[cfg(unix)]
    if let Some(group) = server
        .id()
        .and_then(|id| rustix::process::Pid::from_raw(id as i32))
    {
        use rustix::process::{Signal, kill_process_group};
        let _ = kill_process_group(group, Signal::TERM);
        if let Ok(status) = tokio::time::timeout(Duration::from_secs(5), server.wait()).await {
            status?;
            return Ok(());
        }
        let _ = kill_process_group(group, Signal::KILL);
    }
    #[cfg(windows)]
    if let Some(id) = server.id() {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &id.to_string()])
            .status()
            .await;
    }
    server.kill().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use spelter::{Options, Stack};

    /// A stack without a Worker has nothing for `build` to make, and says
    /// so instead of reporting success.
    #[tokio::test]
    async fn a_stack_without_a_worker_has_nothing_to_build() {
        let out = tempfile::tempdir().unwrap();
        let app = Stack::new("stores")
            .key_source_with(|| -> spelter::LocalKey {
                panic!("constructed a deployment key source during build")
            })
            .program(|cx| async move {
                cx.add(crate::kv::Namespace::new("Notes"));
                Ok(())
            });
        let error = app
            .build(&Options::stage("prod"), Some(&out.path().join("release")))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("this stack has nothing to build"), "{error}");
        assert!(error.contains("the module of a stack's Workers"), "{error}");
        assert!(!out.path().join("release").exists());
    }
}
