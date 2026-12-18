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
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// This instance's: it made the group, or the group is named after a
    /// function whose name spelter generated, which ends in a suffix of
    /// that function's instance and so is no other's.
    This,
    /// Made by its function's deploy, which could not wait for this
    /// instance (see [`MADE_FOR`]), and not yet applied as this
    /// instance's. It becomes this instance's when it is.
    Made,
    /// Someone else's.
    Other,
}

async fn owner(
    logs: &aws_sdk_cloudwatchlogs::Client,
    identity: Identity<'_>,
    props: &GroupProps,
    recorded: bool,
    group: &LogGroup,
) -> Result<Owner> {
    let tags = tags(logs, &arn(group)?).await?;
    let tag = |key: &str| tags.get(key).map(String::as_str);
    if tag(ownership::INSTANCE) == Some(identity.instance) {
        return Ok(Owner::This);
    }
    if let Some(function) = &props.function {
        return Ok(if !recorded && tag(MADE_FOR) == Some(function) {
            Owner::Made
        } else {
            Owner::This
        });
    }
    Ok(if ownership::owns(identity, recorded, tag) {
        Owner::This
    } else {
        Owner::Other
    })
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
        let owner = owner(
            &logs,
            request.identity,
            request.props,
            request.attrs.is_some(),
            &group,
        )
        .await?;
        let attrs = attrs(&group)?;
        Ok(match owner {
            Owner::This => Some(Found::Owned(attrs)),
            // As the plan said, the deploy creates it: it did, a moment
            // early, so that the function never ran without it.
            Owner::Made => None,
            Owner::Other => Some(Found::Unowned(attrs)),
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
                let owner = owner(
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
                let arn = arn(&group)?;
                if self::tags(&logs, &arn).await? != tags {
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
            &logs,
            request.identity,
            request.props,
            request.attrs.is_some(),
            &group,
        )
        .await?
            == Owner::Other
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
    use super::{GroupProps, check};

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
