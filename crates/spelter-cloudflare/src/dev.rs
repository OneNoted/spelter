//! Local development: the stack's Workers in local Wrangler, with local
//! stand-ins for what they are given. Serve only configurations this
//! session's local-only engine wrote. No credentials, no production
//! provider, no application wrangler.toml.
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use spelter::{App, Dev, DevTarget, Error, LocalState, Result};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::Cloudflare;
use crate::local::root as local_dir;
use crate::worker::Worker;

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

fn state(root: &Path) -> LocalState {
    LocalState::new(root.join("dev/state"))
}

/// Deploy the stack against local stand-ins and return the Workers'
/// configurations, the one Wrangler serves first.
async fn prepare(app: &App, stage: &str, first: Option<&str>) -> Result<Vec<String>> {
    let store = state(&local_dir());
    let live = crate::build::LOCAL
        .scope(true, app.deploy_dev(stage, Cloudflare::local(), &store))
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
    let mut wrangler = local_server(&configs, 0, home.path());
    let mut server = wrangler.stdout(Stdio::piped()).spawn()?;
    let result = tokio::select! {
        result = run_command(&mut server, dev.stage, program, args) => result,
        signal = spelter::shutdown_signal() => signal,
    };
    stop(&mut server).await?;
    result
}

async fn run_command(
    server: &mut Child,
    stage: String,
    program: std::ffi::OsString,
    args: Vec<std::ffi::OsString>,
) -> Result<()> {
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let ready = async {
        while let Some(line) = lines.next_line().await? {
            eprintln!("{line}");
            if let Some((_, address)) = line.split_once("Ready on http://127.0.0.1:")
                && let Ok(port) = address.trim().parse::<u16>()
            {
                return Ok(port);
            }
        }
        Err(Error::msg("Wrangler stopped before it was ready"))
    };
    let port = tokio::time::timeout(Duration::from_secs(60), ready)
        .await
        .map_err(|_| Error::msg("timed out waiting for Wrangler"))??;
    let logs = tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("{line}");
        }
    });
    let mut command = Command::new(program);
    command
        .args(args)
        .env_remove("SPELTER_CARGO_LAUNCHER")
        .env("SPELTER_STAGE", stage)
        .env("SPELTER_URL", format!("http://127.0.0.1:{port}"))
        .kill_on_drop(true);
    let result = tokio::select! {
        result = command.status() => result.map_err(Error::from).and_then(status),
        _ = server.wait() => Err(Error::msg("Wrangler stopped during the dev command")),
    };
    logs.abort();
    result
}

fn status(result: std::process::ExitStatus) -> Result<()> {
    if !result.success() {
        return Err(Error::msg(format!("dev process exited with {result}")));
    }
    Ok(())
}

fn local_server(configs: &[String], port: u16, home: &Path) -> Command {
    let mut wrangler = Command::new("wrangler");
    #[cfg(unix)]
    wrangler.process_group(0);
    wrangler.stdin(Stdio::null());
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
    wrangler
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
