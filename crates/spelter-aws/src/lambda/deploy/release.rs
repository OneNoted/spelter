//! How a new version of a function reaches its callers: all at once, and
//! nothing an older version needs goes before that version's callers have.
//!
//! A function's code and its configuration are two calls on `$LATEST`.
//! The program refuses to start when the wiring it is handed does not
//! match its bindings, so a caller that reached `$LATEST` between the two
//! calls, or after a deploy that stopped between them, got a function that
//! cannot start. Callers therefore never reach `$LATEST`. Everything that
//! starts the function names its [`ALIAS`]: the ARN [`lambda::Invoke`] is
//! granted on and calls, the function URL with its two permissions, and a
//! queue's event source mapping. A deploy prepares `$LATEST`, publishes it
//! as a version, which Lambda keeps unchanged, and then moves the alias:
//! one call after which every new invocation runs the new code with the
//! new configuration.
//!
//! An invocation already running when the alias moves finishes on the
//! version it started on, for as long as that version's timeout. Until it
//! has, that version is *draining*, and nothing it needs may go: not a
//! statement of the role's policy, not the secrets parameter it reads at
//! a cold start, not the version itself. The alias's description says which
//! version is draining and until when, so that a deploy that stops during
//! the wait leaves the time with the function, and the next deploy waits
//! only for what remains. The wait is the old version's timeout, at most a
//! minute unless the function was declared with
//! [`let_old_invocations_finish`]. At most one version drains at a time.
//!
//! The calls in order, what a caller sees after each, and what a deploy
//! killed right after it leaves. A killed deploy is resumed by the next
//! one, which reads what is live and skips each step already done.
//!
//! 0. Nothing changes until the role's policy is known to fit IAM's limit
//!    with both the statements the version callers reach needs and those
//!    the new one needs.
//! 1. The secrets parameter gets a new version if a secret changed. Each
//!    published version names the parameter version it was deployed with,
//!    so callers still start with theirs. A parameter the new version does
//!    not need is not removed here; see 9.
//! 2. The role's policy grows to what both the serving version and the new
//!    one need. Callers gain permissions and lose none.
//!
//!    **Removal**: statements in the policy that are not in the shape this
//!    provider writes. No deploy wrote them, so no version needs them.
//! 3. `$LATEST` gets the new code, then (on the next pass, once Lambda has
//!    taken it) the new configuration. Nothing the stack declares calls
//!    `$LATEST`. A deploy killed here leaves it half changed, and the next
//!    one finishes it.
//!
//!    A function deployed before aliases is the exception: its callers
//!    reached `$LATEST`. Before anything here changes it, `$LATEST` is
//!    published as it is and the alias is created on that version.
//!
//!    On every deploy, before `$LATEST` changes, each event source mapping
//!    that starts the function unqualified and carries this stage's tags
//!    is pointed at the alias, so it starts the earlier code with its
//!    earlier configuration until step 7: a mapping from before aliases,
//!    or one somebody pointed back since. The plan names each, whatever
//!    else the deploy changes. Only a function whose alias someone
//!    deleted has none to point them at until step 7 makes it. The tags
//!    are all the evidence there is: the function cannot know its
//!    subscriptions' instances, so a mapping tagged by hand with this
//!    stack's and stage's names beside an instance is taken for theirs.
//!
//!    Any other caller that names `$LATEST` itself can still meet the new
//!    code with the old configuration between the two calls, on every
//!    deploy: the URL from before aliases until step 8 removes it, a
//!    function of the earlier program until the same deploy moves it to
//!    the alias, and whatever outside the stack invokes the function
//!    unqualified, such as a mapping someone made by hand, which is left
//!    as it is and which the plan names.
//! 4. The function's log group is created if it does not exist, so that no
//!    version callers can reach lacks one; see `ensure_log_group`.
//! 5. `$LATEST` is published. The revision ID makes it publish exactly what
//!    was checked, or fail and start over. Lambda documents only that it
//!    publishes nothing new when nothing changed, not which version it then
//!    returns, so nothing here depends on getting the previous number back:
//!    a new number for the version callers already reach is not moved to
//!    (6), and is deleted as any version callers do not reach.
//!
//!    **Removal**: every version other than the alias's, the draining one
//!    and the one just published. None of them can be running an
//!    invocation: the alias never pointed at them, or they drained before
//!    the alias moved on from the version after them. This bounds the
//!    versions to three even when every deploy stops between publishing
//!    and step 9.
//! 6. If an earlier deploy left a version draining and the alias is about
//!    to move again, the rest of that wait passes first.
//!
//!    **Removal**: that version, once its time is up.
//! 7. The alias moves to the new version, guarded by the alias's revision
//!    ID, and its description says that the version it left drains until
//!    now plus the wait. New invocations run the new version from here on.
//!    For a function deployed before aliases, the alias already points at
//!    `$LATEST` as it was, published in step 3, and that version drains.
//!    One whose `$LATEST` already was what the deploy wants gets its alias
//!    here, and `$LATEST`, which its callers reached, drains, for the
//!    longer of its old and new timeouts.
//! 8. The URL is made, on the alias, if it is not there yet.
//!
//!    **Removal**: the URL of the alias if the function no longer has one,
//!    and a URL from before aliases, on `$LATEST`, each with its two
//!    permissions. A URL is a way in, not something a version needs: from
//!    here new requests to it fail, which the plan said, and requests
//!    already inside Lambda run on.
//! 9. If anything remains to be removed, the deploy waits until the
//!    draining version's time is up.
//!
//!    **Removal**, after the move and after the wait, because the draining
//!    version may need each: the policy statements the new version does not
//!    need; the secrets parameter, if the new version has no secret; the
//!    managed `AWSLambdaBasicExecutionRole`, from roles deployed before the
//!    function had its own logging statement; every version but the
//!    alias's. Then the description is cleared.
//!
//!    With nothing to remove, the deploy does not wait: the draining
//!    version is deleted only if its time is already up, and otherwise by
//!    a later deploy, at step 5 or 6.
//!
//! A rollback of the program is a deploy like any other: it publishes the
//! old code and configuration as a new version and moves the alias to it.
//!
//! [`lambda::Invoke`]: crate::lambda::Invoke
//! [`let_old_invocations_finish`]: crate::lambda::Function::let_old_invocations_finish

