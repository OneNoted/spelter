//! Deploying a function: its role, its secrets, its code and its URL.
//!
//! A program built to run as a function is compiled without this file and
//! without the AWS control-plane clients it uses.

mod components;
mod logs;
mod release;

pub(crate) use components::log_group_name;
pub(crate) use release::ALIAS;

use crate::ownership::INSTANCE;
use components::Components;
use release::{Draining, LONGEST_TIMEOUT};
use std::collections::{BTreeMap, HashMap};

use aws_sdk_lambda::primitives::Blob;
use aws_sdk_lambda::types::{
    Architecture as SdkArchitecture, Environment, FunctionCode, FunctionConfiguration,
    FunctionUrlAuthType, LastUpdateStatus, Runtime, State,
};
use aws_sdk_ssm::types::ParameterType;
use spelter::prelude::*;
use spelter::{
    Apply, Delete, Error, FUNCTION_ENV, Forecast, Found, Identity, NameOptions, Observe, Planning,
    Provider, STAGE_ENV,
};

use super::function::{
    Allow, Architecture, Function, FunctionAttrs, FunctionProps, SECRETS_ENV, SECRETS_VERSION_ENV,
    WIRING_ENV,
};
use super::trigger::Trigger;
use crate::aws::{Aws, code, describe, is_missing};
use crate::iam::{Statement, policy_document};

/// Lambda's limits on a function's configuration, from
/// <https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html>.
fn validate(props: &FunctionProps) -> Result<()> {
    if let Some(timeout) = props.timeout
        && !(1..=LONGEST_TIMEOUT).contains(&u64::from(timeout))
    {
        return Err(Error::invalid(format!(
            "a Lambda function's timeout is from 1 through {LONGEST_TIMEOUT} seconds, not {timeout}"
        )));
    }
    if let Some(memory) = props.memory
        && !(128..=10_240).contains(&memory)
    {
        return Err(Error::invalid(format!(
            "a Lambda function's memory is from 128 through 10240 MB, not {memory}"
        )));
    }
    for name in [
        WIRING_ENV,
        SECRETS_ENV,
        SECRETS_VERSION_ENV,
        FUNCTION_ENV,
        STAGE_ENV,
    ] {
        if props.env.contains_key(name) {
            return Err(Error::invalid(format!(
                "{name} is reserved for Lambda bindings"
            )));
        }
    }
    Ok(())
}

const TRUST_POLICY: &str = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Service":"lambda.amazonaws.com"},"Action":"sts:AssumeRole"}]}"#;
const INLINE_POLICY: &str = "spelter-bindings";
const URL_ACTION: &str = "lambda:InvokeFunctionUrl";
const URL_INVOKE_ACTION: &str = "lambda:InvokeFunction";
const URL_STATEMENT: &str = "FunctionURLAllowPublicAccess";
const URL_INVOKE_STATEMENT: &str = "FunctionURLInvokeAllowPublicAccess";

/// What every role was given to log before this provider created log
/// groups: `logs:*` actions on every log group in the account. A role that
/// still has it loses it once its function's own statement is in place.
fn basic_execution_role(partition: &str) -> String {
    format!("arn:{partition}:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole")
}

/// The function may write to its own log group and no other. It cannot
/// create one: the group is a resource of its own, which a plan shows and
/// drift finds missing, not something Lambda makes again unseen. See
/// <https://docs.aws.amazon.com/lambda/latest/dg/monitoring-cloudwatchlogs.html>.
/// What a function's bindings ask for, split: the statements its role
/// needs, and the environment variables it starts with, by name. Two
/// fields may name one variable only with one value.
fn split_allowed(allowed: Vec<Allow>) -> Result<(Vec<Statement>, BTreeMap<String, String>)> {
    let mut statements = Vec::new();
    let mut variables = BTreeMap::new();
    for allow in allowed {
        match allow {
            Allow::Statement(statement) => statements.push(statement),
            Allow::Variable { variable, value } => {
                if variables
                    .get(&variable)
                    .is_some_and(|known: &String| *known != value)
                {
                    return Err(Error::invalid(format!(
                        "two fields set the environment variable {variable} to different values; rename one of the declarations"
                    )));
                }
                variables.insert(variable, value);
            }
        }
    }
    Ok((statements, variables))
}

/// The environment a function starts with: what `Function::env` sets and
/// its declared variables, which may not share a name. The program's run
/// refuses a clash it can see before anything is written; this refuses
/// one whose values only the deploy knows.
fn environment(
    set: &BTreeMap<String, String>,
    variables: BTreeMap<String, String>,
) -> Result<HashMap<String, String>> {
    let mut env: HashMap<String, String> = set.clone().into_iter().collect();
    for (variable, value) in variables {
        if env.contains_key(&variable) {
            return Err(Error::invalid(format!(
                "the environment variable {variable} is set by Function::env and is a declared variable; keep one"
            )));
        }
        env.insert(variable, value);
    }
    Ok(env)
}

fn function_environment(
    identity: Identity<'_>,
    set: &BTreeMap<String, String>,
    variables: BTreeMap<String, String>,
    plain: &BTreeMap<String, serde_json::Value>,
    has_secrets: bool,
) -> Result<HashMap<String, String>> {
    let mut env = environment(set, variables)?;
    env.insert(WIRING_ENV.into(), serde_json::to_string(plain)?);
    env.insert(FUNCTION_ENV.into(), identity.id.into());
    env.insert(STAGE_ENV.into(), identity.stage.into());
    if has_secrets {
        env.insert(
            SECRETS_ENV.into(),
            secrets_parameter(&function_name(&identity)),
        );
        env.insert(SECRETS_VERSION_ENV.into(), "1".into());
    }
    check_size(&env)?;
    Ok(env)
}

// https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html
fn check_size(env: &HashMap<String, String>) -> Result<()> {
    let size: usize = env.iter().map(|(key, value)| key.len() + value.len()).sum();
    if size > 4096 {
        return Err(Error::invalid(format!(
            "Lambda environment needs {size} bytes including binding wiring. Reduce it to 4096 bytes (4 KB) or less (https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html)"
        )));
    }
    Ok(())
}

fn logging_policy(partition: &str, region: &str, account: &str, function: &str) -> Statement {
    Statement {
        effect: crate::iam::Effect::Allow,
        actions: vec![
            "logs:CreateLogStream".to_owned(),
            "logs:PutLogEvents".to_owned(),
        ],
        resources: vec![format!(
            "arn:{partition}:logs:{region}:{account}:log-group:{}:*",
            components::log_group_name(function)
        )],
    }
}

/// Create the function's log group if it has none, before any version of
/// the function can be reached, so that none runs without a group to
/// write to.
///
/// The group is a resource of its own, [`logs::Group`](crate::logs::Group),
/// which the function declares as a companion. A companion is ordered
/// after the resource it goes with, and the group's name is made from the
/// function's, so on a first deploy, or on the first after upgrading, the
/// group would come only after callers could reach the function. This
/// makes it first, tagged with the function it is for, and the companion
/// then creates it as its plan said by taking it over (see
/// `logs::MADE_FOR`). Until it does, the function's delete deletes the
/// group. It goes once the SDK can order a companion before its parent.
async fn ensure_log_group(logs: &aws_sdk_cloudwatchlogs::Client, function: &str) -> Result<()> {
    let group = log_group_name(function);
    if crate::logs::find(logs, &group).await?.is_some() {
        return Ok(());
    }
    match logs
        .create_log_group()
        .log_group_name(&group)
        .tags(crate::logs::MADE_FOR, function)
        .send()
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if code(&error) == Some("ResourceAlreadyExistsException") => Ok(()),
        Err(error) => Err(describe(&error).context(format!("creating log group {group}"))),
    }
}

