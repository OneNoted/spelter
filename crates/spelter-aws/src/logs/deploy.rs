use std::collections::HashMap;

use aws_sdk_cloudwatchlogs::types::LogGroup;
use spelter::{
    Apply, AsRecorded, Delete, Error, Evidence, Forecast, Found, Identity, NameOptions,
    Observation, Observe, Planning, Provider, Result,
};

use super::{Group, GroupAttrs, GroupProps, RETENTION_DAYS};
use crate::aws::{Aws, code, describe, is_missing};
use crate::ownership;

/// The longest group name CloudWatch Logs takes, from
/// <https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_CreateLogGroup.html>.
const LONGEST: usize = 512;

/// Lambda names a function's default group `/aws/lambda/` followed by the
/// function's name
/// (<https://docs.aws.amazon.com/lambda/latest/api/API_LoggingConfig.html>).
const FUNCTIONS: &str = "/aws/lambda/";

fn group_name(identity: Identity<'_>, props: &GroupProps) -> String {
    props.name.clone().unwrap_or_else(|| {
        let options = NameOptions::default().max_length(LONGEST - FUNCTIONS.len());
        format!("{FUNCTIONS}{}", identity.physical_name_with(&options))
    })
}

async fn find(logs: &aws_sdk_cloudwatchlogs::Client, name: &str) -> Result<Option<LogGroup>> {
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

fn evidence(
    tags: &HashMap<String, String>,
    group: &LogGroup,
    recorded: Option<&GroupAttrs>,
) -> Evidence {
    let recorded = match (recorded.and_then(|r| r.created), group.creation_time()) {
        (Some(recorded), Some(found)) if recorded == found => AsRecorded::Same,
        (Some(_), Some(_)) => AsRecorded::Different,
        _ => AsRecorded::Unknown,
    };
    Evidence {
        recorded,
        ..ownership::evidence(|key| tags.get(key).map(String::as_str))
    }
}

fn check(name: &str, props: &GroupProps) -> Result<()> {
    if name.is_empty()
        || name.len() > LONGEST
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

    fn physical_key(&self, identity: Identity<'_>, props: &GroupProps) -> Result<String> {
        Ok(group_name(identity, props))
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
        let name = group_name(request.identity, request.props);
        let Some(group) = find(&logs, &name).await? else {
            return Ok(None);
        };
        let tags = tags(&logs, &arn(&group)?).await?;
        let evidence = evidence(&tags, &group, request.attrs);
        Ok(Some(Found::new(attrs(&group)?, evidence)))
    }

    async fn plan(&self, request: Planning<'_, Group>) -> Result<Forecast<Group>> {
        let forecast = request.forecast();
        let Some(props) = request.props else {
            return Ok(forecast);
        };
        let name = group_name(request.identity, props);
        check(&name, props)?;
        let identity = self.identity().await?;
        let kept = request.prior.filter(|_| !request.changes.prop("name"));
        let created = kept.and_then(|prior| prior.attrs.created);
        let forecast = forecast.attrs(&GroupAttrs {
            arn: format!(
                "arn:{}:logs:{}:{}:log-group:{name}",
                identity.partition, identity.region, identity.account_id
            ),
            name,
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
        let name = &group_name(request.identity, props);
        check(name, props)?;
        let tags: HashMap<String, String> = ownership::tags(request.identity).collect();
        let group = match find(&logs, name).await? {
            Some(group) => {
                let arn = arn(&group)?;
                let current = self::tags(&logs, &arn).await?;
                if !request.may_write(&evidence(&current, &group, request.attrs)) {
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
        let name = &group_name(request.identity, request.props);
        let Some(group) = find(&logs, name).await? else {
            return Ok(());
        };
        let tags = tags(&logs, &arn(&group)?).await?;
        if !request.may_write(&evidence(&tags, &group, request.attrs)) {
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
    use super::{GroupAttrs, GroupProps, LogGroup, check, evidence, group_name};
    use crate::ownership::INSTANCE;
    use spelter::{Identity, Judged, Verdict, judge};
    use std::collections::HashMap;

    const I1: Identity<'static> = Identity {
        stack: "notes",
        stage: "test",
        id: "ApiLogs",
        instance: "0123456789abcdef0123456789abcdef",
        naming_id: None,
    };

    const MADE: i64 = 1_797_000_000_000;

    fn tags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn found(created: i64) -> LogGroup {
        LogGroup::builder()
            .log_group_name("/aws/lambda/api")
            .creation_time(created)
            .build()
    }

    fn applied(created: Option<i64>) -> GroupAttrs {
        GroupAttrs {
            name: "/aws/lambda/api".into(),
            arn: "arn:aws:logs:us-east-1:123456789012:log-group:/aws/lambda/api".into(),
            retention: None,
            created,
        }
    }

    #[test]
    fn a_group_is_this_stacks_by_its_own_tags_or_its_creation_time() {
        let labelled = [
            ("spelter:stack", "notes"),
            ("spelter:stage", "test"),
            ("spelter:id", "ApiLogs"),
        ];
        let tagged = |instance| tags(&[&labelled[..], &[(INSTANCE, instance)]].concat());
        let recorded = applied(Some(MADE));
        let verdict = |tags: HashMap<String, String>, confirmed: bool| {
            let evidence = evidence(&tags, &found(MADE), confirmed.then_some(&recorded));
            judge(&evidence, I1, confirmed, None).verdict
        };
        for confirmed in [false, true] {
            assert_eq!(verdict(tagged(I1.instance), confirmed), Verdict::Ours);
            assert_eq!(verdict(tagged("i2"), confirmed), Verdict::Foreign);
            assert_eq!(
                verdict(tags(&[(INSTANCE, I1.instance)]), confirmed),
                Verdict::Foreign
            );
        }
        for bare in [tags(&[]), tags(&[("team", "audit")]), tags(&labelled)] {
            assert_eq!(verdict(bare.clone(), true), Verdict::Ours);
            assert_eq!(verdict(bare, false), Verdict::Foreign);
        }
    }

    #[test]
    fn a_group_whose_tags_were_removed_is_still_the_one_applied() {
        let verdict = |created, recorded: Option<i64>, confirmed| {
            let recorded = applied(recorded);
            let evidence = evidence(&tags(&[]), &found(created), Some(&recorded));
            judge(&evidence, I1, confirmed, None)
        };
        let judged = |verdict, replaced| Judged { verdict, replaced };
        assert_eq!(
            verdict(MADE, Some(MADE), true),
            judged(Verdict::Ours, false)
        );
        assert_eq!(
            verdict(MADE + 1, Some(MADE), true),
            judged(Verdict::Foreign, true)
        );
        assert_eq!(
            verdict(MADE, Some(MADE), false),
            judged(Verdict::Foreign, false)
        );
        assert_eq!(verdict(MADE, None, true), judged(Verdict::Foreign, false));
        let unrecorded = evidence(&tags(&[]), &found(MADE), None);
        assert_eq!(
            judge(&unrecorded, I1, true, None),
            judged(Verdict::Foreign, false)
        );
    }

    fn props(name: Option<&str>, retention: Option<u32>) -> GroupProps {
        GroupProps {
            name: name.map(Into::into),
            retention,
        }
    }

    #[test]
    fn a_group_takes_only_what_cloudwatch_logs_accepts() {
        let checked = |name: &str, retention| check(name, &props(Some(name), retention));
        assert!(checked("/aws/lambda/api", Some(30)).is_ok());
        assert!(checked("/audit", None).is_ok());
        for days in [0, 2, 31, 366, 3654] {
            let refused = checked("/audit", Some(days)).unwrap_err();
            assert!(refused.to_string().contains("3653"), "{refused}");
        }
        assert!(checked("", None).is_err());
        assert!(checked("has space", None).is_err());
        assert!(checked(&"a".repeat(513), None).is_err());
    }

    #[test]
    fn a_group_without_a_name_is_named_for_its_own_instance_where_lambda_keeps_its_groups() {
        let named = group_name(I1, &props(None, None));
        assert!(
            named.starts_with("/aws/lambda/notes-ApiLogs-test-"),
            "{named}"
        );
        assert!(check(&named, &props(None, None)).is_ok());
        let replaced = Identity {
            instance: "fedcba9876543210fedcba9876543210",
            ..I1
        };
        assert_ne!(group_name(replaced, &props(None, None)), named);
        let id = "Logs".repeat(200);
        let long = group_name(Identity { id: &id, ..I1 }, &props(None, None));
        assert!(long.len() <= 512 && check(&long, &props(None, None)).is_ok());
        assert_eq!(group_name(I1, &props(Some("/audit"), None)), "/audit");
    }
}
