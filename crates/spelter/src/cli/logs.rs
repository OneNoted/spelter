use std::io;
use std::num::NonZeroUsize;

use futures::TryStreamExt;
use jiff::Timestamp;
use serde_json::json;

use crate::{App, Error, LogQuery, Options, Result};

use spelter_cli::LogArgs;

pub(super) async fn run(app: &App, mut options: Options, args: LogArgs) -> Result<()> {
    options.include = args.resource.iter().map(|s| s.trim().to_owned()).collect();
    let query = LogQuery {
        since: args.since,
        limit: args.limit.map(NonZeroUsize::get),
        tail: args.tail,
    };
    let mut entries = app.logs(&options, query).await?;
    let mut history = Vec::new();
    while let Some(entry) = entries.try_next().await? {
        let timestamp = Timestamp::try_from(entry.timestamp)
            .map_err(|_| Error::invalid("invalid log timestamp"))?;
        let text = if args.json {
            let item = json!({"id": entry.id, "timestamp": timestamp.to_string(), "source": entry.source, "message": entry.message});
            if !args.tail {
                history.push(item);
                continue;
            }
            item.to_string()
        } else {
            // Terminal control sequences are data, even when printed by a deployed app.
            let mut line = format!("{timestamp} [{}", entry.id);
            if let Some(source) = entry.source {
                line.push(' ');
                line.push_str(&source);
            }
            line.push_str("] ");
            line.push_str(&entry.message);
            let mut safe = String::new();
            for c in line.chars() {
                if c.is_control() {
                    safe.extend(c.escape_debug());
                } else {
                    safe.push(c);
                }
            }
            safe
        };
        match super::write_stdout(|out| writeln!(out, "{text}")) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            result => result?,
        }
    }
    if args.json && !args.tail {
        super::print_json(&serde_json::Value::Array(history))?;
    }
    Ok(())
}