use spelter::futures::{StreamExt, TryStreamExt, stream};
use std::collections::BTreeSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_lambda::types::FunctionConfiguration;
use spelter::{Error, Result};

use super::{busy, code, describe, is_missing, ready};

/// The alias every caller uses.
pub(crate) const ALIAS: &str = "live";

/// The alias's description when no version is draining.
const DESCRIPTION: &str = "What callers of a function deployed with spelter reach.";

/// The longest a deploy waits, by default, before it removes what the
/// version callers left may still need.
pub(crate) const DRAIN_CAP: u64 = 60;

/// Lambda's longest timeout: 1,800 seconds, per
/// <https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html>.
pub(crate) const LONGEST_TIMEOUT: u64 = 1800;

/// How long a version whose timeout is `timeout` seconds may still be
/// running an invocation after callers left it, as far as a deploy waits.
pub(crate) fn drain(timeout: u64, full: bool) -> u64 {
    let timeout = timeout.min(LONGEST_TIMEOUT);
    if full {
        timeout
    } else {
        timeout.min(DRAIN_CAP)
    }
}

/// A version callers have left that may still be running invocations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Draining {
    /// A version number, or `$LATEST` for a function deployed before
    /// aliases.
    pub version: String,
    /// Seconds since 1970, by the deployer's clock.
    pub until: u64,
}

impl Draining {
    /// Seconds left to wait, never more than one whole wait from now: a
    /// clock ahead of this one, or a description edited by hand, cannot
    /// hold a deploy longer than that.
    pub fn remaining(&self, full: bool) -> u64 {
        self.until
            .saturating_sub(now())
            .min(drain(LONGEST_TIMEOUT, full))
    }
}

