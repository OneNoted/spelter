use std::num::NonZeroUsize;
use std::time::{Duration, SystemTime};

use jiff::Timestamp;

#[derive(clap::Args)]
pub struct LogArgs {
    /// Logical IDs or globs, comma-separated or repeated. Defaults to all sources.
    #[arg(long, short = 'r', value_delimiter = ',')]
    pub resource: Vec<String>,
    /// Read entries since this RFC 3339 timestamp or duration, such as 30m or 1h.
    #[arg(long, value_parser = since)]
    pub since: Option<SystemTime>,
    /// Return the newest N entries (default 100). With --tail, stop after N entries.
    #[arg(long)]
    pub limit: Option<NonZeroUsize>,
    /// Follow new entries until stopped or all sources end.
    #[arg(long, short = 't')]
    pub tail: bool,
    /// Print JSON. A live tail emits one object per line.
    #[arg(long)]
    pub json: bool,
}

fn since(value: &str) -> Result<SystemTime, &'static str> {
    let invalid = || "expected a timestamp with offset or a duration such as 30s, 15m, 1h or 2d";
    if let Ok(timestamp) = value.parse::<Timestamp>() {
        return Ok(timestamp.into());
    }
    let Some((unit, number)) = value.as_bytes().split_last() else {
        return Err(invalid());
    };
    let seconds = match unit {
        b's' => 1,
        b'm' => 60,
        b'h' => 3600,
        b'd' => 86400,
        _ => return Err(invalid()),
    };
    let n: u64 = std::str::from_utf8(number)
        .ok()
        .and_then(|n| n.parse().ok())
        .ok_or_else(invalid)?;
    let duration = Duration::from_secs(n.checked_mul(seconds).ok_or_else(invalid)?);
    let time = SystemTime::now()
        .checked_sub(duration)
        .ok_or_else(invalid)?;
    Timestamp::try_from(time).map_err(|_| invalid())?;
    Ok(time)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_cutoffs_without_overflow_or_implicit_time_zones() {
        assert_eq!(
            since("1970-01-01T01:00:00+01:00").unwrap(),
            SystemTime::UNIX_EPOCH
        );
        for (input, seconds) in [("1s", 1), ("12m", 720), ("3h", 10800), ("1d", 86400)] {
            let age = since(input).unwrap().elapsed().unwrap().as_secs();
            assert!((seconds..=seconds + 1).contains(&age));
        }
        for bad in [
            "",
            "m",
            "1w",
            "y☃",
            "-5d",
            "2026-01-01",
            "9999999999999999999d",
        ] {
            assert!(since(bad).is_err(), "{bad}");
        }
    }
}
