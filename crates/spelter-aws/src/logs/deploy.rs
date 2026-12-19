//! Managing a log group: its name, its tags and its retention.

use std::collections::HashMap;

use aws_sdk_cloudwatchlogs::types::LogGroup;
use spelter::{
    Apply, Delete, Error, Forecast, Found, Identity, Observation, Observe, Planning, Provider,
    Result,
};

use super::{Group, GroupAttrs, GroupProps, MADE_FOR, RETENTION_DAYS};
use crate::aws::{Aws, code, describe, is_missing};
use crate::ownership;

/// The group named exactly `name`, if there is one.
pub(crate) async fn find(
    logs: &aws_sdk_cloudwatchlogs::Client,
    name: &str,
) -> Result<Option<LogGroup>> {
    let found = logs
        .describe_log_groups()
        .log_group_name_prefix(name)
        .send()
        .await
        .map_err(|error| describe(&error).context(format!("looking up log group {name}")))?;
    Ok(found
        .log_groups()
        .iter()
        .find(|group| group.log_group_name() == Some(name))
        .cloned())
}

/// A group's ARN without the `:*` that names its streams. Older answers
/// give only the ARN with it.
fn arn(group: &LogGroup) -> Result<String> {
    group
        .log_group_arn()
        .map(str::to_owned)
        .or_else(|| group.arn().map(|arn| arn.trim_end_matches(":*").to_owned()))
        .ok_or_else(|| Error::invalid("CloudWatch Logs omitted a log group's ARN"))
}

fn attrs(group: &LogGroup) -> Result<GroupAttrs> {
    Ok(GroupAttrs {
        name: group.log_group_name().unwrap_or_default().to_owned(),
        arn: arn(group)?,
        retention: group.retention_in_days().map(|days| days as u32),
    })
}

/// What CloudWatch Logs accepts, refused before anything is changed.
fn check(props: &GroupProps) -> Result<()> {
    let name = &props.name;
    if name.is_empty()
        || name.len() > 512
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-/#".contains(c))
    {
        return Err(Error::invalid(format!(
            "{name:?} is not a log group name: 1 to 512 letters, digits and the characters . _ - / #"
        )));
    }
    if let Some(days) = props.retention
        && !RETENTION_DAYS.contains(&days)
    {
        return Err(Error::invalid(format!(
            "CloudWatch Logs keeps events for one of {RETENTION_DAYS:?} days, not {days} (see https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_PutRetentionPolicy.html)"
        )));
    }
    if let Some(function) = &props.function
        && *name != crate::lambda::log_group_name(function)
    {
        return Err(Error::invalid(format!(
            "the log group of function {function} is named after it, not {name:?}"
        )));
    }
    Ok(())
}

async fn tags(logs: &aws_sdk_cloudwatchlogs::Client, arn: &str) -> Result<HashMap<String, String>> {
    let tags = logs
        .list_tags_for_resource()
        .resource_arn(arn)
        .send()
        .await
        .map_err(|error| describe(&error).context(format!("reading the tags of {arn}")))?;
    Ok(tags.tags().cloned().unwrap_or_default())
}

/// Whose a group is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    /// This instance's, by one of the kinds of evidence [`evidence`] takes.
    This,
    /// Made by its function's deploy, which could not wait for this
    /// instance (see [`MADE_FOR`]), and not yet applied as this
    /// instance's. It becomes this instance's when it is.
    Made,
    /// Someone else's.
    Other,
}

/// What a group's tags say about whose it is.
#[derive(Debug, PartialEq, Eq)]
enum Evidence {
    Is(Owner),
    /// No tags at all, under the name of a function, and never applied as
    /// this instance's: the group Lambda makes when a function first logs.
    /// Lambda tags nothing it makes, so the tags cannot say whose it is;
    /// its function can.
    MadeByLambda,
}

