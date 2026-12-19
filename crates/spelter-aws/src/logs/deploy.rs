use std::collections::HashMap;

use aws_sdk_cloudwatchlogs::types::LogGroup;
use spelter::{
    Apply, Delete, Error, Forecast, Found, Holder, Identity, Observation, Observe, Planning,
    Provider, Result,
};

use super::{Group, GroupAttrs, GroupProps, MADE_FOR, RETENTION_DAYS};
use crate::aws::{Aws, code, describe, is_missing};
use crate::ownership;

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

/// CloudWatch Logs' older answers give a group's ARN only with the `:*`
/// that names its streams.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    This,
    Made,
    Other,
}

#[derive(Debug, PartialEq, Eq)]
enum Evidence {
    Is(Owner),
    /// Lambda makes a function's group when the function first logs, and
    /// tags nothing it makes.
    MadeByLambda,
}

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

/// Lambda leaves a function's tags out when the caller may not list them
/// (<https://docs.aws.amazon.com/lambda/latest/api/API_GetFunction.html>).
async fn this_stacks_function(
    config: &aws_config::SdkConfig,
    identity: Identity<'_>,
    function: &str,
) -> Result<bool> {
    let lambda = aws_sdk_lambda::Client::new(config);
    match lambda.get_function().function_name(function).send().await {
        Ok(found) => {
            if let Some(error) = found.tags_error() {
                return Err(Error::conflict(format!(
                    "cannot read the tags of function {function}, which say whether its log group is this stack's: {}. The deployer needs lambda:ListTags",
                    error.message()
                )));
            }
            let instance = found.tags().and_then(|tags| tags.get(ownership::INSTANCE));
            let id = identity
                .naming_id
                .unwrap_or(identity.id)
                .strip_suffix("Logs");
            Ok(instance.zip(id).is_some_and(|(instance, id)| {
                let named = Identity {
                    id,
                    instance,
                    naming_id: None,
                    ..identity
                };
                crate::lambda::function_name(&named) == function
            }))
        }
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(describe(&error).context(format!("looking up function {function}"))),
    }
}

async fn owner(
    aws: &Aws,
    identity: Identity<'_>,
    props: &GroupProps,
    recorded: bool,
    tags: &HashMap<String, String>,
) -> Result<Option<Holder>> {
    if let Some(claim) = ownership::claim(identity, |key| tags.get(key).map(String::as_str)) {
        return Ok(Some(claim));
    }
    let function = props.function.as_deref();
    let evidence = evidence(identity, function, recorded, tags);
    let ours = match evidence {
        Evidence::Is(Owner::This) => true,
        Evidence::Is(Owner::Other) => false,
        Evidence::Is(Owner::Made) | Evidence::MadeByLambda => {
            this_stacks_function(aws.config().await, identity, function.unwrap_or_default()).await?
        }
    };
    if ours && evidence == Evidence::Is(Owner::Made) {
        return Ok(None);
    }
    Ok(Some(if ours { Holder::Ours } else { Holder::Foreign }))
}

fn unclaimed(function: &str, tags: &HashMap<String, String>) -> bool {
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
        let owner = owner(
            self,
            request.identity,
            request.props,
            request.attrs.is_some(),
            &tags(&logs, &arn(&group)?).await?,
        )
        .await?;
        let attrs = attrs(&group)?;
        Ok(owner.map(|holder| Found { attrs, holder }))
    }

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
                let arn = arn(&group)?;
                let current = self::tags(&logs, &arn).await?;
                let owner = owner(
                    self,
                    request.identity,
                    props,
                    request.attrs.is_some(),
                    &current,
                )
                .await?;
                if owner.is_some_and(|holder| !ownership::may_write(holder, request.adopting)) {
                    return Err(Error::conflict(format!(
                        "log group {name} changed ownership. Plan again"
                    )));
                }
                if current != tags {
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

    async fn delete(&self, request: Delete<'_, Group>) -> Result<()> {
        let logs = aws_sdk_cloudwatchlogs::Client::new(self.config().await);
        let name = &request.props.name;
        let Some(group) = find(&logs, name).await? else {
            return Ok(());
        };
        if owner(
            self,
            request.identity,
            request.props,
            request.attrs.is_some(),
            &tags(&logs, &arn(&group)?).await?,
        )
        .await?
        .is_some_and(|holder| holder != Holder::Ours)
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
            assert_eq!(evidence(i1, function, recorded, &theirs), is(Owner::Other));
            assert_eq!(evidence(i1, None, recorded, &theirs), is(Owner::Other));
            assert_eq!(
                evidence(i1, function, recorded, &made_for_other),
                is(Owner::Other)
            );
        }
        assert_eq!(evidence(i1, function, false, &made), is(Owner::Made));
        assert_eq!(evidence(i1, function, true, &made), is(Owner::This));
        assert_eq!(evidence(i1, function, false, &none), Evidence::MadeByLambda);
        assert_eq!(evidence(i1, function, true, &none), is(Owner::This));
        assert_eq!(evidence(i1, function, false, &foreign), is(Owner::Other));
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
        assert!(unclaimed("api-abc", &tags(&[(MADE_FOR, "api-abc")])));
        assert!(unclaimed("api-abc", &tags(&[])));
        assert!(!unclaimed("api-abc", &tags(&[(INSTANCE, "i1")])));
        assert!(!unclaimed(
            "api-abc",
            &tags(&[(INSTANCE, "i2"), (MADE_FOR, "api-abc")])
        ));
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
        assert!(check(&props("/aws/lambda/other", None, Some("api"))).is_err());
    }
}
