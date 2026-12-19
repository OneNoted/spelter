//! Lambda keeps a published version unchanged, and an invocation already
//! running when an alias moves finishes on the version it started on.
//! Lambda documents only that publishing `$LATEST` publishes nothing new
//! when nothing changed, not which version it then returns.

use spelter::futures::{StreamExt, TryStreamExt, stream};
use std::collections::BTreeSet;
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
    pub until: u64,
}

impl Draining {
    pub fn remaining(&self, full: bool) -> u64 {
        self.until
            .saturating_sub(now())
            .min(drain(LONGEST_TIMEOUT, full))
    }
}

pub(super) struct Alias {
    pub version: String,
    pub revision: String,
    pub draining: Option<Draining>,
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

fn description(draining: Option<&Draining>) -> String {
    match draining {
        None => DESCRIPTION.to_owned(),
        Some(Draining { version, until }) => {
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
    (version == "$LATEST" || version.parse::<u64>().is_ok()).then(|| Draining {
        version: version.to_owned(),
        until,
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
        .build())
}

pub(super) struct OnLatest {
    pub uuid: String,
    pub source: String,
    pub ours: bool,
}

pub(super) fn consumed_queues(queues: Vec<String>) -> BTreeSet<String> {
    queues
        .into_iter()
        .filter(|arn| arn.split(':').nth(2) == Some("sqs"))
        .collect()
}

pub(super) async fn on_latest(
    lambda: &aws_sdk_lambda::Client,
    identity: spelter::Identity<'_>,
    name: &str,
    queues: &BTreeSet<String>,
) -> Result<Vec<OnLatest>> {
    let unqualified = format!(":function:{name}");
    let mut pages = lambda
        .list_event_source_mappings()
        .function_name(name)
        .into_paginator()
        .send();
    let mut found = Vec::new();
    while let Some(page) = pages.next().await {
        let page = match page {
            Ok(page) => page,
            Err(error) if is_missing(&error) => return Ok(Vec::new()),
            Err(error) => {
                return Err(describe(&error)
                    .context(format!("listing the event source mappings of {name}")));
            }
        };
        for mapping in page.event_source_mappings() {
            let (Some(arn), Some(uuid)) = (mapping.function_arn(), mapping.uuid()) else {
                continue;
            };
            if !arn.ends_with(&unqualified) {
                continue;
            }
            let source = mapping.event_source_arn().unwrap_or_default();
            let candidate = mapping
                .event_source_mapping_arn()
                .filter(|_| queues.contains(source))
                .map(str::to_owned);
            found.push((
                OnLatest {
                    uuid: uuid.to_owned(),
                    source: source.to_owned(),
                    ours: false,
                },
                candidate,
            ));
        }
    }
    stream::iter(found)
        .map(|(mut mapping, arn)| async move {
            if let Some(arn) = arn {
                let tags = lambda
                    .list_tags()
                    .resource(arn)
                    .send()
                    .await
                    .map_err(|error| {
                        describe(&error)
                            .context(format!("reading the tags of the mapping {}", mapping.uuid))
                    })?;
                mapping.ours = crate::ownership::subscription(identity, |key| {
                    tags.tags()?.get(key).map(String::as_str)
                });
            }
            Ok(mapping)
        })
        .buffered(16)
        .try_collect()
        .await
}

pub(super) fn moved_to_alias(mapping: &OnLatest, alias_arn: &str) -> String {
    format!(
        "the event source mapping {} from {} starts $LATEST, reads a queue this function consumes and carries this stage's tags, so this deploy points it at {alias_arn}",
        mapping.uuid, mapping.source
    )
}

pub(super) fn left_on_latest(mapping: &OnLatest, alias_arn: &str) -> String {
    format!(
        "the event source mapping {} from {} stays on $LATEST because its queue or tags do not match. Point it at {alias_arn} to avoid running new code with old settings",
        mapping.uuid, mapping.source
    )
}

/// Lambda takes a version or alias ARN as a mapping's function, and
/// changes it in place
/// (<https://docs.aws.amazon.com/lambda/latest/api/API_UpdateEventSourceMapping.html>).
pub(super) async fn mappings_to_alias(
    lambda: &aws_sdk_lambda::Client,
    identity: spelter::Identity<'_>,
    name: &str,
    alias_arn: &str,
    queues: &BTreeSet<String>,
) -> Result<()> {
    for mapping in on_latest(lambda, identity, name, queues).await? {
        if !mapping.ours {
            continue;
        }
        let uuid = &mapping.uuid;
        lambda
            .update_event_source_mapping()
            .uuid(uuid)
            .function_name(alias_arn)
            .send()
            .await
            .map_err(|error| match code(&error) {
                // A mapping that is still changing state cannot be
                // updated yet.
                Some("ResourceInUseException") => Error::not_ready(format!(
                    "the queue mapping {uuid} of {name} is changing state"
                )),
                _ => describe(&error)
                    .context(format!("pointing the queue mapping {uuid} at {alias_arn}")),
            })?;
    }
    Ok(())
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
        tokio::time::sleep(Duration::from_secs(draining.remaining(full))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{DESCRIPTION, Draining, description, drain, draining, now};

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
        for version in ["7", "$LATEST"] {
            let marked = Draining {
                version: version.into(),
                until: 1_766_052_000,
            };
            let text = description(Some(&marked));
            assert!(text.len() <= 256, "{text}");
            assert_eq!(draining(&text), Some(marked));
        }
        assert_eq!(draining(&description(None)), None);
        assert_eq!(draining(DESCRIPTION), None);
        assert_eq!(draining(""), None);
        let edited = format!("{DESCRIPTION} Version x may run until 9 (seconds since 1970).");
        assert_eq!(draining(&edited), None);
    }

    #[test]
    fn what_remains_of_a_wait_is_never_more_than_one_whole_wait() {
        let far = Draining {
            version: "3".into(),
            until: now() + 100_000,
        };
        assert_eq!(far.remaining(false), 60);
        assert_eq!(far.remaining(true), 1800);
        let past = Draining {
            version: "3".into(),
            until: now().saturating_sub(5),
        };
        assert_eq!(past.remaining(true), 0);
        let soon = Draining {
            version: "3".into(),
            until: now() + 30,
        };
        assert!((28..=30).contains(&soon.remaining(false)));
    }
}
