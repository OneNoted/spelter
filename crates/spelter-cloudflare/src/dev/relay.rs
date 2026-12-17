//! Wrangler's output, passed through with its advice on running schedules
//! replaced by advice that reaches the right Worker.
//!
//! Local Wrangler runs no schedule by itself. Its own advice,
//! `curl .../cdn-cgi/local/scheduled`, reaches only the first Worker of a
//! session, so for a stack whose scheduled Worker is another it runs
//! nothing. Wrangler's local explorer takes the Worker by name.

use std::path::Path;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Child;
use tokio::sync::oneshot;

/// A Worker's name and one of its cron schedules.
type Schedule = (String, String);

/// The schedules of each Worker a session serves.
pub(super) fn schedules(configs: &[String]) -> Vec<Schedule> {
    configs
        .iter()
        .filter_map(|config| std::fs::read(Path::new(config)).ok())
        .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .flat_map(|config| {
            let name = config["name"].as_str().unwrap_or_default().to_owned();
            config["triggers"]["crons"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|cron| cron.as_str())
                .map(|cron| (name.clone(), cron.to_owned()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The command that runs `worker`'s scheduled handler as `cron` fires, in
/// a session on `port`.
pub(super) fn trigger(port: u16, worker: &str, cron: &str) -> String {
    format!(
        "curl -X POST 'http://127.0.0.1:{port}/cdn-cgi/local/explorer/api/local/scheduled?worker={worker}' -H 'content-type: application/json' -d '{}'",
        serde_json::json!({ "cron": cron })
    )
}

/// Wrangler's advice about schedules, which names the wrong Worker.
fn wrangler_advice(line: &str) -> bool {
    [
        "Scheduled Workers are not automatically triggered",
        "To manually trigger a scheduled event",
        "/cdn-cgi/local/scheduled\"",
        "#test-cron-triggers-locally",
    ]
    .iter()
    .any(|text| line.contains(text))
}

/// Pass the server's output to standard error, and once it serves, give
/// the port and say how to run each schedule.
pub(super) fn relay(
    server: &mut Child,
    schedules: Vec<(String, String)>,
) -> oneshot::Receiver<u16> {
    let (ready, port) = oneshot::channel();
    if let Some(stderr) = server.stderr.take() {
        tokio::spawn(pass(stderr, None));
    }
    if let Some(stdout) = server.stdout.take() {
        tokio::spawn(pass(stdout, Some((ready, schedules))));
    }
    port
}

async fn pass(
    stream: impl AsyncRead + Unpin,
    mut ready: Option<(oneshot::Sender<u16>, Vec<Schedule>)>,
) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if wrangler_advice(&line) {
            continue;
        }
        eprintln!("{line}");
        let port = line
            .split_once("Ready on http://127.0.0.1:")
            .and_then(|(_, address)| address.trim().parse::<u16>().ok());
        if let Some(port) = port
            && let Some((ready, schedules)) = ready.take()
        {
            if !schedules.is_empty() {
                eprintln!("Schedules do not run by themselves here. Run one now with:");
                for (worker, cron) in &schedules {
                    eprintln!("  {}", trigger(port, worker, cron));
                }
            }
            let _ = ready.send(port);
        }
    }
}
