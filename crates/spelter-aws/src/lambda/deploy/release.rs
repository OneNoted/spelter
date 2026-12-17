//! How a new version of a function reaches its callers: all at once.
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
//! The calls in order, what a caller sees after each, and what a deploy
//! killed right after it leaves. A killed deploy is resumed by the next
//! one, which reads what is live and skips each step already done.
//!
//! 1. The secrets parameter gets a new version if a secret changed. Each
//!    published version names the parameter version it was deployed with,
//!    so callers still start with theirs.
//! 2. The role's policy grows to what both the serving version and the new
//!    one need. Callers gain permissions and lose none.
//! 3. `$LATEST` gets the new code, then (on the next pass, once Lambda has
//!    taken it) the new configuration. Nobody calls `$LATEST`. A deploy
//!    killed here leaves it half changed, and the next one finishes it.
//! 4. `$LATEST` is published. Lambda returns the version it published last
//!    when nothing changed since, so publishing again after a kill makes
//!    no second version. The revision ID makes it publish exactly what was
//!    checked, or fail and start over.
//! 5. The alias moves to that version, guarded by the alias's revision ID.
//!    New invocations run the new version from here on. Invocations
//!    already running finish on the old one: an alias is resolved when an
//!    invocation starts.
//! 6. The URL is made, on the alias, if it is not there yet. A URL from
//!    before aliases, on `$LATEST`, is removed, and with it its two
//!    permissions.
//! 7. If the new version needs less than the old one, the policy shrinks
//!    to exactly what it needs, after waiting out the old versions'
//!    timeout so that no invocation already running loses a permission.
//!    Killed during the wait, the next deploy waits again.
//! 8. Versions callers cannot reach any more are deleted. Kept are the one
//!    the alias points at, the one it pointed at when this deploy started,
//!    and the newest one below the current one, so a version is deleted
//!    one full deploy after it stopped taking new invocations at the
//!    earliest. At most three are kept.
//!
//! A rollback of the program is a deploy like any other: it publishes the
//! old code and configuration as a new version and moves the alias to it.
//!
//! [`lambda::Invoke`]: crate::lambda::Invoke

use aws_sdk_lambda::types::FunctionConfiguration;
use spelter::{Error, Result};

use super::{busy, code, describe, is_missing, ready};

/// The alias every caller uses.
pub(crate) const ALIAS: &str = "live";

/// What publishing did: the version callers now reach, and the one they
/// reached before, if the alias existed.
pub(super) struct Release {
    pub version: String,
    pub previous: Option<String>,
}

/// The version the alias points at and the alias's revision, or `None`
/// before the first deploy that published one.
pub(super) async fn alias(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
) -> Result<Option<(String, String)>> {
    match lambda
        .get_alias()
        .function_name(name)
        .name(ALIAS)
        .send()
        .await
    {
        Ok(alias) => Ok(Some((
            alias
                .function_version()
                .ok_or_else(|| Error::invalid("Lambda omitted the version of an alias"))?
                .to_owned(),
            alias.revision_id().unwrap_or_default().to_owned(),
        ))),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(describe(&error).context(format!("looking up the alias of {name}"))),
    }
}

/// Publish `$LATEST`, which this deploy has checked is what it wants, and
/// point the alias at it.
pub(super) async fn release(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    latest: &FunctionConfiguration,
    code_sha256: &str,
) -> Result<Release> {
    let before = alias(lambda, name).await?;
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
        .ok_or_else(|| Error::invalid("Lambda omitted the published version"))?
        .to_owned();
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
    // Publishing again returns this same version, so waiting for it is
    // safe to repeat.
    ready(&configuration)?;
    match &before {
        Some((current, _)) if *current == version => {}
        Some((_, revision)) => {
            lambda
                .update_alias()
                .function_name(name)
                .name(ALIAS)
                .function_version(&version)
                .revision_id(revision)
                .send()
                .await
                .map_err(|error| {
                    if code(&error) == Some("PreconditionFailedException") {
                        Error::not_ready(format!("the alias of {name} moved while it was updated"))
                    } else {
                        busy(
                            &error,
                            format!("pointing function {name} at version {version}"),
                        )
                    }
                })?;
        }
        None => {
            lambda
                .create_alias()
                .function_name(name)
                .name(ALIAS)
                .function_version(&version)
                .description("What callers of a function deployed with spelter reach")
                .send()
                .await
                .map_err(|error| {
                    busy(
                        &error,
                        format!("pointing function {name} at version {version}"),
                    )
                })?;
        }
    }
    Ok(Release {
        version,
        previous: before.map(|(version, _)| version),
    })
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

/// The versions a deploy keeps: the one callers reach, the one they
/// reached when it started, and the newest one below the current one.
pub(super) fn kept(release: &Release, versions: &[FunctionConfiguration]) -> Vec<String> {
    let current: u64 = release.version.parse().unwrap_or(u64::MAX);
    let mut kept = vec![release.version.clone()];
    kept.extend(release.previous.clone());
    kept.extend(
        versions
            .iter()
            .filter_map(number)
            .filter(|v| *v < current)
            .max()
            .map(|v| v.to_string()),
    );
    kept.sort();
    kept.dedup();
    kept
}

/// Delete the versions that are not kept. One that something else still
/// names, such as an alias someone added by hand, stays.
pub(super) async fn prune(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    versions: &[FunctionConfiguration],
    kept: &[String],
) -> Result<()> {
    for version in versions.iter().filter_map(|v| v.version()) {
        if kept.iter().any(|k| k == version) {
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

#[cfg(test)]
mod tests {
    use super::{FunctionConfiguration, Release, kept};

    fn versions(numbers: &[u64]) -> Vec<FunctionConfiguration> {
        numbers
            .iter()
            .map(|n| {
                FunctionConfiguration::builder()
                    .version(n.to_string())
                    .build()
            })
            .collect()
    }

    fn release(version: &str, previous: Option<&str>) -> Release {
        Release {
            version: version.into(),
            previous: previous.map(Into::into),
        }
    }

    #[test]
    fn a_deploy_keeps_what_callers_reach_and_reached_and_the_version_before() {
        // A normal deploy: 5 replaces 4.
        assert_eq!(
            kept(&release("5", Some("4")), &versions(&[1, 2, 3, 4, 5])),
            ["4", "5"]
        );
        // Resumed after the alias moved: 4 is still the one before.
        assert_eq!(
            kept(&release("5", Some("5")), &versions(&[3, 4, 5])),
            ["4", "5"]
        );
        // 5 was published but never served before 6 replaced it: 4,
        // which served until now, stays too.
        assert_eq!(
            kept(&release("6", Some("4")), &versions(&[3, 4, 5, 6])),
            ["4", "5", "6"]
        );
        // The first version.
        assert_eq!(kept(&release("1", None), &versions(&[1])), ["1"]);
    }
}
