//! Workers Logs history. A follow re-reads a short overlapping interval
//! instead of creating a remote tail session.
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use spelter::{Error, LogLine, LogQuery, LogStream, Observe, Result, ResultExt};

use super::{Cloudflare, WorkerScript};

#[derive(Deserialize)]
struct Report {
    events: Events,
}

#[derive(Deserialize)]
struct Events {
    events: Vec<Event>,
}

#[derive(Deserialize)]
struct Event {
    timestamp: u64,
    #[serde(rename = "$metadata")]
    meta: Metadata,
    #[serde(rename = "$workers")]
    worker: Worker,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    id: String,
    message: Option<String>,
    error: Option<String>,
    request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Worker {
    script_name: String,
    script_version: Version,
}

#[derive(Deserialize)]
struct Version {
    id: String,
}

fn millis(time: SystemTime) -> Result<u64> {
    Ok(time.duration_since(UNIX_EPOCH)?.as_millis().try_into()?)
}

pub(super) fn source(
    cloud: &Cloudflare,
    target: Observe<'_, WorkerScript>,
    query: LogQuery,
) -> Result<LogStream> {
    let service = target.props.service(target.identity);
    service.validate()?;
    let version = target
        .attrs
        .and_then(|attrs| attrs.version.clone())
        .ok_or_else(|| Error::conflict("Worker logs require a deployed version"))?;
    let path = format!(
        "/accounts/{}/workers/observability/telemetry/query",
        service.account_id
    );
    let cloud = cloud.clone();
    Ok(Box::pin(async_stream::try_stream! {
        let api = cloud.api().await?;
        let mut from = millis(query.since.unwrap_or_else(|| SystemTime::now() - Duration::from_secs(3600)))?;
        let mut seen = BTreeMap::new();
        loop {
            let to = millis(SystemTime::now())?;
            let mut remaining = query.limit.unwrap_or(usize::MAX);
            let mut offset = None;
            let mut cursors = BTreeSet::new();
            while from < to && remaining > 0 {
                let limit = remaining.min(2000);
                let mut body = json!({
                    "queryId": "events", "view": "events",
                    "timeframe": {"from": from, "to": to},
                    "limit": limit,
                    "parameters": {"filters": [
                        {"key": "$workers.scriptName", "operation": "eq", "type": "string", "value": service.name},
                        {"key": "$workers.scriptVersion.id", "operation": "eq", "type": "string", "value": version}
                    ]},
                });
                if let Some(cursor) = &offset {
                    body["offset"] = json!(cursor);
                    body["offsetDirection"] = json!("next");
                }
                let request = api.request(Method::POST, &path).json(&body);
                let report: Report = api.send(request).await
                    .context("querying Workers Logs. Check Workers Observability read access")?;
                let events = report.events.events;
                let count = events.len();
                for event in events {
                    if event.worker.script_name != service.name || event.worker.script_version.id != version {
                        Err(Error::conflict("Workers Logs returned an event outside the deployed version"))?;
                    }
                    offset = Some(event.meta.id.clone());
                    if seen.insert(event.meta.id, event.timestamp).is_some() {
                        continue;
                    }
                    if event.timestamp < from || event.timestamp > to {
                        continue;
                    }
                    if let Some(message) = event.meta.message.or(event.meta.error) {
                        let timestamp = UNIX_EPOCH.checked_add(Duration::from_millis(event.timestamp))
                            .ok_or_else(|| Error::invalid("invalid Workers Logs timestamp"))?;
                        yield LogLine { timestamp, source: event.meta.request_id, message };
                        remaining -= 1;
                        if remaining == 0 { break; }
                    }
                }
                if count < limit || remaining == 0 { break; }
                // Every event on a page may already be in the overlap.
                // Track forward progress by cursor, not by messages emitted.
                if !cursors.insert(offset.clone()) {
                    Err(Error::invalid("Workers Logs repeated a page cursor"))?;
                }
            }
            if !query.tail { break; }
            // Workers Logs can arrive after the initial query. Keep event IDs
            // for the overlap so equal messages from distinct calls survive.
            from = from.max(to.saturating_sub(30_000));
            seen.retain(|_, time| *time >= from);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }))
}
