use std::collections::HashMap;

use aws_sdk_cloudwatchlogs::types::LogGroup;
use spelter::{
    Apply, AsRecorded, Delete, Error, Evidence, Forecast, Found, Identity, Mark, Observation,
    Observe, Parent, Planning, Provider, Result,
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
        created: group.creation_time(),
    })
}

fn as_recorded(group: &LogGroup, recorded: Option<&GroupAttrs>) -> AsRecorded {
    match (recorded.and_then(|r| r.created), group.creation_time()) {
        (Some(recorded), Some(found)) if recorded == found => AsRecorded::Same,
        (Some(_), Some(_)) => AsRecorded::Different,
        _ => AsRecorded::Unknown,
    }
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

/// Lambda leaves a function's tags out when the caller may not list them
/// (<https://docs.aws.amazon.com/lambda/latest/api/API_GetFunction.html>).
async fn function_mark(config: &aws_config::SdkConfig, function: &str) -> Result<Mark> {
    let lambda = aws_sdk_lambda::Client::new(config);
    match lambda.get_function().function_name(function).send().await {
        Ok(found) => {
            if let Some(error) = found.tags_error() {
                return Err(Error::conflict(format!(
                    "cannot read the tags of function {function}, which say whether its log group is this stack's: {}. The deployer needs lambda:ListTags",
                    error.message()
                )));
            }
            let tags = found.tags();
            let instance = tags.and_then(|tags| tags.get(ownership::INSTANCE)).cloned();
            Ok(Mark {
                instance,
                ..Mark::default()
            })
        }
        Err(error) if is_missing(&error) => Ok(Mark::default()),
        Err(error) => Err(describe(&error).context(format!("looking up function {function}"))),
    }
}

fn its_function<'a>(
    props: &'a GroupProps,
    applied: bool,
    tags: &HashMap<String, String>,
) -> Option<&'a str> {
    let function = props.function.as_deref()?;
    let its = match tags.get(MADE_FOR) {
        Some(made) => made == function,
        None => applied,
    };
    (its && !tags.contains_key(ownership::INSTANCE)).then_some(function)
}

fn group_evidence(
    tags: &HashMap<String, String>,
    function: Option<(&str, Mark)>,
    recorded: AsRecorded,
) -> Evidence {
    Evidence {
        recorded,
        parent: function.map(|(name, mark)| Parent {
            kind: crate::lambda::TYPE.to_owned(),
            address: name.to_owned(),
            mark,
        }),
        ..ownership::evidence(|key| tags.get(key).map(String::as_str))
    }
}

async fn evidence(
    aws: &Aws,
    props: &GroupProps,
    (group, recorded): (&LogGroup, Option<&GroupAttrs>),
    applied: bool,
    tags: &HashMap<String, String>,
) -> Result<Evidence> {
    let function = match its_function(props, applied, tags) {
        Some(name) => Some((name, function_mark(aws.config().await, name).await?)),
        None => None,
    };
    Ok(group_evidence(tags, function, as_recorded(group, recorded)))
}