/// Whose a group is, from its tags: `identity` is this group's,
/// `function` the function it is declared for, and `recorded` whether it
/// was applied as this instance's before. A name alone is never evidence.
///
/// - A tag of this instance means this instance's, and a tag of another
///   always means someone else's.
/// - With no instance tag, a group that is not a function's is this
///   instance's only if it was recorded and still carries this stack's,
///   stage's and resource's tags, as every AWS resource is judged.
/// - With no instance tag, a function's group tagged as made for that
///   function is the one its deploy made, and one tagged as made for
///   another function is someone else's, recorded or not.
/// - Otherwise a function's group that was recorded is this instance's,
///   one with no tags at all is Lambda's own, and one that carries only
///   other tags is someone else's: a person put them there.
fn evidence(
    identity: Identity<'_>,
    function: Option<&str>,
    recorded: bool,
    tags: &HashMap<String, String>,
) -> Evidence {
    let tag = |key: &str| tags.get(key).map(String::as_str);
    match tag(ownership::INSTANCE) {
        Some(tagged) if tagged == identity.instance => return Evidence::Is(Owner::This),
        Some(_) => return Evidence::Is(Owner::Other),
        None => {}
    }
    let Some(function) = function else {
        return Evidence::Is(if ownership::owns(identity, recorded, tag) {
            Owner::This
        } else {
            Owner::Other
        });
    };
    match tag(MADE_FOR) {
        Some(made_for) if made_for == function => {
            Evidence::Is(if recorded { Owner::This } else { Owner::Made })
        }
        Some(_) => Evidence::Is(Owner::Other),
        None if recorded => Evidence::Is(Owner::This),
        None if tags.is_empty() => Evidence::MadeByLambda,
        None => Evidence::Is(Owner::Other),
    }
}

/// Whether `function` is a Lambda function spelter deployed: it carries
/// an instance tag, the only tag a function has. Its name ends in a suffix
/// only that instance has, so the untagged group under its name is the one
/// Lambda made for it.
///
/// The tag does not say which stack deployed the function. A group
/// declared by hand for another stack's function is therefore taken as
/// this stack's if it has no tags at all; a function's own group never is
/// another stack's.
///
/// Lambda leaves a function's tags out when the caller may not list them
/// (<https://docs.aws.amazon.com/lambda/latest/api/API_GetFunction.html>).
/// That is not an answer, and is refused as one.
async fn deployed_by_spelter(config: &aws_config::SdkConfig, function: &str) -> Result<bool> {
    let lambda = aws_sdk_lambda::Client::new(config);
    match lambda.get_function().function_name(function).send().await {
        Ok(found) => {
            if let Some(error) = found.tags_error() {
                return Err(Error::conflict(format!(
                    "cannot read the tags of function {function}, which say whether its log group is this stack's: {}. The deployer needs lambda:ListTags",
                    error.message()
                )));
            }
            Ok(found
                .tags()
                .is_some_and(|tags| tags.contains_key(ownership::INSTANCE)))
        }
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(describe(&error).context(format!("looking up function {function}"))),
    }
}

async fn owner(
    aws: &Aws,
    logs: &aws_sdk_cloudwatchlogs::Client,
    identity: Identity<'_>,
    props: &GroupProps,
    recorded: bool,
    group: &LogGroup,
) -> Result<(Owner, HashMap<String, String>)> {
    let tags = tags(logs, &arn(group)?).await?;
    let function = props.function.as_deref();
    let owner = match evidence(identity, function, recorded, &tags) {
        Evidence::Is(owner) => owner,
        Evidence::MadeByLambda => {
            let function = function.unwrap_or_default();
            if deployed_by_spelter(aws.config().await, function).await? {
                Owner::This
            } else {
                Owner::Other
            }
        }
    };
    Ok((owner, tags))
}

