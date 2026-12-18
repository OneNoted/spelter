//! Read logs from the current, confirmed generations in a stage.
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::SystemTime;

use futures_util::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};
use spelter_core::{Error, Identity, LogQuery, Observe, Result, Row, Status};

use crate::Providers;

/// A log line with the logical resource ID supplied by the stage.
#[derive(Clone, Debug)]
pub struct LogEntry {
    pub id: String,
    pub timestamp: SystemTime,
    pub source: Option<String>,
    pub message: String,
}

impl Providers {
    /// Verify every selected source before polling any. Return the last N
    /// entries across all providers, or merge live streams as lines arrive.
    pub async fn logs(
        &self,
        stack: &str,
        stage: &str,
        rows: Vec<Row>,
        mut query: LogQuery,
    ) -> Result<BoxStream<'static, Result<LogEntry>>> {
        if query.limit == Some(0) {
            return Err(Error::invalid("log limit must be positive"));
        }
        let limit = query
            .limit
            .unwrap_or(if query.tail { usize::MAX } else { 100 });
        if query.tail {
            query.since.get_or_insert_with(SystemTime::now);
        } else {
            query.limit = Some(limit);
        }
        let rows = Row::index(rows)?;
        let mut sources = Vec::new();
        for row in rows.values() {
            if row.kind() == spelter_core::ACTION {
                continue;
            }
            let generation = row.current();
            let provider = self
                .select(row.kind(), generation.provider())
                .ok_or_else(|| {
                    Error::invalid(format!(
                        "restore the provider configuration for {} to read logs",
                        row.id()
                    ))
                })?;
            if generation.version() != provider.version() {
                return Err(Error::conflict(format!(
                    "{} needs a provider state upgrade before reading logs",
                    row.id()
                )));
            }
            let target = Observe {
                identity: Identity {
                    stack,
                    stage,
                    id: row.id(),
                    instance: generation.instance(),
                    naming_id: generation.naming_id(),
                },
                props: &generation.inputs().props,
                attrs: generation.attrs(),
            };
            let Some(lines) = provider.logs(target, query)? else {
                continue;
            };
            if row.status() != Status::Live
                || generation.destination() != provider.destination().await?.as_deref()
                || !provider
                    .observe(target)
                    .await?
                    .is_some_and(|live| live.is_ours())
            {
                return Err(Error::conflict(format!(
                    "cannot confirm ownership and destination of {} for logs",
                    row.id()
                )));
            }
            let id = row.id().to_owned();
            sources.push(lines.filter_map(move |line| {
                let entry = match line {
                    Ok(line) if query.since.is_some_and(|since| line.timestamp < since) => None,
                    Ok(line) => Some(Ok(LogEntry {
                        id: id.clone(),
                        timestamp: line.timestamp,
                        source: line.source,
                        message: line.message,
                    })),
                    Err(error) => Some(Err(error.context(format!("reading logs of {id}")))),
                };
                futures_util::future::ready(entry)
            }));
        }
        if sources.is_empty() {
            return Err(Error::invalid(
                "no selected resources support logs. Check state list for this stage",
            ));
        }
        let mut merged = stream::select_all(sources);
        if query.tail {
            return Ok(merged.take(limit).boxed());
        }
        // Keep only the newest entries across all streams. Sequence numbers
        // preserve duplicates and provider order at identical timestamps.
        let mut latest = BinaryHeap::new();
        let mut sequence = 0u64;
        while let Some(line) = merged.try_next().await? {
            latest.push(Reverse((
                line.timestamp,
                sequence,
                line.id,
                line.source,
                line.message,
            )));
            sequence += 1;
            if latest.len() > limit {
                latest.pop();
            }
        }
        Ok(stream::iter(latest.into_sorted_vec().into_iter().rev().map(
            |Reverse((timestamp, _, id, source, message))| {
                Ok(LogEntry {
                    id,
                    timestamp,
                    source,
                    message,
                })
            },
        ))
        .boxed())
    }
}
