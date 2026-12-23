mod components;
mod logs;
mod release;

use release::ALIAS;

use crate::ownership::INSTANCE;
use crate::role;
use components::Components;
use release::{Draining, LONGEST_TIMEOUT};
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, SystemTime};

use aws_sdk_lambda::primitives::Blob;
use aws_sdk_lambda::types::{
    Architecture as SdkArchitecture, Environment, FunctionCode, FunctionConfiguration,
    FunctionUrlAuthType, LastUpdateStatus, LoggingConfig, Runtime, State,
};
use aws_sdk_ssm::types::ParameterType;
use spelter::prelude::*;
use spelter::{
    Apply, Delete, Error, FUNCTION_ENV, Forecast, Found, Identity, NameOptions, Observe, Planning,
    Provider, STAGE_ENV,
};

use super::function::{Allow, Architecture, Function, FunctionAttrs, FunctionProps, LOGS_FIELD};
use super::runtime::{SECRETS_ENV, SECRETS_VERSION_ENV, WIRING_ENV};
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

fn written(policy: &str) -> bool {
    policy == INLINE_POLICY
}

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
    let size = serde_json::to_vec(env)?.len();
    if size > 4096 {
        return Err(Error::invalid(format!(
            "The function’s environment variables take {size} bytes as JSON. Reduce the total to 4096 bytes (4 KB) or less (https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html)"
        )));
    }
    Ok(())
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

#[derive(Clone, Default)]
struct Granted {
    statements: Vec<Statement>,
    foreign: bool,
}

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
    // https://docs.aws.amazon.com/IAM/latest/APIReference/API_GetRolePolicy.html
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

fn policy_size(statements: &[Statement]) -> usize {
    policy_document(statements).map_or(0, |document| {
        document.chars().filter(|c| !c.is_whitespace()).count()
    })
}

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