/// Whether the group of `function` with these tags is one its function
/// still answers for: no resource has applied it, and either the
/// function's deploy made it or Lambda did. A group that carries any
/// instance tag is its resource's to delete or someone else's, and so is
/// one that a person tagged or that was made for another function.
fn unclaimed(function: &str, tags: &HashMap<String, String>) -> bool {
    // Without an instance tag, the identity passed is never compared.
    let nobody = Identity {
        stack: "",
        stage: "",
        id: "",
        instance: "",
        naming_id: None,
    };
    !tags.contains_key(ownership::INSTANCE)
        && matches!(
            evidence(nobody, Some(function), false, tags),
            Evidence::Is(Owner::Made) | Evidence::MadeByLambda
        )
}

/// Delete the log group of `function` if the function still answers for
/// it (see [`unclaimed`]). Either way no resource in state holds it, and
/// the group goes with its function.
///
/// Only the delete of a function reaches this, and the engine deletes
/// only a generation its state records. That record stands here for what
/// the group's own resource asks the function's tags: the function was
/// this stack's, under a name only its instance has. It still holds when
/// the function is already gone, as on a retry after a crash, where the
/// tags can no longer be asked.
pub(crate) async fn delete_unclaimed(
    logs: &aws_sdk_cloudwatchlogs::Client,
    function: &str,
) -> Result<()> {
    let name = crate::lambda::log_group_name(function);
    let Some(group) = find(logs, &name).await? else {
        return Ok(());
    };
    if !unclaimed(function, &tags(logs, &arn(&group)?).await?) {
        return Ok(());
    }
    match logs.delete_log_group().log_group_name(&name).send().await {
        Ok(_) => Ok(()),
        Err(error) if is_missing(&error) => Ok(()),
        Err(error) => Err(describe(&error).context(format!("deleting log group {name}"))),
    }
}

impl Provider<Group> for Aws {
    fn describe(&self, _: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description::bindings_only()
    }

    async fn destination(&self) -> Result<Option<String>> {
        self.destination_id().await
    }

    /// Every deploy looks: a group deleted by hand would otherwise leave
    /// its function with nowhere to write until someone checked for drift.
    fn observation(&self) -> Observation {
        Observation::Always
    }

    fn physical_key(&self, _: Identity<'_>, props: &GroupProps) -> Result<String> {
        Ok(props.name.clone())
    }

    fn holds(&self, _: &GroupProps) -> Option<String> {
        Some("the log history in it".to_owned())
    }

