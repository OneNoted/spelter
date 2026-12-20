//! Lambda keeps a published version unchanged, and an invocation already
//! running when an alias moves finishes on the version it started on.
//! Lambda documents only that publishing `$LATEST` publishes nothing new
//! when nothing changed, not which version it then returns.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_lambda::types::FunctionConfiguration;
use spelter::{Error, Result};

use super::{busy, code, describe, is_missing, ready};

pub(crate) const ALIAS: &str = "live";

const DESCRIPTION: &str = "What callers of a function deployed with spelter reach.";

pub(crate) const DRAIN_CAP: u64 = 60;

/// Lambda's longest timeout: 1,800 seconds, per
/// <https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html>.
pub(crate) const LONGEST_TIMEOUT: u64 = 1800;

pub(crate) fn drain(timeout: u64, full: bool) -> u64 {
    let timeout = timeout.min(LONGEST_TIMEOUT);
    if full {
        timeout
    } else {
        timeout.min(DRAIN_CAP)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Draining {
    pub version: String,
    pub until: SystemTime,
}

impl Draining {
    pub fn remaining(&self, full: bool) -> Duration {
        let longest = Duration::from_secs(drain(LONGEST_TIMEOUT, full));
        self.until
            .duration_since(SystemTime::now())
            .unwrap_or_default()
            .min(longest)
    }
}

pub(super) struct Alias {
    pub version: String,
    pub revision: String,
    pub draining: Option<Draining>,
}

fn description(draining: Option<&Draining>) -> String {
    match draining {
        None => DESCRIPTION.to_owned(),
        Some(Draining { version, until }) => {
            let until = until
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            format!("{DESCRIPTION} Version {version} may run until {until} (seconds since 1970).")
        }
    }
}

fn draining(description: &str) -> Option<Draining> {
    let rest = description
        .strip_prefix(DESCRIPTION)?
        .strip_prefix(" Version ")?;
    let (version, rest) = rest.split_once(" may run until ")?;
    let until = rest.strip_suffix(" (seconds since 1970).")?.parse().ok()?;
    version.parse::<u64>().ok()?;
    Some(Draining {
        version: version.to_owned(),
        until: UNIX_EPOCH + Duration::from_secs(until),
    })
}

pub(super) async fn alias(lambda: &aws_sdk_lambda::Client, name: &str) -> Result<Option<Alias>> {
    match lambda
        .get_alias()
        .function_name(name)
        .name(ALIAS)
        .send()
        .await
    {
        Ok(alias) => Ok(Some(Alias {
            version: alias
                .function_version()
                .ok_or_else(|| Error::invalid("Lambda omitted the version of an alias"))?
                .to_owned(),
            revision: alias.revision_id().unwrap_or_default().to_owned(),
            draining: alias.description().and_then(draining),
        })),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(describe(&error).context(format!("looking up the alias of {name}"))),
    }
}

pub(super) async fn publish(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    latest: &FunctionConfiguration,
    code_sha256: &str,
) -> Result<FunctionConfiguration> {
    let published = lambda
        .publish_version()
        .function_name(name)
        .set_revision_id(latest.revision_id().map(str::to_owned))
        .send()
        .await
        .map_err(|error| {
            if code(&error) == Some("PreconditionFailedException") {
                Error::not_ready(format!("function {name} changed while it was published"))
            } else {
                busy(&error, format!("publishing function {name}"))
            }
        })?;
    let version = published
        .version()
        .ok_or_else(|| Error::invalid("Lambda omitted the published version"))?;
    if published.code_sha256() != Some(code_sha256) {
        return Err(Error::conflict(format!(
            "version {version} of function {name} does not hold the code this deploy uploaded"
        )));
    }
    let configuration = FunctionConfiguration::builder()
        .function_name(format!("{name}:{version}"))
        .set_state(published.state().cloned())
        .set_state_reason(published.state_reason().map(str::to_owned))
        .set_last_update_status(published.last_update_status().cloned())
        .set_last_update_status_reason(published.last_update_status_reason().map(str::to_owned))
        .build();
    // Publishing again publishes nothing new.
    ready(&configuration)?;
    Ok(FunctionConfiguration::builder()
        .version(version)
        .set_code_sha256(published.code_sha256().map(str::to_owned))
        .set_role(published.role().map(str::to_owned))
        .set_architectures(Some(published.architectures().to_vec()))
        .set_memory_size(published.memory_size())
        .set_timeout(published.timeout())
        .set_environment(published.environment().cloned())
        .set_logging_config(published.logging_config().cloned())
        .build())
}

pub(super) async fn point(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    before: Option<&Alias>,
    version: &str,
    draining: Option<&Draining>,
) -> Result<()> {
    let doing = || format!("pointing function {name} at version {version}");
    match before {
        Some(alias) => {
            lambda
                .update_alias()
                .function_name(name)
                .name(ALIAS)
                .function_version(version)
                .description(description(draining))
                .revision_id(&alias.revision)
                .send()
                .await
                .map_err(|error| moved(&error, name).unwrap_or_else(|| busy(&error, doing())))?;
        }
        None => {
            lambda
                .create_alias()
                .function_name(name)
                .name(ALIAS)
                .function_version(version)
                .description(description(draining))
                .send()
                .await
                .map_err(|error| busy(&error, doing()))?;
        }
    }
    Ok(())
}

pub(super) async fn drained(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    alias: &Alias,
) -> Result<()> {
    lambda
        .update_alias()
        .function_name(name)
        .name(ALIAS)
        .description(description(None))
        .revision_id(&alias.revision)
        .send()
        .await
        .map_err(|error| {
            moved(&error, name)
                .unwrap_or_else(|| busy(&error, format!("updating the alias of {name}")))
        })?;
    Ok(())
}

fn moved<E>(
    error: &aws_sdk_lambda::error::SdkError<E, aws_sdk_lambda::config::http::HttpResponse>,
    name: &str,
) -> Option<Error>
where
    E: aws_sdk_lambda::error::ProvideErrorMetadata,
{
    (code(error) == Some("PreconditionFailedException"))
        .then(|| Error::not_ready(format!("the alias of {name} changed while it was updated")))
}

pub(super) async fn versions(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
) -> Result<Vec<FunctionConfiguration>> {
    let mut pages = lambda
        .list_versions_by_function()
        .function_name(name)
        .into_paginator()
        .send();
    let mut versions = Vec::new();
    while let Some(page) = pages.next().await {
        let page =
            page.map_err(|error| describe(&error).context(format!("listing versions of {name}")))?;
        versions.extend(
            page.versions()
                .iter()
                .filter(|v| number(v).is_some())
                .cloned(),
        );
    }
    versions.sort_by_key(number);
    Ok(versions)
}

fn number(version: &FunctionConfiguration) -> Option<u64> {
    version.version()?.parse().ok()
}

pub(super) async fn prune(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    versions: &[FunctionConfiguration],
    keep: &[&str],
) -> Result<()> {
    for version in versions.iter().filter_map(|v| v.version()) {
        if keep.contains(&version) {
            continue;
        }
        match lambda
            .delete_function()
            .function_name(name)
            .qualifier(version)
            .send()
            .await
        {
            Ok(_) => {}
            Err(error) if is_missing(&error) => {}
            Err(error) if code(&error) == Some("ResourceConflictException") => {}
            Err(error) => {
                return Err(describe(&error)
                    .context(format!("deleting version {version} of function {name}")));
            }
        }
    }
    Ok(())
}

pub(super) async fn wait(draining: &Draining, full: bool, local: bool) {
    if !local {
        tokio::time::sleep(draining.remaining(full)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{DESCRIPTION, Draining, description, drain, draining};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn a_deploy_waits_at_most_a_minute_unless_asked_to_wait_out_the_whole_timeout() {
        assert_eq!(drain(10, false), 10);
        assert_eq!(drain(900, false), 60);
        assert_eq!(drain(900, true), 900);
        assert_eq!(drain(1800, true), 1800);
        assert_eq!(drain(u64::MAX, true), 1800);
    }

    #[test]
    fn the_alias_says_which_version_drains_until_when_and_nothing_else_reads_as_that() {
        let marked = Draining {
            version: "7".into(),
            until: UNIX_EPOCH + Duration::from_secs(1_766_052_000),
        };
        let text = description(Some(&marked));
        assert!(text.len() <= 256, "{text}");
        assert_eq!(draining(&text), Some(marked));
        assert_eq!(draining(&description(None)), None);
        assert_eq!(draining(DESCRIPTION), None);
        assert_eq!(draining(""), None);
        for version in ["x", "$LATEST"] {
            let edited =
                format!("{DESCRIPTION} Version {version} may run until 9 (seconds since 1970).");
            assert_eq!(draining(&edited), None);
        }
    }

    #[test]
    fn what_remains_of_a_wait_is_never_more_than_one_whole_wait() {
        let at = |until| Draining {
            version: "3".into(),
            until,
        };
        let now = SystemTime::now();
        let far = at(now + Duration::from_secs(100_000));
        assert_eq!(far.remaining(false), Duration::from_secs(60));
        assert_eq!(far.remaining(true), Duration::from_secs(1800));
        assert_eq!(
            at(now - Duration::from_secs(5)).remaining(true),
            Duration::ZERO
        );
        let soon = at(now + Duration::from_secs(30)).remaining(false);
        assert!((Duration::from_secs(28)..=Duration::from_secs(30)).contains(&soon));
    }
}