async fn sync_secrets(
    ssm: &aws_sdk_ssm::Client,
    function: &str,
    secrets: &BTreeMap<String, serde_json::Value>,
    instance: &str,
    exists: bool,
) -> Result<Option<i64>> {
    let parameter = secrets_parameter(function);
    if secrets.is_empty() {
        return Ok(None);
    }
    let desired = serde_json::to_string(secrets)?;
    let store = ssm
        .put_parameter()
        .name(&parameter)
        .description("Secrets of a Lambda function deployed with spelter")
        .value(&desired)
        .r#type(ParameterType::SecureString);
    let store = if exists {
        let live = ssm
            .get_parameter()
            .name(&parameter)
            .with_decryption(true)
            .send()
            .await
            .map_err(|error| {
                describe(&error).context(format!("reading the secrets of {function}"))
            })?
            .parameter
            .ok_or_else(|| Error::invalid("SSM omitted the parameter"))?;
        if live.value() == Some(desired.as_str()) {
            return Ok(Some(live.version()));
        }
        store.overwrite(true)
    } else {
        store.overwrite(false).tags(
            aws_sdk_ssm::types::Tag::builder()
                .key(INSTANCE)
                .value(instance)
                .build()?,
        )
    };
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

async fn statements(lambda: &aws_sdk_lambda::Client, name: &str) -> Result<Vec<String>> {
    let policy = match lambda
        .get_policy()
        .function_name(name)
        .qualifier(ALIAS)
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

async fn remove_url(lambda: &aws_sdk_lambda::Client, name: &str) -> Result<()> {
    if url_of(lambda, name, Some(ALIAS)).await?.is_some() {
        match lambda
            .delete_function_url_config()
            .function_name(name)
            .qualifier(ALIAS)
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
    let present = statements(lambda, name).await?;
    for statement in [URL_STATEMENT, URL_INVOKE_STATEMENT] {
        if !present.iter().any(|id| id == statement) {
            continue;
        }
        match lambda
            .remove_permission()
            .function_name(name)
            .qualifier(ALIAS)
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

async fn sync_url(
    lambda: &aws_sdk_lambda::Client,
    name: &str,
    wanted: bool,
) -> Result<Option<String>> {
    if !wanted {
        remove_url(lambda, name).await?;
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
    let present = statements(lambda, name).await?;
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
            Err(error) if code(&error) == Some("ResourceConflictException") => {}
            Err(error) => {
                return Err(
                    describe(&error).context(format!("making the URL of function {name} public"))
                );
            }
        }
    }
    Ok(Some(url))
}

pub(crate) fn function_name(identity: &Identity<'_>) -> String {
    identity.physical_name_with(&NameOptions::default().max_length(64))
}

impl Aws {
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

    fn draining(&self, version: &str, timeout: u64, full: bool) -> Option<Draining> {
        (!self.local).then(|| Draining {
            version: version.to_owned(),
            until: SystemTime::now() + Duration::from_secs(release::drain(timeout, full)),
        })
    }
}

const VERSIONED: [&str; 3] = ["code", "architecture", "env"];

const DEFAULT_MEMORY: u32 = 256;
const DEFAULT_TIMEOUT: u32 = 10;

fn resized(differs: bool, new: u32, recorded: u32) -> bool {
    differs && new != recorded
}

fn cut_short(moves: bool, timeout: u32, full: bool) -> Option<String> {
    if !moves {
        return None;
    }
    let method = ".let_old_invocations_finish() waits the whole timeout";
    let losing = "an invocation still running on the version callers leave may lose that version and what it needs";
    let timeout = u64::from(timeout);
    let wait = release::drain(timeout, full);
    (wait < timeout).then(|| format!("{losing} after {wait} of its {timeout} seconds; {method}"))
}

fn environment_hash(vars: &HashMap<String, String>) -> Result<String> {
    let sorted: BTreeMap<_, _> = vars.iter().collect();
    Ok(spelter::Artifact::content_digest(serde_json::to_vec(
        &sorted,
    )?))
}

#[derive(PartialEq)]
struct Serving {
    code_sha256: Option<String>,
    role: Option<String>,
    architecture: Option<SdkArchitecture>,
    memory: Option<i32>,
    timeout: Option<i32>,
    env: HashMap<String, String>,
    log_group: Option<String>,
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
            log_group: c
                .logging_config()
                .and_then(|l| l.log_group())
                .map(str::to_owned),
        }
    }};
}

fn function_name_of(latest: &FunctionConfiguration) -> Result<&str> {
    latest
        .function_name()
        .ok_or_else(|| Error::invalid("Lambda omitted the function name"))
}

fn latest_attrs(latest: &FunctionConfiguration) -> Result<FunctionAttrs> {
    let name = function_name_of(latest)?;
    let arn = latest.function_arn().unwrap_or_default().to_owned();
    attrs_of(name, arn, serving!(latest), None)
}

async fn live_attrs(
    lambda: &aws_sdk_lambda::Client,
    latest: &aws_sdk_lambda::types::FunctionConfiguration,
) -> Result<FunctionAttrs> {
    let name = function_name_of(latest)?;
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
    attrs_of(name, arn, live, url)
}

fn attrs_of(name: &str, arn: String, live: Serving, url: Option<String>) -> Result<FunctionAttrs> {
    use base64::Engine;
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
        log_group: live.log_group,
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
        let group = target.attrs.and_then(|attrs| attrs.log_group.clone());
        let group = group.unwrap_or_else(|| logs::default_group(&function_name(&target.identity)));
        Ok(Some(logs::source(self.clone(), group, query)))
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
        let mut access = json!({});
        if r.private_wiring {
            let parameter = secrets_parameter(function);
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
        let confirmed = request.attrs.is_some();
        let ours = |found: &spelter::Evidence| {
            spelter::judge(found, request.identity, confirmed, None).verdict
                == spelter::Verdict::Ours
        };
        let Some(live) = &parts.function else {
            parts.check(ours)?;
            return Ok(None);
        };
        let evidence = parts.evidence(request.identity.instance);
        let evidence = evidence.ok_or_else(|| Error::invalid("the function was found unmarked"))?;
        if !ours(&evidence) {
            return Ok(Some(Found::new(latest_attrs(live)?, evidence)));
        }
        let lambda = aws_sdk_lambda::Client::new(self.config().await);
        let attrs = live_attrs(&lambda, live).await?;
        if parts.role.as_deref() != Some(&attrs.role_arn) {
            return Err(Error::conflict(
                "the function no longer uses its managed execution role",
            ));
        }
        Ok(Some(Found::new(attrs, evidence)))
    }

    async fn by_hand(
        &self,
        request: Observe<'_, Function<B, E, R>>,
        _: &std::collections::BTreeSet<String>,
    ) -> Result<Vec<spelter::ByHand>> {
        let iam = aws_sdk_iam::Client::new(self.config().await);
        let name = function_name(&request.identity);
        let found = role::read(&iam, &name);
        let (found, mut by_hand) = tokio::try_join!(found, role::attached(&iam, &name, written))?;
        let Some(found) = found else {
            return Ok(Vec::new());
        };
        let instance = found.tags().iter().find(|tag| tag.key() == INSTANCE);
        if instance.is_none_or(|tag| tag.value() != request.identity.instance) {
            return Ok(Vec::new());
        }
        by_hand.extend(role::retrusted(
            &found,
            &serde_json::from_str(TRUST_POLICY)?,
        ));
        Ok(by_hand)
    }

    async fn plan(
        &self,
        request: Planning<'_, Function<B, E, R>>,
    ) -> Result<Forecast<Function<B, E, R>>> {
        let name = function_name(&request.identity);
        let mut log_group = None;
        if let Some(props) = request.props {
            validate(props)?;
            let mut plain = BTreeMap::new();
            let mut allowed = Vec::new();
            let mut has_secrets = false;
            for (field, grant) in request.given() {
                if field == LOGS_FIELD {
                    log_group = grant.wiring.as_plain();
                } else if let Some(value) = grant.wiring.as_plain() {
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
            if request.changes.prop("url") || request.changes.unknown("url") {
                forecast = forecast.unknown(|function| &function.url);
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
                let moves = request.changes.given()
                    || VERSIONED.iter().any(|prop| differs(prop))
                    || resized(differs("memory"), memory, prior.attrs.memory)
                    || resized(differs("timeout"), timeout, prior.attrs.timeout);
                if let Some(note) =
                    cut_short(moves, prior.attrs.timeout, props.finish_old_invocations)
                {
                    forecast = forecast.note(note);
                }
            }
        }
        forecast = forecast
            .know(|function| &function.name, &name)
            .know(|function| &function.arn, &arn)
            .know(|function| &function.role_name, &name)
            .know(|function| &function.role_arn, &role_arn);
        forecast = match log_group
            .map(serde_json::from_value::<String>)
            .transpose()?
        {
            Some(group) => forecast.know(|function| &function.log_group, &Some(group)),
            None => forecast.unknown(|function| &function.log_group),
        };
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
        let mut deploy = Deploy::read(self, &request).await?;
        deploy.store_secrets().await?;
        let role_arn = deploy.widen_role().await?;
        let latest = deploy.update_latest(&role_arn).await?;
        let serving = deploy.move_alias(&latest).await?;
        let url = sync_url(&deploy.lambda, &deploy.name, deploy.props.url).await?;
        deploy.retire_what_only_old_versions_need(&serving).await?;
        deploy.attrs(&latest, role_arn, url)
    }

    async fn delete(&self, request: Delete<'_, Function<B, E, R>>) -> Result<()> {
        let config = self.config().await;
        let iam = aws_sdk_iam::Client::new(config);
        let lambda = aws_sdk_lambda::Client::new(config);
        let ssm = aws_sdk_ssm::Client::new(config);
        let name = &function_name(&request.identity);
        let role = name;

        let parts = Components::read(self, request.identity).await?;
        parts.check(|found| request.may_write(found))?;
        if parts.role.is_some() {
            role::unblocked(&iam, role, written).await?;
        }
        if parts.function.is_some() {
            remove_url(&lambda, name).await?;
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
        if parts.role.is_none() {
            return Ok(());
        }
        let everything = Granted {
            statements: Vec::new(),
            foreign: true,
        };
        match sync_policy(&iam, role, &[], &everything).await {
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

struct Deploy<'a> {
    aws: &'a Aws,
    instance: &'a str,
    iam: aws_sdk_iam::Client,
    lambda: aws_sdk_lambda::Client,
    ssm: aws_sdk_ssm::Client,
    name: String,
    log_group: String,
    props: &'a FunctionProps,
    zip: Vec<u8>,
    env: HashMap<String, String>,
    secrets: BTreeMap<String, serde_json::Value>,
    parts: Components,
    needed: Vec<Statement>,
    granted: Granted,
    widened: Granted,
}

impl<'a> Deploy<'a> {
    async fn read<B, E: Trigger<R>, R>(
        aws: &'a Aws,
        request: &Apply<'a, Function<B, E, R>>,
    ) -> Result<Self>
    where
        B: Bindings<Function> + Send + Sync,
        R: 'static,
    {
        let identity = aws.identity().await?;
        let config = aws.config().await;
        let name = function_name(&request.identity);
        let props = request.props;
        validate(props)?;
        let (allowed, mut wired) = spelter::allowed::<Function>(request.given)?;
        let (mut needed, variables) = split_allowed(allowed)?;
        let log_group = wired
            .remove(LOGS_FIELD)
            .and_then(|group| group.as_plain()?.as_str().map(str::to_owned))
            .ok_or_else(|| Error::invalid(format!("function {name} is given no log group")))?;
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
        let env = function_environment(
            request.identity,
            &props.env,
            variables,
            &plain,
            !secrets.is_empty(),
        )?;
        let zip = props.code.read().await?;
        let parts = Components::read(aws, request.identity).await?;
        if request.prior.is_some() && parts.function.is_none() {
            return Err(Error::conflict("the function disappeared during update"));
        }
        parts.check(|found| request.may_write(found))?;
        let (partition, region, account) =
            (&identity.partition, &identity.region, &identity.account_id);
        if !secrets.is_empty() {
            let parameter = secrets_parameter(&name);
            needed.push(parameter_policy(partition, region, account, &parameter));
        }
        let iam = aws_sdk_iam::Client::new(config);
        let granted = match parts.role {
            Some(_) => granted(&iam, &name).await?,
            None => Granted::default(),
        };
        let widened = Granted {
            statements: [granted.statements.as_slice(), &needed].concat(),
            foreign: false,
        };
        fits(&name, &needed, &widened.statements)?;
        Ok(Deploy {
            aws,
            instance: request.identity.instance,
            iam,
            lambda: aws_sdk_lambda::Client::new(config),
            ssm: aws_sdk_ssm::Client::new(config),
            name,
            log_group,
            props,
            zip,
            env,
            secrets,
            parts,
            needed,
            granted,
            widened,
        })
    }

    async fn store_secrets(&mut self) -> Result<()> {
        let exists = self.parts.parameter;
        let stored = sync_secrets(&self.ssm, &self.name, &self.secrets, self.instance, exists);
        if let Some(version) = stored.await? {
            self.env
                .insert(SECRETS_VERSION_ENV.to_string(), version.to_string());
            check_size(&self.env)?;
        }
        Ok(())
    }

    async fn widen_role(&self) -> Result<String> {
        let role = self.parts.role.clone();
        let role_arn = ensure_role(&self.iam, &self.name, self.instance, role).await?;
        sync_policy(
            &self.iam,
            &self.name,
            &self.widened.statements,
            &self.granted,
        )
        .await?;
        Ok(role_arn)
    }

    fn memory(&self) -> i32 {
        self.props.memory.unwrap_or(DEFAULT_MEMORY) as i32
    }

    fn timeout(&self) -> i32 {
        self.props.timeout.unwrap_or(DEFAULT_TIMEOUT) as i32
    }

    fn architecture(&self) -> SdkArchitecture {
        match self.props.architecture {
            Architecture::X86_64 => SdkArchitecture::X8664,
            Architecture::Arm64 => SdkArchitecture::Arm64,
        }
    }

    async fn update_latest(&self, role_arn: &str) -> Result<FunctionConfiguration> {
        let (lambda, name) = (&self.lambda, &self.name);
        let environment = Environment::builder()
            .set_variables(Some(self.env.clone()))
            .build();
        let logging = LoggingConfig::builder().log_group(&self.log_group).build();
        let Some(latest) = &self.parts.function else {
            lambda
                .create_function()
                .function_name(name)
                .tags(INSTANCE, self.instance)
                .runtime(Runtime::Providedal2023)
                .handler("bootstrap")
                .role(role_arn)
                .architectures(self.architecture())
                .memory_size(self.memory())
                .timeout(self.timeout())
                .environment(environment)
                .logging_config(logging)
                .code(
                    FunctionCode::builder()
                        .zip_file(Blob::new(self.zip.clone()))
                        .build(),
                )
                .send()
                .await
                .map_err(|error| describe(&error).context(format!("creating function {name}")))?;
            return Err(Error::not_ready(format!(
                "Lambda is creating function {name}"
            )));
        };
        ready(latest)?;
        if latest.code_sha256() != Some(self.props.code.sha256_base64().as_str())
            || latest.architectures() != [self.architecture()]
        {
            lambda
                .update_function_code()
                .function_name(name)
                .zip_file(Blob::new(self.zip.clone()))
                .architectures(self.architecture())
                .send()
                .await
                .map_err(|error| busy(&error, format!("uploading the code of function {name}")))?;
            return Err(Error::not_ready(format!(
                "Lambda is taking the new code of function {name}"
            )));
        }
        if latest.memory_size() != Some(self.memory())
            || latest.timeout() != Some(self.timeout())
            || latest.role() != Some(role_arn)
            || latest.environment().and_then(|e| e.variables()) != Some(&self.env)
            || latest.logging_config().and_then(|l| l.log_group()) != Some(self.log_group.as_str())
        {
            lambda
                .update_function_configuration()
                .function_name(name)
                .role(role_arn)
                .memory_size(self.memory())
                .timeout(self.timeout())
                .environment(environment)
                .logging_config(logging)
                .send()
                .await
                .map_err(|error| busy(&error, format!("configuring function {name}")))?;
            return Err(Error::not_ready(format!(
                "Lambda is taking the new configuration of function {name}"
            )));
        }
        Ok(latest.clone())
    }

    async fn move_alias(&self, latest: &FunctionConfiguration) -> Result<String> {
        let (lambda, name) = (&self.lambda, self.name.as_str());
        let full = self.props.finish_old_invocations;
        let before = release::alias(lambda, name).await?;
        let code = self.props.code.sha256_base64();
        let published = release::publish(lambda, name, latest, &code).await?;
        let new = published.version().unwrap_or_default().to_owned();
        let versions = release::versions(lambda, name).await?;
        let version = |number: &str| versions.iter().find(|v| v.version() == Some(number));
        let mut keep = vec![new.as_str()];
        if let Some(alias) = &before {
            keep.push(&alias.version);
            keep.extend(alias.draining.as_ref().map(|d| d.version.as_str()));
        }
        release::prune(lambda, name, &versions, &keep).await?;
        let Some(alias) = before else {
            release::point(lambda, name, None, &new, None).await?;
            return Ok(new);
        };
        if alias.version == new
            || version(&alias.version).is_some_and(|live| serving!(live) == serving!(&published))
        {
            return Ok(alias.version);
        }
        if let Some(draining) = &alias.draining {
            release::wait(draining, full, self.aws.local).await;
            let drained: Vec<_> = version(&draining.version).into_iter().cloned().collect();
            release::prune(lambda, name, &drained, &[]).await?;
        }
        let timeout = version(&alias.version)
            .and_then(|v| v.timeout())
            .map_or(LONGEST_TIMEOUT, |t| t as u64);
        let draining = self.aws.draining(&alias.version, timeout, full);
        release::point(lambda, name, Some(&alias), &new, draining.as_ref()).await?;
        Ok(new)
    }

    async fn retire_what_only_old_versions_need(&self, serving: &str) -> Result<()> {
        let (lambda, name) = (&self.lambda, self.name.as_str());
        let full = self.props.finish_old_invocations;
        let alias = release::alias(lambda, name)
            .await?
            .filter(|alias| alias.version == serving)
            .ok_or_else(|| {
                Error::not_ready(format!("the alias of {name} changed during the deploy"))
            })?;
        let shrink = policy_document(&self.widened.statements) != policy_document(&self.needed);
        let unneeded = self.secrets.is_empty() && self.parts.parameter;
        let drained = alias
            .draining
            .as_ref()
            .is_none_or(|draining| self.aws.local || draining.remaining(full).is_zero());
        if !(shrink || unneeded || drained) {
            return Ok(());
        }
        if let Some(draining) = &alias.draining {
            release::wait(draining, full, self.aws.local).await;
        }
        if shrink {
            sync_policy(&self.iam, name, &self.needed, &self.widened).await?;
        }
        if unneeded {
            delete_secrets(&self.ssm, name).await?;
        }
        let versions = release::versions(lambda, name).await?;
        release::prune(lambda, name, &versions, &[&alias.version]).await?;
        if alias.draining.is_some() {
            release::drained(lambda, name, &alias).await?;
        }
        Ok(())
    }

    fn attrs(
        &self,
        latest: &FunctionConfiguration,
        role_arn: String,
        url: Option<String>,
    ) -> Result<FunctionAttrs> {
        let name = &self.name;
        let unqualified = latest.function_arn().ok_or_else(|| {
            Error::msg(format!("Lambda did not return the ARN of function {name}"))
        })?;
        Ok(FunctionAttrs {
            arn: format!("{unqualified}:{ALIAS}"),
            role_name: name.clone(),
            role_arn,
            url,
            code_sha256: self.props.code.sha256.clone(),
            memory: self.memory() as u32,
            timeout: self.timeout() as u32,
            architecture: self.props.architecture,
            environment_sha256: environment_hash(&self.env)?,
            secrets_parameter: self
                .env
                .contains_key(SECRETS_ENV)
                .then(|| secrets_parameter(name)),
            name: name.clone(),
            log_group: Some(self.log_group.clone()),
        })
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
        assert!(fits("api", &new, &[new.as_slice(), &new].concat()).is_ok());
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
        assert_eq!(cut_short(false, 900, false), None);
        assert_eq!(cut_short(true, 60, false), None);
        assert_eq!(cut_short(true, 10, false), None);
        assert_eq!(cut_short(true, 900, true), None);
        assert_eq!(cut_short(true, 1800, true), None);
    }

    #[test]
    fn writing_a_default_out_moves_no_caller() {
        use super::{DEFAULT_MEMORY, DEFAULT_TIMEOUT, resized};
        assert!(!resized(true, DEFAULT_MEMORY, 256));
        assert!(!resized(true, DEFAULT_TIMEOUT, 10));
        assert!(resized(true, 512, 256));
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