    async fn list(&self) -> Result<Vec<GroupAttrs>> {
        let logs = aws_sdk_cloudwatchlogs::Client::new(self.config().await);
        let mut pages = logs.describe_log_groups().into_paginator().send();
        let mut groups = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|error| describe(&error))?;
            for group in page.log_groups() {
                groups.push(attrs(group)?);
            }
        }
        Ok(groups)
    }

    async fn observe(&self, request: Observe<'_, Group>) -> Result<Option<Found<GroupAttrs>>> {
        let logs = aws_sdk_cloudwatchlogs::Client::new(self.config().await);
        let Some(group) = find(&logs, &request.props.name).await? else {
            return Ok(None);
        };
        let (owner, _) = owner(
            self,
            &logs,
            request.identity,
            request.props,
            request.attrs.is_some(),
            &group,
        )
        .await?;
        let attrs = attrs(&group)?;
        Ok(match owner {
            Owner::This => Some(Found::ours(attrs)),
            // As the plan said, the deploy creates it: it did, a moment
            // early, so that the function never ran without it.
            Owner::Made => None,
            Owner::Other => Some(Found::foreign(attrs)),
        })
    }

    /// A group's name, ARN and retention follow from its props.
    async fn plan(&self, request: Planning<'_, Group>) -> Result<Forecast<Group>> {
        let forecast = request.forecast();
        let Some(props) = request.props else {
            return Ok(forecast);
        };
        check(props)?;
        let identity = self.identity().await?;
        Ok(forecast.attrs(&GroupAttrs {
            arn: format!(
                "arn:{}:logs:{}:{}:log-group:{}",
                identity.partition, identity.region, identity.account_id, props.name
            ),
            name: props.name.clone(),
            retention: props.retention,
        }))
    }

    async fn apply(&self, request: Apply<'_, Group>) -> Result<GroupAttrs> {
        let logs = aws_sdk_cloudwatchlogs::Client::new(self.config().await);
        let props = request.props;
        check(props)?;
        let name = &props.name;
        let tags: HashMap<String, String> = ownership::tags(request.identity).collect();
        let group = match find(&logs, name).await? {
            Some(group) => {
                let (owner, current) = owner(
                    self,
                    &logs,
                    request.identity,
                    props,
                    request.attrs.is_some(),
                    &group,
                )
                .await?;
                if !request.adopting && owner == Owner::Other {
                    return Err(Error::conflict(format!(
                        "log group {name} belongs to something else; deploy with --adopt to take it over"
                    )));
                }
                if current != tags {
                    let arn = arn(&group)?;
                    logs.tag_resource()
                        .resource_arn(&arn)
                        .set_tags(Some(tags))
                        .send()
                        .await
                        .map_err(|error| {
                            describe(&error).context(format!("tagging log group {name}"))
                        })?;
                }
                group
            }
            None => {
                // Tagged as it is made, so a retry after a crash finds it
                // as this instance's.
                match logs
                    .create_log_group()
                    .log_group_name(name)
                    .set_tags(Some(tags))
                    .send()
                    .await
                {
                    Ok(_) => {}
                    Err(error) if code(&error) == Some("ResourceAlreadyExistsException") => {}
                    Err(error) => {
                        return Err(describe(&error).context(format!("creating log group {name}")));
                    }
                }
                return Err(Error::not_ready(format!(
                    "CloudWatch Logs is creating {name}"
                )));
            }
        };
        let live = group.retention_in_days().map(|days| days as u32);
        match (props.retention, live) {
            (Some(days), live) if live != Some(days) => {
                logs.put_retention_policy()
                    .log_group_name(name)
                    .retention_in_days(days as i32)
                    .send()
                    .await
                    .map_err(|error| {
                        describe(&error).context(format!("setting the retention of {name}"))
                    })?;
            }
            (None, Some(_)) => {
                logs.delete_retention_policy()
                    .log_group_name(name)
                    .send()
                    .await
                    .map_err(|error| {
                        describe(&error).context(format!("removing the retention of {name}"))
                    })?;
            }
            _ => {}
        }
        Ok(GroupAttrs {
            retention: props.retention,
            ..attrs(&group)?
        })
    }

    /// Its events go with it.
    async fn delete(&self, request: Delete<'_, Group>) -> Result<()> {
        let logs = aws_sdk_cloudwatchlogs::Client::new(self.config().await);
        let name = &request.props.name;
        let Some(group) = find(&logs, name).await? else {
            return Ok(());
        };
        if owner(
            self,
            &logs,
            request.identity,
            request.props,
            request.attrs.is_some(),
            &group,
        )
        .await?
        .0 == Owner::Other
        {
            return Err(Error::conflict(format!("no longer own log group {name}")));
        }
        match logs.delete_log_group().log_group_name(name).send().await {
            Ok(_) => Ok(()),
            Err(error) if is_missing(&error) => Ok(()),
            Err(error) => Err(describe(&error).context(format!("deleting log group {name}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Evidence, GroupProps, MADE_FOR, Owner, check, evidence, unclaimed};
    use crate::ownership::INSTANCE;
    use spelter::Identity;
    use std::collections::HashMap;

    #[test]
    fn a_group_is_this_stacks_only_by_evidence_and_another_instances_tag_says_otherwise() {
        let tags = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        let is = Evidence::Is;
        let i1 = Identity {
            stack: "notes",
            stage: "test",
            id: "ApiLogs",
            instance: "i1",
            naming_id: None,
        };
        let function = Some("api-abc");
        let ours = tags(&[(INSTANCE, "i1")]);
        let theirs = tags(&[(INSTANCE, "i2")]);
        let made = tags(&[(MADE_FOR, "api-abc")]);
        let made_for_other = tags(&[(MADE_FOR, "api-xyz")]);
        let none = tags(&[]);
        let foreign = tags(&[("team", "audit")]);
        for recorded in [false, true] {
            assert_eq!(evidence(i1, function, recorded, &ours), is(Owner::This));
            assert_eq!(evidence(i1, None, recorded, &ours), is(Owner::This));
            // Another instance's tag wins over the name and over state.
            assert_eq!(evidence(i1, function, recorded, &theirs), is(Owner::Other));
            assert_eq!(evidence(i1, None, recorded, &theirs), is(Owner::Other));
            assert_eq!(
                evidence(i1, function, recorded, &made_for_other),
                is(Owner::Other)
            );
        }
        // Made by the function's deploy: created by the resource's plan,
        // then this stack's.
        assert_eq!(evidence(i1, function, false, &made), is(Owner::Made));
        assert_eq!(evidence(i1, function, true, &made), is(Owner::This));
        // Untagged under a function's name: Lambda's own, if spelter
        // deployed the function.
        assert_eq!(evidence(i1, function, false, &none), Evidence::MadeByLambda);
        assert_eq!(evidence(i1, function, true, &none), is(Owner::This));
        // Someone else's tags and no instance: theirs until recorded.
        assert_eq!(evidence(i1, function, false, &foreign), is(Owner::Other));
        // A group of no function goes by the tags every resource has.
        assert_eq!(evidence(i1, None, true, &none), is(Owner::Other));
        let labelled = tags(&[
            ("spelter:stack", "notes"),
            ("spelter:stage", "test"),
            ("spelter:id", "ApiLogs"),
        ]);
        assert_eq!(evidence(i1, None, true, &labelled), is(Owner::This));
        assert_eq!(evidence(i1, None, false, &labelled), is(Owner::Other));
    }

    #[test]
    fn a_function_answers_only_for_a_group_no_one_has_claimed_or_marked() {
        let tags = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        // Its deploy made the group, or Lambda did: it goes with the
        // function.
        assert!(unclaimed("api-abc", &tags(&[(MADE_FOR, "api-abc")])));
        assert!(unclaimed("api-abc", &tags(&[])));
        // Any instance tag: its resource's to delete, or someone else's.
        assert!(!unclaimed("api-abc", &tags(&[(INSTANCE, "i1")])));
        assert!(!unclaimed(
            "api-abc",
            &tags(&[(INSTANCE, "i2"), (MADE_FOR, "api-abc")])
        ));
        // Made for another function, or marked by a person.
        assert!(!unclaimed("api-abc", &tags(&[(MADE_FOR, "api-xyz")])));
        assert!(!unclaimed("api-abc", &tags(&[("team", "audit")])));
    }

    fn props(name: &str, retention: Option<u32>, function: Option<&str>) -> GroupProps {
        GroupProps {
            name: name.into(),
            retention,
            function: function.map(Into::into),
        }
    }

    #[test]
    fn a_group_takes_only_what_cloudwatch_logs_accepts() {
        assert!(check(&props("/aws/lambda/api", Some(30), Some("api"))).is_ok());
        assert!(check(&props("/audit", None, None)).is_ok());
        for days in [0, 2, 31, 366, 3654] {
            let refused = check(&props("/audit", Some(days), None)).unwrap_err();
            assert!(refused.to_string().contains("3653"), "{refused}");
        }
        assert!(check(&props("", None, None)).is_err());
        assert!(check(&props("has space", None, None)).is_err());
        assert!(check(&props(&"a".repeat(513), None, None)).is_err());
        // A function's group is named after the function.
        assert!(check(&props("/aws/lambda/other", None, Some("api"))).is_err());
    }
}