/// Whether a role has the managed logging policy an earlier version of
/// this provider gave it.
async fn has_basic_execution_role(
    iam: &aws_sdk_iam::Client,
    role: &str,
    partition: &str,
) -> Result<bool> {
    let policy = basic_execution_role(partition);
    let attached = iam
        .list_attached_role_policies()
        .role_name(role)
        .send()
        .await
        .map_err(|error| {
            describe(&error).context(format!("reading the policies of role {role}"))
        })?;
    Ok(attached
        .attached_policies()
        .iter()
        .any(|p| p.policy_arn() == Some(policy.as_str())))
}

/// Detach the managed logging policy from a role given it by an earlier
/// version of this provider, if it is attached.
async fn detach_basic_execution_role(
    iam: &aws_sdk_iam::Client,
    role: &str,
    partition: &str,
) -> Result<()> {
    if !has_basic_execution_role(iam, role, partition).await? {
        return Ok(());
    }
    let policy = basic_execution_role(partition);
    match iam
        .detach_role_policy()
        .role_name(role)
        .policy_arn(policy)
        .send()
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if is_missing(&error) => Ok(()),
        Err(error) => Err(describe(&error).context(format!(
            "detaching the managed logging policy from role {role}"
        ))),
    }
}

fn secrets_parameter(function: &str) -> String {
    format!("/spelter/{function}/secrets")
}

fn parameter_policy(partition: &str, region: &str, account: &str, parameter: &str) -> Statement {
    Statement {
        effect: crate::iam::Effect::Allow,
        actions: vec!["ssm:GetParameter".to_owned()],
        resources: vec![format!(
            "arn:{partition}:ssm:{region}:{account}:parameter{parameter}"
        )],
    }
}

async fn ensure_role(
    iam: &aws_sdk_iam::Client,
    name: &str,
    instance: &str,
    arn: Option<String>,
) -> Result<String> {
    let arn = match arn {
        Some(arn) => arn,
        None => {
            let created = iam
                .create_role()
                .role_name(name)
                .tags(
                    aws_sdk_iam::types::Tag::builder()
                        .key(INSTANCE)
                        .value(instance)
                        .build()?,
                )
                .assume_role_policy_document(TRUST_POLICY)
                .description("Execution role of a Lambda function deployed with spelter")
                .send()
                .await
                .map_err(|error| describe(&error).context(format!("creating role {name}")))?;
            created
                .role()
                .map(|role| role.arn().to_string())
                .ok_or_else(|| {
                    Error::msg(format!("IAM created role {name} but did not return it"))
                })?
        }
    };
    Ok(arn)
}

/// What a role's inline policy allows now.
#[derive(Clone, Default)]
struct Granted {
    /// The statements in the shape this provider writes.
    statements: Vec<Statement>,
    /// The policy also holds something else. No deploy wrote it, so no
    /// version of the function relies on it, and the next write drops it.
    foreign: bool,
}

/// What the role's inline policy allows now.
async fn granted(iam: &aws_sdk_iam::Client, role: &str) -> Result<Granted> {
    let document = match iam
        .get_role_policy()
        .role_name(role)
        .policy_name(INLINE_POLICY)
        .send()
        .await
    {
        Ok(policy) => policy.policy_document().to_owned(),
        Err(error) if is_missing(&error) => return Ok(Granted::default()),
        Err(error) => {
            return Err(describe(&error).context(format!("reading the policy of role {role}")));
        }
    };
    // IAM returns the document percent-encoded.
    let document = percent_encoding::percent_decode_str(&document).decode_utf8_lossy();
    let document: serde_json::Value = serde_json::from_str(&document)
        .map_err(|_| Error::invalid(format!("the policy of role {role} is not JSON")))?;
    let list = |value: &serde_json::Value| -> Option<Vec<String>> {
        match value {
            serde_json::Value::String(one) => Some(vec![one.clone()]),
            serde_json::Value::Array(many) => {
                many.iter().map(|v| v.as_str().map(str::to_owned)).collect()
            }
            _ => None,
        }
    };
    let statements = match &document["Statement"] {
        serde_json::Value::Array(statements) => statements.clone(),
        one @ serde_json::Value::Object(_) => vec![one.clone()],
        _ => Vec::new(),
    };
    let read: Vec<Statement> = statements
        .iter()
        .filter_map(|statement| {
            let object = statement.as_object()?;
            if object
                .keys()
                .any(|k| !matches!(k.as_str(), "Effect" | "Action" | "Resource"))
            {
                return None;
            }
            Some(Statement {
                effect: match object.get("Effect")?.as_str()? {
                    "Allow" => crate::iam::Effect::Allow,
                    "Deny" => crate::iam::Effect::Deny,
                    _ => return None,
                },
                actions: list(object.get("Action")?)?,
                resources: list(object.get("Resource")?)?,
            })
        })
        .collect();
    Ok(Granted {
        foreign: read.len() != statements.len(),
        statements: read,
    })
}

/// IAM's limit on all of a role's inline policies together, white space
/// not counted, from
/// <https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_iam-quotas.html>.
const ROLE_POLICY_LIMIT: usize = 10_240;
const IAM_QUOTAS: &str =
    "https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_iam-quotas.html";

/// The size of the policy allowing `statements`, as IAM counts it.
fn policy_size(statements: &[Statement]) -> usize {
    policy_document(statements).map_or(0, |document| {
        document.chars().filter(|c| !c.is_whitespace()).count()
    })
}

/// Refuse, before anything changes, a deploy whose role would at some
/// moment need a larger policy than IAM allows: while the alias moves, the
/// role allows what the version callers reach now needs and what the new
/// one needs, which can be over the limit when each alone is not.
fn fits(function: &str, needed: &[Statement], widened: &[Statement]) -> Result<()> {
    let alone = policy_size(needed);
    if alone > ROLE_POLICY_LIMIT {
        return Err(Error::invalid(format!(
            "function {function} needs a policy of {alone} characters, and IAM allows a role {ROLE_POLICY_LIMIT}. Give it fewer bindings, or split it into functions that each need less (see {IAM_QUOTAS})"
        )));
    }
    let both = policy_size(widened);
    if both > ROLE_POLICY_LIMIT {
        return Err(Error::invalid(format!(
            "while function {function} moves to its new version, its role must allow what the version callers reach now needs and what the new one needs: a policy of {both} characters, and IAM allows a role {ROLE_POLICY_LIMIT}. Nothing was changed. Deploy in two steps: first the program without the bindings it no longer needs, then with the new ones (see {IAM_QUOTAS})"
        )));
    }
    Ok(())
}

