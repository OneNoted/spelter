//! A function owns three separately addressable resources: itself, its
//! role and its secrets parameter. Check all three before touching any of
//! them, including when a partial deploy left no function. In particular,
//! never open a parameter by name to infer ownership. Its log group is a
//! resource of its own, `logs::Group`.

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
}

/// The name of a function's log group: Lambda's default, which the
/// function's role may write to.
pub(crate) fn log_group_name(function: &str) -> String {
    format!("/aws/lambda/{function}")
}

impl Components {
    pub async fn read(aws: &Aws, id: Identity<'_>) -> Result<Self> {
        let config = aws.config().await;
        let name = function_name(&id);
        let (function, role, parameter) = tokio::try_join!(
            function(config, &name, id.instance),
            role(config, &name, id.instance),
            parameter(config, &name, id.instance),
        )?;
        Ok(Self {
            function,
            role,
            parameter,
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
