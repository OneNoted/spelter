//! Deploying a function: its role, its secrets, its code and its URL.
//!
//! A program built to run as a function is compiled without this file and
//! without the AWS control-plane clients it uses.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use aws_sdk_lambda::primitives::Blob;
use aws_sdk_lambda::types::{
    Architecture as SdkArchitecture, Environment, FunctionCode, FunctionUrlAuthType,
    LastUpdateStatus, Runtime, State,
};
use aws_sdk_ssm::types::ParameterType;
use spelter::prelude::*;
use spelter::{
    Apply, Delete, Error, FUNCTION_ENV, Forecast, Found, Identity, NameOptions, Observe, Planning,
    Provider, STAGE_ENV,
};

use super::function::{Architecture, Function, FunctionAttrs, SECRETS_ENV, WIRING_ENV};
use crate::aws::{Aws, code, describe, is_missing};
use crate::iam::{Statement, policy_document};

/// The version of the secrets parameter the function was deployed with.
const SECRETS_VERSION_ENV: &str = "SPELTER_SECRETS_VERSION";

const TRUST_POLICY: &str = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Service":"lambda.amazonaws.com"},"Action":"sts:AssumeRole"}]}"#;
const INLINE_POLICY: &str = "spelter-bindings";
const URL_STATEMENT: &str = "FunctionURLAllowPublicAccess";
const URL_INVOKE_STATEMENT: &str = "FunctionURLInvokeAllowPublicAccess";
/// Lambda accepts at most this many bytes of zip in a create or update call.
const MAX_DIRECT_UPLOAD: u64 = 50 * 1024 * 1024;

fn logging_policy(partition: &str) -> String {
    format!("arn:{partition}:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole")
}

fn secrets_parameter(function: &str) -> String {
    format!("/spelter/{function}/secrets")
}