/// Make the role's inline policy allow `statements`, writing only if it
/// does not already.
async fn sync_policy(
    iam: &aws_sdk_iam::Client,
    role: &str,
    statements: &[Statement],
    live: &Granted,
) -> Result<()> {
    let wanted = policy_document(statements);
    if !live.foreign && wanted == policy_document(&live.statements) {
        return Ok(());
    }
    match wanted {
        Some(document) => {
            iam.put_role_policy()
                .role_name(role)
                .policy_name(INLINE_POLICY)
                .policy_document(document)
                .send()
                .await
                .map_err(|error| {
                    describe(&error).context(format!("writing the policy of role {role}"))
                })?;
        }
        None => match iam
            .delete_role_policy()
            .role_name(role)
            .policy_name(INLINE_POLICY)
            .send()
            .await
        {
            Ok(_) => {}
            Err(error) if is_missing(&error) => {}
            Err(error) => {
                return Err(describe(&error).context(format!("removing the policy of role {role}")));
            }
        },
    }
    Ok(())
}

/// Store the function's secret wiring, by field, in its parameter, and
/// return the parameter's version, which changes only when a secret does.
/// A function without secrets gets `None`, and a parameter it no longer
/// needs stays: the version callers reach may read it at a cold start.
/// It goes with the last step of the deploy; see `release`.
async fn sync_secrets(
    ssm: &aws_sdk_ssm::Client,
    function: &str,
    secrets: &BTreeMap<String, serde_json::Value>,
    instance: &str,
    owned: bool,
) -> Result<Option<i64>> {
    let parameter = secrets_parameter(function);
    if secrets.is_empty() {
        return Ok(None);
    }
    let desired = serde_json::to_string(secrets)?;
    let live = if owned {
        let response = ssm
            .get_parameter()
            .name(&parameter)
            .with_decryption(true)
            .send()
            .await
            .map_err(|error| {
                describe(&error).context(format!("reading the secrets of {function}"))
            })?;
        Some(
            response
                .parameter
                .ok_or_else(|| Error::invalid("SSM omitted the parameter"))?,
        )
    } else {
        None
    };
    if let Some(live) = &live
        && live.value() == Some(desired.as_str())
    {
        return Ok(Some(live.version()));
    }
    let mut store = ssm
        .put_parameter()
        .name(&parameter)
        .description("Secrets of a Lambda function deployed with spelter")
        .value(desired)
        .r#type(ParameterType::SecureString)
        .overwrite(owned);
    if !owned {
        store = store.tags(
            aws_sdk_ssm::types::Tag::builder()
                .key(INSTANCE)
                .value(instance)
                .build()?,
        );
    }
    let stored = store
        .send()
        .await
        .map_err(|error| describe(&error).context(format!("storing the secrets of {function}")))?;
    Ok(Some(stored.version()))
}

async fn delete_secrets(ssm: &aws_sdk_ssm::Client, function: &str) -> Result<()> {
    match ssm
        .delete_parameter()
        .name(secrets_parameter(function))
        .send()
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if is_missing(&error) => Ok(()),
        Err(error) => Err(describe(&error).context(format!("removing the secrets of {function}"))),
    }
}

/// Whether Lambda has finished creating or updating the function. One
/// still busy is not ready: the engine calls `apply` again, with backoff
/// and for a bounded time, and the next call starts from what is live.
fn ready(configuration: &FunctionConfiguration) -> Result<()> {
    let name = configuration.function_name().unwrap_or("the function");
    if configuration.state() == Some(&State::Failed) {
        return Err(Error::msg(format!(
            "Lambda could not start function {name}: {}",
            configuration.state_reason().unwrap_or("no reason given")
        )));
    }
    if configuration.last_update_status() == Some(&LastUpdateStatus::Failed) {
        return Err(Error::msg(format!(
            "Lambda could not update function {name}: {}",
            configuration
                .last_update_status_reason()
                .unwrap_or("no reason given")
        )));
    }
    if configuration.state() == Some(&State::Pending)
        || configuration.last_update_status() == Some(&LastUpdateStatus::InProgress)
    {
        return Err(Error::not_ready(format!(
            "Lambda is still creating or updating function {name}"
        )));
    }
    Ok(())
}

/// A change Lambda refused because another is still in progress is not
/// ready; anything else is as `describe` says.
fn busy<E>(
    error: &aws_sdk_lambda::error::SdkError<E, aws_sdk_lambda::config::http::HttpResponse>,
    doing: String,
) -> Error
where
    E: aws_sdk_lambda::error::ProvideErrorMetadata + std::error::Error + 'static,
{
    if code(error) == Some("ResourceConflictException") {
        Error::not_ready(format!("{doing}: another change is still in progress"))
    } else {
        describe(error).context(doing)
    }
}

/// The statements of a function's resource policy, by ID, for one
/// qualifier: the alias, or `None` for `$LATEST`.
async fn statements(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    qualifier: Option<&str>,
) -> Result<Vec<String>> {
    let policy = match lambda
        .get_policy()
        .function_name(name)
        .set_qualifier(qualifier.map(str::to_owned))
        .send()
        .await
    {
        Ok(policy) => policy.policy().unwrap_or_default().to_owned(),
        Err(error) if is_missing(&error) => return Ok(Vec::new()),
        Err(error) => {
            return Err(describe(&error).context(format!("reading the policy of function {name}")));
        }
    };
    let policy: serde_json::Value = serde_json::from_str(&policy)
        .map_err(|_| Error::invalid(format!("the policy of function {name} is not JSON")))?;
    Ok(policy["Statement"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|statement| statement["Sid"].as_str().map(str::to_owned))
        .collect())
}

async fn url_of(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    qualifier: Option<&str>,
) -> Result<Option<String>> {
    match lambda
        .get_function_url_config()
        .function_name(name)
        .set_qualifier(qualifier.map(str::to_owned))
        .send()
        .await
    {
        Ok(config) => Ok(Some(config.function_url().to_string())),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => {
            Err(describe(&error).context(format!("looking up the URL of function {name}")))
        }
    }
}

/// Remove the public URL of one qualifier and the two statements that
/// open it, reading first so that nothing is written when there is none.
async fn remove_url(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    qualifier: Option<&str>,
) -> Result<()> {
    if url_of(lambda, name, qualifier).await?.is_some() {
        match lambda
            .delete_function_url_config()
            .function_name(name)
            .set_qualifier(qualifier.map(str::to_owned))
            .send()
            .await
        {
            Ok(_) => {}
            Err(error) if is_missing(&error) => {}
            Err(error) => {
                return Err(
                    describe(&error).context(format!("removing the URL of function {name}"))
                );
            }
        }
    }
    let present = statements(lambda, name, qualifier).await?;
    for statement in [URL_STATEMENT, URL_INVOKE_STATEMENT] {
        if !present.iter().any(|id| id == statement) {
            continue;
        }
        match lambda
            .remove_permission()
            .function_name(name)
            .set_qualifier(qualifier.map(str::to_owned))
            .statement_id(statement)
            .send()
            .await
        {
            Ok(_) => {}
            Err(error) if is_missing(&error) => {}
            Err(error) => {
                return Err(describe(&error)
                    .context(format!("removing public access from function {name}")));
            }
        }
    }
    Ok(())
}

