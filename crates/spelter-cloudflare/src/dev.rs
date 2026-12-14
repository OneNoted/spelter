//! Serve only configurations emitted by this session's local-only engine.
//! No production provider, D1 session or application wrangler.toml is needed.
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use spelter::{App, Dev, DevTarget, Error, LocalState, Result};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::{Worker, Wrangler, local_dir};

mod watch;

spelter::contribute!(spelter::Contribution {
    name: "cloudflare",
    dev: Some(|app, dev| Box::pin(serve(app, dev))),
    backends: &[],
    commands: &[],
});

async fn serve(app: &App, dev: Dev) -> Result<()> {
    let store = LocalState::new(local_dir().join("dev/state"));
    let live = app.deploy_dev(&dev.stage, Wrangler, &store).await?;
    let workers = live.resources_of::<Worker>()?;
    let mut configs: Vec<String> = live.output("configs")?;
    let expected: BTreeSet<_> = workers.values().map(|w| &w.config).collect();
    if configs.is_empty()
        || configs.len() != expected.len()
        || configs.iter().collect::<BTreeSet<_>>() != expected
    {
        return Err(Error::invalid(
            "dev needs the local Worker configs from this stack",
        ));
    }
    if let DevTarget::Stack {
        function: Some(id), ..
    }
    | DevTarget::Prepare { function: Some(id) } = &dev.target
    {
        let worker = live.resource::<Worker>(id)?;
        let position = configs
            .iter()
            .position(|file| file == &worker.config)
            .unwrap();
        configs.swap(0, position);
    }
    let (program, args) = match dev.target {
        DevTarget::Prepare { .. } => {
            println!("{}", serde_json::to_string(&configs)?);
            return Ok(());
        }
        DevTarget::Stack { function, port } => {
            return watch::serve(configs, &dev.stage, function, port).await;
        }
        DevTarget::Command { program, args } => (program, args),
    };
    let home = tempfile::tempdir()?;
    let mut wrangler = local_server(&configs, 0, home.path());
    let mut server = wrangler.stdout(Stdio::piped()).spawn()?;
    let result = tokio::select! {
        result = run_command(&mut server, dev.stage, program, args) => result,
        signal = shutdown() => signal,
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

async fn shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = term.recv() => (),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
