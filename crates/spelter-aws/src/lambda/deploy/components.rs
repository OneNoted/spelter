//! A function owns four separately addressable resources. Check all four
//! before touching any of them, including when a partial deploy left no
//! function. In particular, never open a parameter by name to infer ownership.

use super::{
    Aws, Error, Identity, Result, code, describe, function_name, is_missing, secrets_parameter,
};
use crate::ownership::INSTANCE;
use aws_sdk_lambda::types::FunctionConfiguration;
use aws_sdk_ssm::types::ResourceTypeForTagging;

pub(super) struct Components {
    pub function: Option<FunctionConfiguration>,
    pub role: Option<String>,
    pub parameter: bool,
    pub log_group: LogGroup,
}

/// The function's log group, `/aws/lambda/NAME`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LogGroup {
    /// There is none yet. The provider creates it, so the function needs
    /// no right to create log groups.
    Missing,
    /// This instance created it: it goes when the function goes.
    Owned,
    /// It was there before, untagged, as Lambda made it for a function
    /// deployed before spelter created log groups. The function writes to
    /// it; spelter never changes or deletes it, since a name alone is no
    /// evidence of ownership.
    Found,
}

/// The name of a function's log group.
pub(super) fn log_group_name(function: &str) -> String {
    format!("/aws/lambda/{function}")
}

impl Components {
    pub async fn read(aws: &Aws, id: Identity<'_>) -> Result<Self> {
        let config = aws.config().await;
        let name = function_name(&id);
        let (function, role, parameter, log_group) = tokio::try_join!(
            function(config, &name, id.instance),
            role(config, &name, id.instance),
            parameter(config, &name, id.instance),
            log_group(config, &name, id.instance),
        )?;
        Ok(Self {
            function,
            role,
            parameter,
            log_group,
        })
    }
}

fn conflict(kind: &str, name: &str) -> Error {
    Error::conflict(format!(
        "cannot confirm ownership of {kind} {name}. Check the {INSTANCE} tag and permissions to read tags"
    ))
}

async fn function(
    config: &aws_config::SdkConfig,
    name: &str,
    instance: &str,
) -> Result<Option<FunctionConfiguration>> {
    let lambda = aws_sdk_lambda::Client::new(config);
    let response = match lambda.get_function().function_name(name).send().await {
        Ok(found) => found,
        Err(error) if is_missing(&error) => return Ok(None),
        Err(error) => return Err(describe(&error).context(format!("looking up function {name}"))),
    };
    if response.tags_error().is_some()
        || response
            .tags()
            .and_then(|t| t.get(INSTANCE))
            .map(String::as_str)
            != Some(instance)
    {
        return Err(conflict("function", name));
    }
    response
        .configuration
        .map(Some)
        .ok_or_else(|| Error::invalid("missing Lambda configuration"))
}

async fn role(
    config: &aws_config::SdkConfig,
    name: &str,
    instance: &str,
) -> Result<Option<String>> {
    let iam = aws_sdk_iam::Client::new(config);
    let response = match iam.get_role().role_name(name).send().await {
        Ok(found) => found,
        Err(error) if is_missing(&error) => return Ok(None),
        Err(error) => return Err(describe(&error).context(format!("looking up role {name}"))),
    };
    let role = response
        .role()
        .ok_or_else(|| Error::invalid("IAM omitted the role"))?;
    if !role
        .tags()
        .iter()
        .any(|t| t.key() == INSTANCE && t.value() == instance)
    {
        return Err(conflict("role", name));
    }
    Ok(Some(role.arn().into()))
}

async fn parameter(config: &aws_config::SdkConfig, name: &str, instance: &str) -> Result<bool> {
    let ssm = aws_sdk_ssm::Client::new(config);
    let parameter = secrets_parameter(name);
    let response = match ssm
        .list_tags_for_resource()
        .resource_type(ResourceTypeForTagging::Parameter)
        .resource_id(&parameter)
        .send()
        .await
    {
        Ok(found) => found,
        // A missing parameter permits only a conditional create. Never
        // overwrite or delete after a negative tag lookup.
        Err(error) if is_missing(&error) || code(&error) == Some("InvalidResourceId") => {
            return Ok(false);
        }
        Err(error) => {
            return Err(describe(&error).context(format!("checking ownership of {parameter}")));
        }
    };
    if !response
        .tag_list()
        .iter()
        .any(|t| t.key() == INSTANCE && t.value() == instance)
    {
        return Err(conflict("parameter", &parameter));
    }
    Ok(true)
}

async fn log_group(config: &aws_config::SdkConfig, name: &str, instance: &str) -> Result<LogGroup> {
    let logs = aws_sdk_cloudwatchlogs::Client::new(config);
    let group = log_group_name(name);
    let found = logs
        .describe_log_groups()
        .log_group_name_prefix(&group)
        .send()
        .await
        .map_err(|error| describe(&error).context(format!("looking up log group {group}")))?;
    let Some(arn) = found
        .log_groups()
        .iter()
        .find(|g| g.log_group_name() == Some(group.as_str()))
        .map(|g| {
            // Older answers give only the ARN with `:*`, which names the
            // group's streams.
            g.log_group_arn()
                .map(str::to_owned)
                .or_else(|| g.arn().map(|arn| arn.trim_end_matches(":*").to_owned()))
        })
    else {
        return Ok(LogGroup::Missing);
    };
    let arn = arn.ok_or_else(|| Error::invalid("CloudWatch Logs omitted a log group's ARN"))?;
    let tags = logs
        .list_tags_for_resource()
        .resource_arn(&arn)
        .send()
        .await
        .map_err(|error| describe(&error).context(format!("checking ownership of {group}")))?;
    match tags.tags().and_then(|tags| tags.get(INSTANCE)) {
        None => Ok(LogGroup::Found),
        Some(owner) if owner == instance => Ok(LogGroup::Owned),
        Some(_) => Err(conflict("log group", &group)),
    }
}