/// Give the alias a public URL, or take it away. A URL from before
/// aliases, which reached `$LATEST`, goes either way.
async fn sync_url(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    wanted: bool,
) -> Result<Option<String>> {
    if !wanted {
        remove_url(lambda, name, Some(ALIAS)).await?;
        remove_url(lambda, name, None).await?;
        return Ok(None);
    }
    let url = match url_of(lambda, name, Some(ALIAS)).await? {
        Some(url) => url,
        None => lambda
            .create_function_url_config()
            .function_name(name)
            .qualifier(ALIAS)
            .auth_type(FunctionUrlAuthType::None)
            .send()
            .await
            .map_err(|error| {
                describe(&error).context(format!("creating the URL of function {name}"))
            })?
            .function_url()
            .to_string(),
    };
    // A public URL needs both statements on the alias's policy.
    let present = statements(lambda, name, Some(ALIAS)).await?;
    let invoke_url = lambda
        .add_permission()
        .function_name(name)
        .qualifier(ALIAS)
        .statement_id(URL_STATEMENT)
        .action(URL_ACTION)
        .principal("*")
        .function_url_auth_type(FunctionUrlAuthType::None);
    let invoke_function = lambda
        .add_permission()
        .function_name(name)
        .qualifier(ALIAS)
        .statement_id(URL_INVOKE_STATEMENT)
        .action(URL_INVOKE_ACTION)
        .principal("*")
        .invoked_via_function_url(true);
    for (id, permission) in [
        (URL_STATEMENT, invoke_url),
        (URL_INVOKE_STATEMENT, invoke_function),
    ] {
        if present.iter().any(|present| present == id) {
            continue;
        }
        match permission.send().await {
            Ok(_) => {}
            // Added since it was read.
            Err(error) if code(&error) == Some("ResourceConflictException") => {}
            Err(error) => {
                return Err(
                    describe(&error).context(format!("making the URL of function {name} public"))
                );
            }
        }
    }
    remove_url(lambda, name, None).await?;
    Ok(Some(url))
}

/// The name a function, its role and its secrets parameter go by. It
/// follows from the function's identity alone, so the function can be
/// found and deleted without anything an earlier deploy reported.
fn function_name(identity: &Identity<'_>) -> String {
    identity.physical_name_with(&NameOptions::default().max_length(64))
}

impl Aws {
    /// Everything about a function that follows from its name: the ARN
    /// callers use, its alias's, and its role's.
    async fn function_arns(&self, name: &str) -> Result<(String, String)> {
        let identity = self.identity().await?;
        Ok((
            format!(
                "arn:{}:lambda:{}:{}:function:{name}:{ALIAS}",
                identity.partition, identity.region, identity.account_id
            ),
            format!(
                "arn:{}:iam::{}:role/{name}",
                identity.partition, identity.account_id
            ),
        ))
    }

    /// What drains once callers have left `version`, whose timeout is
    /// `timeout` seconds. Handlers that run on this machine leave nothing
    /// running in Lambda.
    fn draining(&self, version: &str, timeout: u64, full: bool) -> Option<Draining> {
        (!self.local).then(|| Draining {
            version: version.to_owned(),
            until: release::now() + release::drain(timeout, full),
        })
    }
}

/// The props that, when they change, publish a new version and move
/// callers to it. Memory and timeout do too, when the value Lambda is
/// given changes: see [`resized`].
const VERSIONED: [&str; 3] = ["code", "architecture", "env"];

/// What a function has when its program does not say.
const DEFAULT_MEMORY: u32 = 256;
const DEFAULT_TIMEOUT: u32 = 10;

/// Whether a memory or timeout prop that differs changes what Lambda is
/// given. Writing the default out changes the prop and nothing else. A
/// record from before the value was kept says 0, and then the prop
/// decides.
fn resized(differs: bool, new: u32, recorded: u32) -> bool {
    differs && (recorded == 0 || new != recorded)
}

/// What a plan says when callers move off a version whose timeout is
/// `timeout` seconds and the deploy waits less than that before it
/// removes the version and what it needs. AWS does not document what
/// deleting a version does to an invocation still running on it.
///
/// A record from before the timeout was kept says 0. The deploy reads the
/// version's own timeout then, which a plan does not have, so the plan
/// says what happens if it is longer than the wait.
fn cut_short(moves: bool, timeout: u32, full: bool) -> Option<String> {
    if !moves {
        return None;
    }
    let method = ".let_old_invocations_finish() waits the whole timeout";
    let losing = "an invocation still running on the version callers leave may lose that version and what it needs";
    if timeout == 0 {
        let wait = release::drain(LONGEST_TIMEOUT, full);
        return (!full)
            .then(|| format!("{losing} after {wait} seconds, if its timeout is longer; {method}"));
    }
    let timeout = u64::from(timeout);
    let wait = release::drain(timeout, full);
    (wait < timeout).then(|| format!("{losing} after {wait} of its {timeout} seconds; {method}"))
}

