use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use spelter::{Error, LogLine, LogQuery, LogStream, Result};

use super::{Aws, describe, is_missing};

fn millis(time: SystemTime) -> Result<i64> {
    Ok(time.duration_since(UNIX_EPOCH)?.as_millis().try_into()?)
}

/// Lambda's default group for a function's logs, where a function deployed
/// without a logging configuration sends them
/// (<https://docs.aws.amazon.com/lambda/latest/api/API_LoggingConfig.html>).
pub(super) fn default_group(function: &str) -> String {
    format!("/aws/lambda/{function}")
}

pub(super) fn source(aws: Aws, group: String, query: LogQuery) -> LogStream {
    Box::pin(async_stream::try_stream! {
        let client = aws_sdk_cloudwatchlogs::Client::new(aws.config().await);
        let mut from = millis(query.since.unwrap_or_else(|| SystemTime::now() - Duration::from_secs(3600)))?;
        let mut seen = BTreeMap::new();
        loop {
            let to = millis(SystemTime::now())?;
            // Newest first is refused for a start before 2024-01-01.
            // https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_FilterLogEvents.html
            let newest = !query.tail && from >= 1_704_067_200_000;
            let mut remaining = if newest { query.limit.unwrap_or(100) } else { usize::MAX };
            let mut token = None;
            while from < to && remaining > 0 {
                let request = client.filter_log_events()
                    .log_group_name(&group)
                    .start_time(from)
                    .end_time(to)
                    .start_from_head(!newest)
                    .limit(remaining.min(10_000) as i32)
                    .set_next_token(token.clone());
                let page = match request.send().await {
                    Ok(page) => page,
                    Err(error) if is_missing(&error) => break,
                    Err(error) => Err(describe(&error))?,
                };
                for event in page.events.unwrap_or_default() {
                    let time = event.timestamp.ok_or_else(|| Error::invalid("missing CloudWatch timestamp"))?;
                    if query.tail {
                        let id = event.event_id.ok_or_else(|| Error::invalid("missing CloudWatch event ID"))?;
                        if seen.insert(id, time).is_some() { continue; }
                    }
                    let timestamp = UNIX_EPOCH.checked_add(Duration::from_millis(time.try_into()?))
                        .ok_or_else(|| Error::invalid("invalid CloudWatch timestamp"))?;
                    if let Some(message) = event.message {
                        yield LogLine { timestamp, source: event.log_stream_name, message };
                        remaining -= 1;
                        if remaining == 0 { break; }
                    }
                }
                if page.next_token.is_none() || token == page.next_token { break; }
                token = page.next_token;
            }
            if !query.tail { break; }
            from = from.max(to.saturating_sub(30_000));
            seen.retain(|_, time| *time >= from);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    })
}