fn unclaimed(function: &str, tags: &HashMap<String, String>) -> bool {
    !tags.contains_key(ownership::INSTANCE)
        && tags.get(MADE_FOR).is_some_and(|made| made == function)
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
        let tags = tags(&logs, &arn(&group)?).await?;
        let found = (&group, request.attrs);
        let evidence = evidence(self, request.props, found, request.attrs.is_some(), &tags).await?;
        Ok(Some(Found::new(attrs(&group)?, evidence)))
    }

    async fn plan(&self, request: Planning<'_, Group>) -> Result<Forecast<Group>> {
        let forecast = request.forecast();
        let Some(props) = request.props else {
            return Ok(forecast);
        };
        check(props)?;
        let identity = self.identity().await?;
        let kept = request.prior.filter(|_| !request.changes.prop("name"));
        let created = kept.and_then(|prior| prior.attrs.created);
        let forecast = forecast.attrs(&GroupAttrs {
            arn: format!(
                "arn:{}:logs:{}:{}:log-group:{}",
                identity.partition, identity.region, identity.account_id, props.name
            ),
            name: props.name.clone(),
            retention: props.retention,
            created,
        });
        Ok(match created {
            Some(_) => forecast,
            None => forecast.unknown(|group| &group.created),
        })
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
                let recorded = (&group, request.attrs);
                let confirmed = request.confirmed();
                let found = evidence(self, props, recorded, confirmed, &current).await?;
                if !request.may_write(&found) {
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
        let tags = tags(&logs, &arn(&group)?).await?;
        let recorded = (&group, request.attrs);
        let found = evidence(
            self,
            request.props,
            recorded,
            request.attrs.is_some(),
            &tags,
        )
        .await?;
        if !request.may_write(&found) {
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
    use super::{GroupProps, MADE_FOR, check, group_evidence, its_function, unclaimed};
    use crate::ownership::INSTANCE;
    use spelter::{AsRecorded, Identity, Mark, Verdict, judge};
    use std::collections::HashMap;

    fn tags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn a_group_is_this_stacks_by_its_own_tags_or_by_the_function_it_was_made_for() {
        let i1 = Identity {
            stack: "notes",
            stage: "test",
            id: "ApiLogs",
            instance: "i1",
            naming_id: None,
        };
        let labelled = [
            ("spelter:stack", "notes"),
            ("spelter:stage", "test"),
            ("spelter:id", "ApiLogs"),
        ];
        let tagged = |instance| tags(&[&labelled[..], &[(INSTANCE, instance)]].concat());
        let made = tags(&[(MADE_FOR, "api-abc")]);
        let group = props("/aws/lambda/api-abc", None, Some("api-abc"));
        let verdict = |tags: HashMap<String, String>, confirmed, parent_ours| {
            let function = its_function(&group, confirmed, &tags);
            let function = function.map(|name| (name, Mark::default()));
            let evidence = group_evidence(&tags, function, AsRecorded::Unknown);
            judge(&evidence, i1, confirmed, parent_ours)
        };
        for confirmed in [false, true] {
            assert_eq!(verdict(tagged("i1"), confirmed, None), Verdict::Ours);
            assert_eq!(verdict(tagged("i2"), confirmed, None), Verdict::Foreign);
            let other = tags(&[(MADE_FOR, "api-xyz")]);
            assert_eq!(verdict(other, confirmed, Some(true)), Verdict::Foreign);
            assert_eq!(
                verdict(made.clone(), confirmed, Some(false)),
                Verdict::Foreign
            );
            assert_eq!(verdict(tags(&[]), confirmed, None), Verdict::Foreign);
            assert_eq!(
                verdict(tags(&[("team", "audit")]), confirmed, None),
                Verdict::Foreign
            );
            assert_eq!(
                verdict(tags(&[(INSTANCE, "i1")]), confirmed, None),
                Verdict::Foreign
            );
        }
        assert_eq!(verdict(made.clone(), false, Some(true)), Verdict::Made);
        assert_eq!(verdict(made, true, Some(true)), Verdict::Ours);
        for bare in [tags(&[]), tags(&[("team", "audit")])] {
            assert_eq!(verdict(bare.clone(), true, Some(true)), Verdict::Ours);
            assert_eq!(verdict(bare.clone(), true, Some(false)), Verdict::Foreign);
            assert_eq!(verdict(bare, false, Some(true)), Verdict::Foreign);
        }
        assert_eq!(verdict(tags(&labelled), true, None), Verdict::Ours);
        assert_eq!(verdict(tags(&labelled), false, None), Verdict::Foreign);
        let bare = props("/aws/lambda/api-abc", None, None);
        assert!(its_function(&bare, true, &tags(&[(MADE_FOR, "api-abc")])).is_none());
        let instance = tags(&[(MADE_FOR, "api-abc"), (INSTANCE, "i2")]);
        assert!(its_function(&group, true, &instance).is_none());
    }

    #[test]
    fn a_group_whose_tags_were_removed_is_still_the_one_applied() {
        use super::{GroupAttrs, LogGroup, as_recorded};
        let i1 = Identity {
            stack: "notes",
            stage: "test",
            id: "Audit",
            instance: "i1",
            naming_id: None,
        };
        let found = |created| {
            LogGroup::builder()
                .log_group_name("/audit")
                .creation_time(created)
                .build()
        };
        let applied = GroupAttrs {
            name: "/audit".into(),
            arn: "arn:aws:logs:us-east-1:123456789012:log-group:/audit".into(),
            retention: None,
            created: Some(1_797_000_000_000),
        };
        let before = GroupAttrs {
            created: None,
            ..applied.clone()
        };
        let verdict = |created, recorded: Option<&GroupAttrs>, confirmed| {
            let recorded = as_recorded(&found(created), recorded);
            judge(
                &group_evidence(&tags(&[]), None, recorded),
                i1,
                confirmed,
                None,
            )
        };
        let made = 1_797_000_000_000;
        assert_eq!(verdict(made, Some(&applied), true), Verdict::Ours);
        assert_eq!(verdict(made + 1, Some(&applied), true), Verdict::Replaced);
        assert_eq!(verdict(made, Some(&applied), false), Verdict::Foreign);
        assert_eq!(verdict(made, Some(&before), true), Verdict::Foreign);
        assert_eq!(verdict(made, None, true), Verdict::Foreign);
    }

    #[test]
    fn a_function_answers_only_for_a_group_no_one_has_claimed_or_marked() {
        assert!(unclaimed("api-abc", &tags(&[(MADE_FOR, "api-abc")])));
        assert!(!unclaimed("api-abc", &tags(&[])));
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