fn environment_hash(vars: &HashMap<String, String>) -> Result<String> {
    use sha2::{Digest, Sha256};
    let sorted: BTreeMap<_, _> = vars.iter().collect();
    Ok(Sha256::digest(serde_json::to_vec(&sorted)?)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// The configuration of one version of a function, as far as its
/// attributes go. Two versions alike in it run the same code the same way.
#[derive(PartialEq)]
struct Serving {
    code_sha256: Option<String>,
    role: Option<String>,
    architecture: Option<SdkArchitecture>,
    memory: Option<i32>,
    timeout: Option<i32>,
    env: HashMap<String, String>,
}

macro_rules! serving {
    ($configuration:expr) => {{
        let c = $configuration;
        Serving {
            code_sha256: c.code_sha256().map(str::to_owned),
            role: c.role().map(str::to_owned),
            architecture: c.architectures().first().cloned(),
            memory: c.memory_size(),
            timeout: c.timeout(),
            env: c
                .environment()
                .and_then(|e| e.variables())
                .cloned()
                .unwrap_or_default(),
        }
    }};
}

/// What callers of a function reach: the version its alias points at, or
/// `$LATEST` for one deployed before aliases.
async fn live_attrs(
    lambda: &aws_sdk_lambda::Client,
    latest: &aws_sdk_lambda::types::FunctionConfiguration,
) -> Result<FunctionAttrs> {
    use base64::Engine;
    let name = latest
        .function_name()
        .ok_or_else(|| Error::invalid("Lambda omitted the function name"))?;
    let unqualified = latest.function_arn().unwrap_or_default();
    let (live, arn, qualifier) = match release::alias(lambda, name).await? {
        Some(release::Alias { version, .. }) => {
            let live = lambda
                .get_function_configuration()
                .function_name(name)
                .qualifier(&version)
                .send()
                .await
                .map_err(|error| {
                    describe(&error).context(format!("reading version {version} of {name}"))
                })?;
            (
                serving!(&live),
                format!("{unqualified}:{ALIAS}"),
                Some(ALIAS),
            )
        }
        None => (serving!(latest), unqualified.to_owned(), None),
    };
    let url = url_of(lambda, name, qualifier).await?;
    let code = base64::engine::general_purpose::STANDARD
        .decode(live.code_sha256.unwrap_or_default())
        .map_err(|_| Error::invalid("invalid Lambda code hash"))?;
    let role = live.role.unwrap_or_default();
    let architecture = match live.architecture {
        Some(SdkArchitecture::Arm64) => Architecture::Arm64,
        Some(SdkArchitecture::X8664) | None => Architecture::X86_64,
        Some(_) => return Err(Error::invalid("unsupported Lambda architecture")),
    };
    Ok(FunctionAttrs {
        arn,
        role_name: role.rsplit('/').next().unwrap_or_default().into(),
        url,
        code_sha256: code.iter().map(|b| format!("{b:02x}")).collect(),
        memory: live.memory.unwrap_or_default() as u32,
        timeout: live.timeout.unwrap_or_default() as u32,
        architecture,
        environment_sha256: environment_hash(&live.env)?,
        secrets_parameter: live.env.get(SECRETS_ENV).cloned(),
        role_arn: role,
        name: name.into(),
    })
}

impl<B, E, R> Provider<Function<B, E, R>> for Aws
where
    B: Bindings<Function> + Send + Sync,
    E: Trigger<R>,
    R: 'static,
{
    fn logs(
        &self,
        target: Observe<'_, Function<B, E, R>>,
        query: spelter::LogQuery,
    ) -> Result<Option<spelter::LogStream>> {
        Ok(Some(logs::source(
            self.clone(),
            function_name(&target.identity),
            query,
        )))
    }

    fn physical_key(
        &self,
        identity: Identity<'_>,
        _: &super::function::FunctionProps,
    ) -> Result<String> {
        Ok(function_name(&identity))
    }

    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        use serde_json::json;
        let mut destination = r
            .destination
            .unwrap_or_default()
            .split(':')
            .filter(|s| !s.is_empty());
        let partition = destination.next().unwrap_or("{partition}");
        let account = destination.next().unwrap_or("{account}");
        let region = destination.next().unwrap_or("{region}");
        let function = r.target.unwrap_or("{function}");
        let mut access = json!({"logs":logging_policy(partition, region, account, function)});
        if r.private_wiring {
            let parameter = secrets_parameter(r.target.unwrap_or("{function}"));
            access["parameter"] = json!(parameter_policy(partition, region, account, &parameter));
        }
        if r.props.get("url").is_some_and(|url| url != false) {
            access["publicUrl"] = json!({"principal":"*","actions":[URL_ACTION,URL_INVOKE_ACTION],"viaFunctionUrl":true});
        }
        let mut d = spelter::Description {
            access: Some(access),
            ..Default::default()
        };
        if let Some(sha) = r.props["code"]["sha256"].as_str() {
            d.artifacts.insert("zip".into(), sha.into());
        } else {
            d.unpinned.push("zip".into());
        }
        d
    }

    async fn destination(&self) -> spelter::Result<Option<String>> {
        self.destination_id().await
    }

    /// 2: callers reach the function through its alias. 3: it logs to
    /// its own log group only.
    fn version(&self) -> u32 {
        3
    }

    async fn list(&self) -> Result<Vec<FunctionAttrs>> {
        let lambda = aws_sdk_lambda::Client::new(self.config().await);
        let mut pages = lambda.list_functions().into_paginator().send();
        let mut functions = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|e| describe(&e))?;
            for function in page.functions() {
                functions.push(live_attrs(&lambda, function).await?);
            }
        }
        Ok(functions)
    }

    fn stable_identity(&self, identity: Identity<'_>) -> Option<Forecast<Function<B, E, R>>> {
        let name = function_name(&identity);
        Some(
            Forecast::<Function<B, E, R>>::update()
                .know(|f| &f.name, &name)
                .know(|f| &f.role_name, &name),
        )
    }

    async fn observe(
        &self,
        request: Observe<'_, Function<B, E, R>>,
    ) -> Result<Option<Found<FunctionAttrs>>> {
        let parts = Components::read(self, request.identity).await?;
        let Some(live) = parts.function else {
            return Ok(None);
        };
        let lambda = aws_sdk_lambda::Client::new(self.config().await);
        let attrs = live_attrs(&lambda, &live).await?;
        if parts.role.as_deref() != Some(&attrs.role_arn) {
            return Err(Error::conflict(
                "the function no longer uses its managed execution role",
            ));
        }
        Ok(Some(Found::ours(attrs)))
    }

    /// A function's name and ARNs follow from its identity, and its code
    /// hash from its props. Its URL exists only once Lambda has made it.
    async fn plan(
        &self,
        request: Planning<'_, Function<B, E, R>>,
    ) -> Result<Forecast<Function<B, E, R>>> {
        let name = function_name(&request.identity);
        if let Some(props) = request.props {
            validate(props)?;
            let mut plain = BTreeMap::new();
            let mut allowed = Vec::new();
            let mut has_secrets = false;
            for (field, grant) in request.given().0 {
                if let Some(value) = grant.wiring.as_plain() {
                    plain.insert(field.clone(), value);
                } else if grant.capability == "AWS.Lambda.Secret" {
                    has_secrets = true;
                }
                if let Some(serde_json::Value::Array(items)) = grant.allow.as_plain() {
                    for item in items {
                        if item.get("variable").is_some() {
                            allowed.push(serde_json::from_value(item)?);
                        }
                    }
                }
            }
            let (_, variables) = split_allowed(allowed)?;
            function_environment(request.identity, &props.env, variables, &plain, has_secrets)?;
            props.code.read().await?;
        }
        let (arn, role_arn) = self.function_arns(&name).await?;
        let mut forecast = request.forecast();
        if let Some(prior) = request.prior {
            forecast = forecast.attrs(prior.attrs);
            // A function deployed before aliases gets its URL on the
            // alias, which is a new one.
            if request.changes.prop("url")
                || request.changes.unknown("url")
                || prior.attrs.arn != arn
            {
                forecast = forecast.unknown(|function| &function.url);
                // The props show nothing of this, and callers hold the URL.
                if prior.attrs.url.is_some() {
                    forecast = forecast.note(match request.props.map(|props| props.url) {
                        Some(true) => {
                            "its public URL changes, and the one it has now stops working"
                        }
                        Some(false) => {
                            "its public URL is removed, and the one it has now stops working"
                        }
                        None => "its public URL may change or be removed",
                    });
                }
            }
            if request.changes.given() {
                forecast = forecast.unknown(|function| &function.secrets_parameter);
            }
            if let Some(props) = request.props {
                let differs =
                    |prop: &str| request.changes.prop(prop) || request.changes.unknown(prop);
                let memory = props.memory.unwrap_or(DEFAULT_MEMORY);
                let timeout = props.timeout.unwrap_or(DEFAULT_TIMEOUT);
                let moves = prior.attrs.arn != arn
                    || request.changes.given()
                    || VERSIONED.iter().any(|prop| differs(prop))
                    || resized(differs("memory"), memory, prior.attrs.memory)
                    || resized(differs("timeout"), timeout, prior.attrs.timeout);
                if let Some(note) =
                    cut_short(moves, prior.attrs.timeout, props.finish_old_invocations)
                {
                    forecast = forecast.note(note);
                }
            }
            let mut subscriptions = release::Subscriptions::new(
                request.identity,
                request.props.into_iter().chain([prior.props]),
            );
            let (given, previous) = request.given();
            for grant in given.values() {
                subscriptions.add(grant.may.as_deref(), grant.wiring.as_str());
            }
            for grant in previous.into_iter().flat_map(|grants| grants.values()) {
                subscriptions.add(grant.may.as_deref(), grant.wiring.as_str());
            }
            let lambda = aws_sdk_lambda::Client::new(self.config().await);
            for mapping in
                release::on_latest(&lambda, request.identity, &name, &subscriptions).await?
            {
                forecast = forecast.note(if mapping.ours {
                    release::moved_to_alias(&mapping, &arn)
                } else {
                    release::left_on_latest(&mapping, &arn)
                });
            }
        }
        forecast = forecast
            .know(|function| &function.name, &name)
            .know(|function| &function.arn, &arn)
            .know(|function| &function.role_name, &name)
            .know(|function| &function.role_arn, &role_arn);
        Ok(match request.props {
            Some(props) => forecast
                .know(|f| &f.code_sha256, &props.code.sha256)
                .know(|f| &f.memory, &props.memory.unwrap_or(DEFAULT_MEMORY))
                .know(|f| &f.timeout, &props.timeout.unwrap_or(DEFAULT_TIMEOUT))
                .know(|f| &f.architecture, &props.architecture)
                .unknown(|f| &f.environment_sha256),
            None => forecast
                .unknown(|f| &f.code_sha256)
                .unknown(|f| &f.memory)
                .unknown(|f| &f.timeout)
                .unknown(|f| &f.architecture)
                .unknown(|f| &f.environment_sha256),
        })
    }

    async fn apply(&self, request: Apply<'_, Function<B, E, R>>) -> Result<FunctionAttrs> {
        let identity = self.identity().await?;
        let config = self.config().await;
        let iam = aws_sdk_iam::Client::new(config);
        let lambda = aws_sdk_lambda::Client::new(config);
        let ssm = aws_sdk_ssm::Client::new(config);
        let logs = aws_sdk_cloudwatchlogs::Client::new(config);
        let name = function_name(&request.identity);
        let props = request.props;
        validate(props)?;
        let full = props.finish_old_invocations;

        // The whole of bindings, for this provider: allow what was asked,
        // and hand the code what was wired. Wiring that is secret goes
        // into one encrypted parameter; the rest into the environment.
        let (allowed, wired) = spelter::allowed::<Function>(request.given)?;
        let (mut statements, variables) = split_allowed(allowed)?;
        let mut plain = BTreeMap::new();
        let mut secrets = BTreeMap::new();
        for (field, data) in wired {
            match data.as_plain() {
                Some(value) => {
                    plain.insert(field, value);
                }
                None => {
                    secrets.insert(field, data.expose());
                }
            }
        }
        let mut env = function_environment(
            request.identity,
            &props.env,
            variables,
            &plain,
            !secrets.is_empty(),
        )?;

        let artifact = &props.code;
        let zip = artifact.read().await?;

        // Every step is in `release`, with what a caller sees after it.
        let parts = Components::read(self, request.identity).await?;
        if request.prior.is_some() && parts.function.is_none() {
            return Err(Error::conflict("the function disappeared during update"));
        }
        // What the new version needs: its bindings, its own log group, and
        // the parameter that holds its secrets, if it has any, and no other.
        let parameter = secrets_parameter(&name);
        statements.push(logging_policy(
            &identity.partition,
            &identity.region,
            &identity.account_id,
            &name,
        ));
        if !secrets.is_empty() {
            statements.push(parameter_policy(
                &identity.partition,
                &identity.region,
                &identity.account_id,
                &parameter,
            ));
        }

        // 0. What the role allows now, which the version callers reach
        // needs, and the new needs beside it, must fit.
        let granted = match parts.role {
            Some(_) => granted(&iam, &name).await?,
            None => Granted::default(),
        };
        let widened = Granted {
            statements: [granted.statements.as_slice(), &statements].concat(),
            foreign: false,
        };
        fits(&name, &statements, &widened.statements)?;

        // 1. The version is in the environment so that a changed secret
        // starts fresh instances, which read it again.
        if let Some(version) = sync_secrets(
            &ssm,
            &name,
            &secrets,
            request.identity.instance,
            parts.parameter,
        )
        .await?
        {
            env.insert(SECRETS_VERSION_ENV.to_string(), version.to_string());
            check_size(&env)?;
        }

        // 2. The role comes first: the function cannot be created without
        // one.
        let role_arn = ensure_role(&iam, &name, request.identity.instance, parts.role).await?;
        sync_policy(&iam, &name, &widened.statements, &granted).await?;

        let memory = props.memory.unwrap_or(DEFAULT_MEMORY) as i32;
        let timeout = props.timeout.unwrap_or(DEFAULT_TIMEOUT) as i32;
        let architecture = match props.architecture {
            Architecture::X86_64 => SdkArchitecture::X8664,
            Architecture::Arm64 => SdkArchitecture::Arm64,
        };
        let environment = Environment::builder()
            .set_variables(Some(env.clone()))
            .build();

        // Make `$LATEST` what this deploy wants. Each change is one pass:
        // the next one starts once Lambda has taken it.
        let Some(latest) = parts.function else {
            lambda
                .create_function()
                .function_name(&name)
                .tags(INSTANCE, request.identity.instance)
                .runtime(Runtime::Providedal2023)
                .handler("bootstrap")
                .role(&role_arn)
                .architectures(architecture.clone())
                .memory_size(memory)
                .timeout(timeout)
                .environment(environment)
                .code(FunctionCode::builder().zip_file(Blob::new(zip)).build())
                .send()
                .await
                // A role created moments ago is not usable yet; see
                // `waits_for_iam`.
                .map_err(|error| describe(&error).context(format!("creating function {name}")))?;
            return Err(Error::not_ready(format!(
                "Lambda is creating function {name}"
            )));
        };
        ready(&latest)?;
        let code_sha256 = artifact.sha256_base64();
        let same_code = latest.code_sha256() == Some(code_sha256.as_str())
            && latest.architectures() == [architecture.clone()];
        let same_configuration = latest.memory_size() == Some(memory)
            && latest.timeout() == Some(timeout)
            && latest.role() == Some(role_arn.as_str())
            && latest.environment().and_then(|e| e.variables()) == Some(&env);

        // 3a. Before aliases, callers reached `$LATEST`, which the two calls
        // below change one after the other. Pin what they reach first:
        // publish `$LATEST` as it is and point the new alias at it. Then,
        // on every deploy, point at the alias each mapping of this stage
        // that starts the function unqualified, as the plan said.
        let before_aliases = request
            .prior
            .is_some_and(|prior| !prior.attrs.arn.ends_with(&format!(":{}", release::ALIAS)));
        let changes_latest = !(same_code && same_configuration);
        if before_aliases && changes_latest && release::alias(&lambda, &name).await?.is_none() {
            let pinned = release::publish(
                &lambda,
                &name,
                &latest,
                latest.code_sha256().unwrap_or_default(),
            )
            .await?;
            let version = pinned.version().unwrap_or_default();
            release::point(&lambda, &name, None, version, None).await?;
        }
        let alias_arn = format!(
            "{}:{}",
            latest.function_arn().unwrap_or_default(),
            release::ALIAS
        );
        let mut subscriptions = release::Subscriptions::new(
            request.identity,
            std::iter::once(props).chain(request.prior.map(|prior| prior.props)),
        );
        for grant in request.given.values() {
            subscriptions.add(grant.may.as_deref(), grant.wiring.as_str());
        }
        if let Some(prior) = request.prior
            && let Some(previous) = latest.environment().and_then(|env| env.variables())
            && environment_hash(previous)? == prior.attrs.environment_sha256
            && let Some(text) = previous.get(WIRING_ENV)
            && let Ok(wiring) = serde_json::from_str::<serde_json::Value>(text)
        {
            subscriptions.add(Some("consume"), wiring["@event"].as_str());
        }
        let moved = release::alias(&lambda, &name).await?.is_some();
        if moved {
            release::mappings_to_alias(
                &lambda,
                request.identity,
                &name,
                &alias_arn,
                &subscriptions,
            )
            .await?;
        }

        if !same_code {
            lambda
                .update_function_code()
                .function_name(&name)
                .zip_file(Blob::new(zip))
                .architectures(architecture.clone())
                .send()
                .await
                .map_err(|error| busy(&error, format!("uploading the code of function {name}")))?;
            return Err(Error::not_ready(format!(
                "Lambda is taking the new code of function {name}"
            )));
        }
        if !same_configuration {
            lambda
                .update_function_configuration()
                .function_name(&name)
                .role(&role_arn)
                .memory_size(memory)
                .timeout(timeout)
                .environment(environment)
                .send()
                .await
                .map_err(|error| busy(&error, format!("configuring function {name}")))?;
            return Err(Error::not_ready(format!(
                "Lambda is taking the new configuration of function {name}"
            )));
        }

        // 4.
        ensure_log_group(&logs, &name).await?;

        // 5. Callers reach the new code and configuration together.
        let before = release::alias(&lambda, &name).await?;
        let published = release::publish(&lambda, &name, &latest, &code_sha256).await?;
        let new = published.version().unwrap_or_default().to_owned();
        let versions = release::versions(&lambda, &name).await?;
        let version = |number: &str| versions.iter().find(|v| v.version() == Some(number));
        let mut keep = vec![new.as_str()];
        if let Some(alias) = &before {
            keep.push(&alias.version);
            keep.extend(alias.draining.as_ref().map(|d| d.version.as_str()));
        }
        release::prune(&lambda, &name, &versions, &keep).await?;

        // 6 and 7.
        let serving = match &before {
            Some(alias) if alias.version == new => new,
            // A publish that gave another number for what callers already
            // reach: they stay, and the new number goes as unreached.
            Some(alias)
                if version(&alias.version)
                    .is_some_and(|live| serving!(live) == serving!(&published)) =>
            {
                alias.version.clone()
            }
            Some(alias) => {
                if let Some(draining) = &alias.draining {
                    release::wait(draining, full, self.local).await;
                    let drained: Vec<_> = version(&draining.version).into_iter().cloned().collect();
                    release::prune(&lambda, &name, &drained, &[]).await?;
                }
                let timeout = version(&alias.version)
                    .and_then(|v| v.timeout())
                    .map_or(LONGEST_TIMEOUT, |t| t as u64);
                let draining = self.draining(&alias.version, timeout, full);
                release::point(&lambda, &name, Some(alias), &new, draining.as_ref()).await?;
                new
            }
            None => {
                // Before aliases, callers reached `$LATEST`, which had the
                // timeout last recorded, and now has the new one.
                let draining = request.prior.and_then(|prior| {
                    let old = Some(prior.attrs.timeout)
                        .filter(|t| *t > 0)
                        .map_or(LONGEST_TIMEOUT, u64::from);
                    let new = latest.timeout().map_or(0, |t| t as u64);
                    self.draining("$LATEST", old.max(new), full)
                });
                release::point(&lambda, &name, None, &new, draining.as_ref()).await?;
                new
            }
        };

        // There was no alias to point them at before.
        if !moved {
            release::mappings_to_alias(
                &lambda,
                request.identity,
                &name,
                &alias_arn,
                &subscriptions,
            )
            .await?;
        }

        // 8.
        let url = sync_url(&lambda, &name, props.url).await?;

        // 9. Each removal only once the version callers left has drained.
        let alias = release::alias(&lambda, &name)
            .await?
            .filter(|alias| alias.version == serving)
            .ok_or_else(|| {
                Error::not_ready(format!("the alias of {name} changed during the deploy"))
            })?;
        let shrink = policy_document(&widened.statements) != policy_document(&statements);
        let unneeded = secrets.is_empty() && parts.parameter;
        let managed = has_basic_execution_role(&iam, &name, &identity.partition).await?;
        let drained = alias
            .draining
            .as_ref()
            .is_none_or(|draining| self.local || draining.remaining(full) == 0);
        if shrink || unneeded || managed || drained {
            if let Some(draining) = &alias.draining {
                release::wait(draining, full, self.local).await;
            }
            if shrink {
                sync_policy(&iam, &name, &statements, &widened).await?;
            }
            if unneeded {
                delete_secrets(&ssm, &name).await?;
            }
            if managed {
                // The function's own logging statement has been in place
                // since step 2.
                detach_basic_execution_role(&iam, &name, &identity.partition).await?;
            }
            let versions = release::versions(&lambda, &name).await?;
            release::prune(&lambda, &name, &versions, &[&alias.version]).await?;
            if alias.draining.is_some() {
                release::drained(&lambda, &name, &alias).await?;
            }
        }

        let arn = format!(
            "{}:{ALIAS}",
            latest.function_arn().ok_or_else(|| Error::msg(format!(
                "Lambda did not return the ARN of function {name}"
            )))?
        );
        Ok(FunctionAttrs {
            arn,
            role_name: name.clone(),
            role_arn,
            url,
            code_sha256: artifact.sha256.clone(),
            memory: memory as u32,
            timeout: timeout as u32,
            architecture: props.architecture,
            environment_sha256: environment_hash(&env)?,
            secrets_parameter: env.contains_key(SECRETS_ENV).then_some(parameter),
            name,
        })
    }

    /// Everything is found from the function's identity: the function, its
    /// role and its secrets all go by the one name.
    async fn delete(&self, request: Delete<'_, Function<B, E, R>>) -> Result<()> {
        let identity = self.identity().await?;
        let config = self.config().await;
        let iam = aws_sdk_iam::Client::new(config);
        let lambda = aws_sdk_lambda::Client::new(config);
        let ssm = aws_sdk_ssm::Client::new(config);
        let logs = aws_sdk_cloudwatchlogs::Client::new(config);
        let name = &function_name(&request.identity);
        let role = name;

        let parts = Components::read(self, request.identity).await?;
        if parts.function.is_some() {
            remove_url(&lambda, name, Some(ALIAS)).await?;
            remove_url(&lambda, name, None).await?;
            match lambda.delete_function().function_name(name).send().await {
                Ok(_) => {}
                Err(error) if is_missing(&error) => {}
                Err(error) => {
                    return Err(describe(&error).context(format!("deleting function {name}")));
                }
            }
        }
        if parts.parameter {
            delete_secrets(&ssm, name).await?;
        }
        // The log group is a resource of its own, deleted as one, except
        // one no resource has applied yet: this deploy made it, or Lambda
        // did before the group was a resource. Until its resource applies
        // it, the function answers for it.
        crate::logs::delete_unclaimed(&logs, name).await?;
        if parts.role.is_none() {
            return Ok(());
        }

        // A role can only be deleted once nothing is attached to it.
        let everything = Granted {
            statements: Vec::new(),
            foreign: true,
        };
        match sync_policy(&iam, role, &[], &everything).await {
            Ok(()) => {}
            Err(error) if error.kind() == spelter::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match detach_basic_execution_role(&iam, role, &identity.partition).await {
            Ok(()) => {}
            Err(error) if error.kind() == spelter::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match iam.delete_role().role_name(role).send().await {
            Ok(_) => Ok(()),
            Err(error) if is_missing(&error) => Ok(()),
            Err(error) => Err(describe(&error).context(format!("deleting role {role}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FunctionConfiguration, LastUpdateStatus, ROLE_POLICY_LIMIT, State, fits, ready};
    use crate::iam::{Effect, Statement};
    use spelter::ErrorKind;

    fn reads(buckets: std::ops::Range<usize>) -> Vec<Statement> {
        buckets
            .map(|n| Statement {
                effect: Effect::Allow,
                actions: vec!["s3:GetObject".into()],
                resources: vec![format!("arn:aws:s3:::a-bucket-with-a-long-name-{n:04}/*")],
            })
            .collect()
    }

    #[test]
    fn a_deploy_whose_role_would_need_more_than_iam_allows_while_the_alias_moves_changes_nothing() {
        // Each version alone fits; both at once, as while the alias moves,
        // do not.
        let (old, new) = (reads(0..60), reads(60..120));
        assert!(super::policy_size(&old) < ROLE_POLICY_LIMIT);
        assert!(super::policy_size(&new) < ROLE_POLICY_LIMIT);
        let refused = fits("api", &new, &[old.as_slice(), &new].concat()).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Invalid);
        assert!(
            refused.to_string().contains("Nothing was changed"),
            "{refused}"
        );
        assert!(refused.to_string().contains("two steps"), "{refused}");
        // What is already allowed and needed again counts once.
        assert!(fits("api", &new, &[new.as_slice(), &new].concat()).is_ok());
        // One version too big for any role says so instead.
        let huge = reads(0..150);
        let refused = fits("api", &huge, &huge).unwrap_err();
        assert!(refused.to_string().contains("split it"), "{refused}");
    }

    fn function(state: State, update: LastUpdateStatus) -> FunctionConfiguration {
        FunctionConfiguration::builder()
            .function_name("api")
            .state(state)
            .last_update_status(update)
            .state_reason("the role is gone")
            .last_update_status_reason("the zip is broken")
            .build()
    }

    #[test]
    fn a_plan_says_when_a_capped_wait_can_cut_old_invocations_short() {
        use super::cut_short;
        let note = cut_short(true, 900, false).unwrap();
        assert!(note.contains("after 60 of its 900 seconds"), "{note}");
        assert!(note.contains(".let_old_invocations_finish()"), "{note}");
        // Nothing moves, the timeout fits the wait, or the whole timeout
        // is waited.
        assert_eq!(cut_short(false, 900, false), None);
        assert_eq!(cut_short(true, 60, false), None);
        assert_eq!(cut_short(true, 10, false), None);
        assert_eq!(cut_short(true, 900, true), None);
        assert_eq!(cut_short(true, 1800, true), None);
        // A record without the timeout: the plan cannot know it, and says
        // what a longer one would meet.
        let unknown = cut_short(true, 0, false).unwrap();
        assert!(
            unknown.contains("after 60 seconds, if its timeout is longer"),
            "{unknown}"
        );
        assert_eq!(cut_short(true, 0, true), None);
        assert_eq!(cut_short(false, 0, false), None);
    }

    #[test]
    fn writing_a_default_out_moves_no_caller() {
        use super::{DEFAULT_MEMORY, DEFAULT_TIMEOUT, resized};
        // The prop goes from unset to its default: Lambda is given the same.
        assert!(!resized(true, DEFAULT_MEMORY, 256));
        assert!(!resized(true, DEFAULT_TIMEOUT, 10));
        // Another value, or a record that never kept one.
        assert!(resized(true, 512, 256));
        assert!(resized(true, DEFAULT_TIMEOUT, 0));
        // The prop does not differ.
        assert!(!resized(false, 512, 256));
    }

    #[test]
    fn a_function_lambda_is_still_changing_is_not_ready_and_a_failed_one_is_an_error() {
        use LastUpdateStatus::{Failed as UpdateFailed, InProgress, Successful};
        assert!(ready(&function(State::Active, Successful)).is_ok());
        for busy in [
            function(State::Pending, Successful),
            function(State::Active, InProgress),
        ] {
            assert_eq!(ready(&busy).unwrap_err().kind(), ErrorKind::NotReady);
        }
        let failed = ready(&function(State::Failed, Successful)).unwrap_err();
        assert_ne!(failed.kind(), ErrorKind::NotReady);
        assert!(failed.to_string().contains("the role is gone"), "{failed}");
        let failed = ready(&function(State::Active, UpdateFailed)).unwrap_err();
        assert_ne!(failed.kind(), ErrorKind::NotReady);
        assert!(failed.to_string().contains("the zip is broken"), "{failed}");
    }

    /// A function starts with its declared variables beside what `.env`
    /// sets, and two settings of one name are refused, whoever set them.
    #[test]
    fn declared_variables_join_the_environment_once() {
        use super::{Allow, environment, split_allowed};
        let variable = |name: &str, value: &str| Allow::Variable {
            variable: name.into(),
            value: value.into(),
        };
        let (statements, variables) = split_allowed(vec![
            variable("MAX_NOTE_BYTES", "4096"),
            Allow::Statement(reads(0..1).remove(0)),
            variable("MAX_NOTE_BYTES", "4096"),
        ])
        .unwrap();
        assert_eq!(statements.len(), 1);
        let set = std::collections::BTreeMap::from([("RUST_LOG".to_owned(), "info".to_owned())]);
        let env = environment(&set, variables.clone()).unwrap();
        assert_eq!(env["MAX_NOTE_BYTES"], "4096");
        assert_eq!(env["RUST_LOG"], "info");
        let error = split_allowed(vec![
            variable("MAX_NOTE_BYTES", "4096"),
            variable("MAX_NOTE_BYTES", "1"),
        ])
        .unwrap_err();
        assert!(error.to_string().contains("different values"), "{error}");
        let set = std::collections::BTreeMap::from([("MAX_NOTE_BYTES".to_owned(), "1".to_owned())]);
        let error = environment(&set, variables).unwrap_err();
        assert!(
            error.to_string().contains("set by Function::env"),
            "{error}"
        );
    }
}