async fn ensure_role(iam: &aws_sdk_iam::Client, name: &str, partition: &str) -> Result<String> {
    let arn = match iam.get_role().role_name(name).send().await {
        Ok(found) => found.role().map(|role| role.arn().to_string()),
        Err(error) if is_missing(&error) => None,
        Err(error) => return Err(describe(&error).context(format!("looking up role {name}"))),
    };
    let arn = match arn {
        Some(arn) => arn,
        None => {
            let created = iam
                .create_role()
                .role_name(name)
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
    // Lets the function write its logs.
    iam.attach_role_policy()
        .role_name(name)
        .policy_arn(logging_policy(partition))
        .send()
        .await
        .map_err(|error| {
            describe(&error).context(format!("attaching the logging policy to role {name}"))
        })?;
    Ok(arn)
}

async fn sync_policy(
    iam: &aws_sdk_iam::Client,
    role: &str,
    statements: &[Statement],
) -> Result<()> {
    match policy_document(statements) {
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

/// Store the function's secret wiring, by field, in its parameter, or
/// remove the parameter if there is none. Returns the parameter's name and version if it exists
/// afterwards. The version changes only when a secret does.
async fn sync_secrets(
    ssm: &aws_sdk_ssm::Client,
    function: &str,
    secrets: &BTreeMap<String, serde_json::Value>,
) -> Result<Option<(String, i64)>> {
    let parameter = secrets_parameter(function);
    if secrets.is_empty() {
        delete_secrets(ssm, function).await?;
        return Ok(None);
    }
    let desired = serde_json::to_string(secrets)?;
    let live = match ssm
        .get_parameter()
        .name(&parameter)
        .with_decryption(true)
        .send()
        .await
    {
        Ok(found) => found.parameter().cloned(),
        Err(error) if is_missing(&error) => None,
        Err(error) => {
            return Err(describe(&error).context(format!("reading the secrets of {function}")));
        }
    };
    if let Some(live) = &live
        && live.value() == Some(desired.as_str())
    {
        return Ok(Some((parameter, live.version())));
    }
    let stored = ssm
        .put_parameter()
        .name(&parameter)
        .description("Secrets of a Lambda function deployed with spelter")
        .value(desired)
        .r#type(ParameterType::SecureString)
        .overwrite(true)
        .send()
        .await
        .map_err(|error| describe(&error).context(format!("storing the secrets of {function}")))?;
    Ok(Some((parameter, stored.version())))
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

/// Wait until Lambda has finished creating or updating the function.
async fn settled(lambda: &aws_sdk_lambda::Client, name: &str) -> Result<()> {
    for _ in 0..240 {
        let configuration = lambda
            .get_function_configuration()
            .function_name(name)
            .send()
            .await
            .map_err(|error| describe(&error).context(format!("checking function {name}")))?;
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
        let pending = configuration.state() == Some(&State::Pending)
            || configuration.last_update_status() == Some(&LastUpdateStatus::InProgress);
        if !pending {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(Error::msg(format!(
        "function {name} was still being updated after two minutes"
    )))
}

async fn remove_url(lambda: &aws_sdk_lambda::Client, name: &str) -> Result<()> {
    match lambda
        .delete_function_url_config()
        .function_name(name)
        .send()
        .await
    {
        Ok(_) => {}
        Err(error) if is_missing(&error) => {}
        Err(error) => {
            return Err(describe(&error).context(format!("removing the URL of function {name}")));
        }
    }
    for statement in [URL_STATEMENT, URL_INVOKE_STATEMENT] {
        match lambda
            .remove_permission()
            .function_name(name)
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
    let live = match lambda
        .get_function_url_config()
        .function_name(name)
        .send()
        .await
    {
        Ok(config) => Some(config.function_url().to_string()),
        Err(error) if is_missing(&error) => None,
        Err(error) => {
            return Err(describe(&error).context(format!("looking up the URL of function {name}")));
        }
    };
    if !wanted {
        if live.is_some() {
            remove_url(lambda, name).await?;
        }
        return Ok(None);
    }
    let url = match live {
        Some(url) => url,
        None => lambda
            .create_function_url_config()
            .function_name(name)
            .auth_type(FunctionUrlAuthType::None)
            .send()
            .await
            .map_err(|error| {
                describe(&error).context(format!("creating the URL of function {name}"))
            })?
            .function_url()
            .to_string(),
    };
    // A public URL needs both statements on the function's policy.
    let invoke_url = lambda
        .add_permission()
        .function_name(name)
        .statement_id(URL_STATEMENT)
        .action("lambda:InvokeFunctionUrl")
        .principal("*")
        .function_url_auth_type(FunctionUrlAuthType::None);
    let invoke_function = lambda
        .add_permission()
        .function_name(name)
        .statement_id(URL_INVOKE_STATEMENT)
        .action("lambda:InvokeFunction")
        .principal("*")
        .invoked_via_function_url(true);
    for permission in [invoke_url, invoke_function] {
        match permission.send().await {
            Ok(_) => {}
            // The statement is already there from an earlier deploy.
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

/// The name a function, its role and its secrets parameter go by. It
/// follows from the function's identity alone, so the function can be
/// found and deleted without anything an earlier deploy reported.
fn function_name(identity: &Identity<'_>) -> String {
    identity.physical_name_with(&NameOptions::default().max_length(64))
}

impl Aws {
    /// Everything about a function that follows from its name.
    async fn function_arns(&self, name: &str) -> Result<(String, String)> {
        let identity = self.identity().await?;
        Ok((
            format!(
                "arn:{}:lambda:{}:{}:function:{name}",
                identity.partition, identity.region, identity.account_id
            ),
            format!(
                "arn:{}:iam::{}:role/{name}",
                identity.partition, identity.account_id
            ),
        ))
    }
}

fn environment_hash(vars: &HashMap<String, String>) -> Result<String> {
    use sha2::{Digest, Sha256};
    let sorted: BTreeMap<_, _> = vars.iter().collect();
    Ok(Sha256::digest(serde_json::to_vec(&sorted)?)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

async fn live_attrs(
    lambda: &aws_sdk_lambda::Client,
    live: &aws_sdk_lambda::types::FunctionConfiguration,
) -> Result<FunctionAttrs> {
    use base64::Engine;
    let name = live
        .function_name()
        .ok_or_else(|| Error::invalid("Lambda omitted the function name"))?;
    let url = match lambda
        .get_function_url_config()
        .function_name(name)
        .send()
        .await
    {
        Ok(config) => Some(config.function_url().to_string()),
        Err(error) if is_missing(&error) => None,
        Err(error) => return Err(describe(&error).context(format!("looking up the URL of {name}"))),
    };
    let empty = HashMap::new();
    let env = live
        .environment()
        .and_then(|e| e.variables())
        .unwrap_or(&empty);
    let code = base64::engine::general_purpose::STANDARD
        .decode(live.code_sha256().unwrap_or_default())
        .map_err(|_| Error::invalid("invalid Lambda code hash"))?;
    let role = live.role().unwrap_or_default();
    let architecture = match live.architectures().first() {
        Some(SdkArchitecture::Arm64) => Architecture::Arm64,
        Some(SdkArchitecture::X8664) | None => Architecture::X86_64,
        Some(_) => return Err(Error::invalid("unsupported Lambda architecture")),
    };
    Ok(FunctionAttrs {
        arn: live.function_arn().unwrap_or_default().into(),
        role_name: role.rsplit('/').next().unwrap_or_default().into(),
        role_arn: role.into(),
        url,
        code_sha256: code.iter().map(|b| format!("{b:02x}")).collect(),
        memory: live.memory_size().unwrap_or_default() as u32,
        timeout: live.timeout().unwrap_or_default() as u32,
        architecture,
        environment_sha256: environment_hash(env)?,
        secrets_parameter: env.get(SECRETS_ENV).cloned(),
        name: name.into(),
    })
}

impl<B: Bindings<Function> + Send + Sync> Provider<Function<B>> for Aws {
    fn version(&self) -> u32 {
        1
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

    fn stable_identity(&self, identity: Identity<'_>) -> Option<Forecast<Function<B>>> {
        let name = function_name(&identity);
        Some(
            Forecast::<Function<B>>::update()
                .know(|f| &f.name, &name)
                .know(|f| &f.role_name, &name),
        )
    }

    async fn observe(
        &self,
        request: Observe<'_, Function<B>>,
    ) -> Result<Option<Found<FunctionAttrs>>> {
        let name = function_name(&request.identity);
        let config = self.config().await;
        let lambda = aws_sdk_lambda::Client::new(config);
        let result = match lambda.get_function().function_name(&name).send().await {
            Ok(found) => found,
            Err(error) if is_missing(&error) => return Ok(None),
            Err(error) => {
                return Err(describe(&error).context(format!("looking up function {name}")));
            }
        };
        let live = result
            .configuration()
            .ok_or_else(|| Error::invalid("missing Lambda configuration"))?;
        Ok(Some(Found::Owned(live_attrs(&lambda, live).await?)))
    }

    /// A function's name and ARNs follow from its identity, and its code
    /// hash from its props. Its URL exists only once Lambda has made it.
    async fn plan(&self, request: Planning<'_, Function<B>>) -> Result<Forecast<Function<B>>> {
        let name = function_name(&request.identity);
        let (arn, role_arn) = self.function_arns(&name).await?;
        let mut forecast = request.forecast();
        if let Some(prior) = request.prior {
            forecast = forecast.attrs(prior.attrs);
            if request.changes.prop("url") || request.changes.unknown("url") {
                forecast = forecast.unknown(|function| &function.url);
            }
            if request.changes.given() {
                forecast = forecast.unknown(|function| &function.secrets_parameter);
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
                .know(|f| &f.memory, &props.memory.unwrap_or(256))
                .know(|f| &f.timeout, &props.timeout.unwrap_or(10))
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

    async fn apply(&self, request: Apply<'_, Function<B>>) -> Result<FunctionAttrs> {
        let identity = self.identity().await?;
        let config = self.config().await;
        let iam = aws_sdk_iam::Client::new(config);
        let lambda = aws_sdk_lambda::Client::new(config);
        let ssm = aws_sdk_ssm::Client::new(config);
        let name = function_name(&request.identity);
        let props = request.props;

        // The whole of bindings, for this provider: allow what was asked,
        // and hand the code what was wired. Wiring that is secret goes
        // into one encrypted parameter; the rest into the environment.
        let (mut statements, wired) = spelter::allowed::<Function>(request.given)?;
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
        let mut env: HashMap<String, String> = props.env.clone().into_iter().collect();
        env.insert(WIRING_ENV.to_string(), serde_json::to_string(&plain)?);
        // These tell the program, started by Lambda, which function it is.
        env.insert(FUNCTION_ENV.to_string(), request.identity.id.to_string());
        env.insert(STAGE_ENV.to_string(), request.identity.stage.to_string());

        let artifact = &props.code;
        if artifact.size > MAX_DIRECT_UPLOAD {
            return Err(Error::invalid(format!(
                "the function's zip is {} MB; Lambda accepts at most 50 MB uploaded directly",
                artifact.size / (1024 * 1024)
            )));
        }
        let zip_path = artifact.path();
        let zip = tokio::fs::read(&zip_path).await.map_err(|error| {
            Error::msg(format!(
                "the built function is missing from {}: {error}",
                zip_path.display()
            ))
        })?;

        if spelter::Artifact::content_digest(&zip) != artifact.sha256 {
            return Err(Error::invalid(format!(
                "the built function at {} changed. Rebuild before deployment",
                zip_path.display()
            )));
        }

        // The function is told the parameter's name and allowed to read
        // that parameter and no other. The version is in the environment
        // so that a changed secret starts fresh instances, which read it
        // again.
        let parameter = sync_secrets(&ssm, &name, &secrets).await?;
        if let Some((parameter, version)) = &parameter {
            env.insert(SECRETS_ENV.to_string(), parameter.clone());
            env.insert(SECRETS_VERSION_ENV.to_string(), version.to_string());
            statements.push(Statement {
                effect: crate::iam::Effect::Allow,
                actions: vec!["ssm:GetParameter".to_string()],
                resources: vec![format!(
                    "arn:{}:ssm:{}:{}:parameter{parameter}",
                    identity.partition, identity.region, identity.account_id
                )],
            });
        }

        // The role and its policy come first: the function cannot be
        // created without a role, and should never run without its
        // permissions.
        let role_arn = ensure_role(&iam, &name, &identity.partition).await?;
        sync_policy(&iam, &name, &statements).await?;

        let memory = props.memory.unwrap_or(256) as i32;
        let timeout = props.timeout.unwrap_or(10) as i32;
        let architecture = match props.architecture {
            Architecture::X86_64 => SdkArchitecture::X8664,
            Architecture::Arm64 => SdkArchitecture::Arm64,
        };
        let environment = Environment::builder()
            .set_variables(Some(env.clone()))
            .build();

        let live = match lambda.get_function().function_name(&name).send().await {
            Ok(found) => found.configuration().cloned(),
            Err(error) if is_missing(&error) => None,
            Err(error) => {
                return Err(describe(&error).context(format!("looking up function {name}")));
            }
        };

        let arn = match live {
            None => {
                let created = lambda
                    .create_function()
                    .function_name(&name)
                    .runtime(Runtime::Providedal2023)
                    .handler("bootstrap")
                    .role(&role_arn)
                    .architectures(architecture.clone())
                    .memory_size(memory)
                    .timeout(timeout)
                    .environment(environment.clone())
                    .code(FunctionCode::builder().zip_file(Blob::new(zip)).build())
                    .send()
                    .await
                    .map_err(|error| {
                        let described =
                            describe(&error).context(format!("creating function {name}"));
                        // A new role takes a few seconds to become usable
                        // by Lambda. AWS reports that with the code it uses
                        // for every invalid parameter, so the wording is
                        // the only way to tell. The engine tries again.
                        if code(&error) == Some("InvalidParameterValueException")
                            && described.message().contains("cannot be assumed")
                        {
                            described.with_kind(spelter::ErrorKind::NotReady)
                        } else {
                            described
                        }
                    })?;
                created.function_arn().map(str::to_string).ok_or_else(|| {
                    Error::msg(format!(
                        "Lambda created function {name} but did not return its ARN"
                    ))
                })?
            }
            Some(live) => {
                settled(&lambda, &name).await?;
                let same_code = live.code_sha256() == Some(artifact.sha256_base64().as_str())
                    && live.architectures() == [architecture.clone()];
                if !same_code {
                    lambda
                        .update_function_code()
                        .function_name(&name)
                        .zip_file(Blob::new(zip))
                        .architectures(architecture.clone())
                        .send()
                        .await
                        .map_err(|error| {
                            describe(&error)
                                .context(format!("uploading the code of function {name}"))
                        })?;
                    settled(&lambda, &name).await?;
                }
                let live_env = live
                    .environment()
                    .and_then(|environment| environment.variables());
                let same_configuration = live.memory_size() == Some(memory)
                    && live.timeout() == Some(timeout)
                    && live.role() == Some(role_arn.as_str())
                    && live_env == Some(&env);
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
                        .map_err(|error| {
                            describe(&error).context(format!("configuring function {name}"))
                        })?;
                }
                live.function_arn().map(str::to_string).ok_or_else(|| {
                    Error::msg(format!("Lambda did not return the ARN of function {name}"))
                })?
            }
        };
        settled(&lambda, &name).await?;
        let url = sync_url(&lambda, &name, props.url).await?;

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
            secrets_parameter: parameter.map(|(name, _)| name),
            name,
        })
    }

    /// Everything is found from the function's identity: the function, its
    /// role and its secrets all go by the one name.
    async fn delete(&self, request: Delete<'_, Function<B>>) -> Result<()> {
        let identity = self.identity().await?;
        let config = self.config().await;
        let iam = aws_sdk_iam::Client::new(config);
        let lambda = aws_sdk_lambda::Client::new(config);
        let ssm = aws_sdk_ssm::Client::new(config);
        let name = &function_name(&request.identity);
        let role = name;

        remove_url(&lambda, name).await?;
        match lambda.delete_function().function_name(name).send().await {
            Ok(_) => {}
            Err(error) if is_missing(&error) => {}
            Err(error) => {
                return Err(describe(&error).context(format!("deleting function {name}")));
            }
        }
        delete_secrets(&ssm, name).await?;

        // A role can only be deleted once nothing is attached to it.
        match sync_policy(&iam, role, &[]).await {
            Ok(()) => {}
            Err(error) if error.kind() == spelter::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match iam
            .detach_role_policy()
            .role_name(role)
            .policy_arn(logging_policy(&identity.partition))
            .send()
            .await
        {
            Ok(_) => {}
            Err(error) if is_missing(&error) => {}
            Err(error) => {
                return Err(describe(&error)
                    .context(format!("detaching the logging policy from role {role}")));
            }
        }
        match iam.delete_role().role_name(role).send().await {
            Ok(_) => Ok(()),
            Err(error) if is_missing(&error) => Ok(()),
            Err(error) => Err(describe(&error).context(format!("deleting role {role}"))),
        }
    }
}