/// The alias as a deploy reads it.
pub(super) struct Alias {
    /// The version callers reach.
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

/// What [`description`] wrote, or `None` for anything else, including the
/// description an alias had before it said this.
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

/// The alias, or `None` before the first deploy that published a version.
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

/// Publish `$LATEST`, which this deploy has checked is what it wants, and
/// wait until Lambda can run it.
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
            // `$LATEST` changed since it was read: start over from what is
            // there now.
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
    // Publishing again publishes nothing new, so waiting is safe to repeat.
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

/// An event source mapping that starts a function at `$LATEST`: it names
/// the function unqualified.
pub(super) struct OnLatest {
    pub uuid: String,
    /// The ARN of what it reads, a queue or a stream.
    pub source: String,
    /// Whether this stack's stage made it, by its tags: only such a mapping
    /// is moved to the alias.
    pub ours: bool,
}

pub(super) struct Subscriptions {
    names: BTreeSet<String>,
    queues: BTreeSet<String>,
}

impl Subscriptions {
    pub(super) fn new<'a>(
        identity: spelter::Identity<'_>,
        props: impl IntoIterator<Item = &'a super::FunctionProps>,
    ) -> Self {
        let mut names = BTreeSet::new();
        let former = props
            .into_iter()
            .flat_map(|p| &p.former_subscriptions)
            .collect::<Vec<_>>();
        for id in std::iter::once(identity.id).chain(identity.naming_id) {
            names.insert(format!("{id}Subscription"));
            for old in &former {
                names.insert(if let Some(absolute) = old.strip_prefix('/') {
                    absolute.to_owned()
                } else if let Some((parent, _)) = id.rsplit_once('/') {
                    format!("{parent}/{old}")
                } else {
                    old.to_string()
                });
            }
        }
        Self {
            names,
            queues: BTreeSet::new(),
        }
    }

    pub(super) fn add(&mut self, may: Option<&str>, arn: Option<&str>) {
        if may == Some("consume")
            && let Some(arn) = arn
            && arn.split(':').nth(2) == Some("sqs")
        {
            self.queues.insert(arn.to_owned());
        }
    }
}

pub(super) async fn on_latest(
    lambda: &aws_sdk_lambda::Client,
    identity: spelter::Identity<'_>,
    name: &str,
    subscriptions: &Subscriptions,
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
                .filter(|_| subscriptions.queues.contains(source))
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
                mapping.ours =
                    crate::ownership::subscription(identity, &subscriptions.names, |key| {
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
        "the event source mapping {} from {} starts $LATEST and carries this stage's tags, so this deploy points it at {alias_arn}",
        mapping.uuid, mapping.source
    )
}

/// What a plan says of a mapping that starts the function at `$LATEST`
/// and is not this stack's: it is left as it is, and what that means.
pub(super) fn left_on_latest(mapping: &OnLatest, alias_arn: &str) -> String {
    format!(
        "the event source mapping {} from {} is not this stack's, so it is left starting $LATEST; a deploy changes $LATEST's code and then its configuration, and between the two it can start the new code with the old configuration. Point it at {alias_arn} to have it start what callers reach",
        mapping.uuid, mapping.source
    )
}

/// Point every mapping of this stack that starts `name` at `$LATEST` at
/// the alias instead, `alias_arn`, and leave every other one as it is.
/// Before aliases a function's mappings named it unqualified; Lambda takes
/// a version or alias ARN as a mapping's function, and changes it in place
/// (<https://docs.aws.amazon.com/lambda/latest/api/API_UpdateEventSourceMapping.html>).
/// The mapping's own resource then finds it by its UUID and agrees.
pub(super) async fn mappings_to_alias(
    lambda: &aws_sdk_lambda::Client,
    identity: spelter::Identity<'_>,
    name: &str,
    alias_arn: &str,
    subscriptions: &Subscriptions,
) -> Result<()> {
    for mapping in on_latest(lambda, identity, name, subscriptions).await? {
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

/// Point the alias at `version`, creating it if `before` is `None`, and
/// say in its description which version drains until when.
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

/// Say that no version drains any more.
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

/// The alias changed since it was read: start over from what is there now.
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

/// Every published version, oldest first.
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

/// Delete every version but those in `keep`. One that something else
/// still names, such as an alias someone added by hand, stays.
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

/// Wait out what remains of `draining`. Handlers that run on this machine
/// have no invocations in Lambda to wait for.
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
        // Lambda's longest timeout is 1,800 seconds; nothing waits longer.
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
