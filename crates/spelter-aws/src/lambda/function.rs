//! The function resource, its provider and its runtime entry.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use aws_config::{BehaviorVersion, SdkConfig};
use aws_sdk_lambda::primitives::Blob;
use aws_sdk_lambda::types::{
    Architecture as SdkArchitecture, Environment, FunctionCode, FunctionUrlAuthType,
    LastUpdateStatus, Runtime, State,
};
use aws_sdk_ssm::types::ParameterType;
use lambda_http::Request;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use spelter::prelude::*;
use spelter::retry::Retry;
use spelter::{
    Attach, Captured, Connect, Declaration, Delete, Error, FUNCTION_ENV, Has, Hooks, Host,
    LocalBoxFuture, NameOptions, Provider, Reconcile, STAGE_ENV, SecretSource, connect_bindings,
    plan_bindings,
};
use tokio::sync::OnceCell;

use super::build::{self, Build, CodeArtifact};
use crate::aws::{Aws, code, describe, is_missing};
use crate::iam::{Statement, policy_document};

/// The processor architecture a function runs on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Architecture {
    /// 64-bit x86, Lambda's default.
    #[default]
    #[serde(rename = "x86_64")]
    X86_64,
    /// 64-bit ARM (Graviton).
    #[serde(rename = "arm64")]
    Arm64,
}

/// What a binding attaches to a function.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FunctionBinding {
    /// Environment variables the function is started with.
    #[serde(default)]
    pub env: BTreeMap<String, Input<String>>,
    /// Statements added to the policy of the function's role.
    #[serde(default)]
    pub statements: Vec<Statement>,
    /// Secrets the function reads at start. They are kept in an encrypted
    /// parameter only the function's role may read, never in its
    /// environment.
    #[serde(default)]
    pub secrets: BTreeMap<String, Secret<String>>,
    /// The function's built code. Set by the function itself.
    #[serde(default)]
    pub code: Option<CodeArtifact>,
}

/// What a deployed function reports.
#[spelter::attrs]
pub struct FunctionAttrs {
    /// The function's name.
    pub name: String,
    /// The function's ARN.
    pub arn: String,
    /// The name of the role the function runs as.
    pub role_name: String,
    /// The ARN of that role.
    pub role_arn: String,
    /// The function's public URL, if it has one.
    pub url: Option<String>,
    /// The SHA-256 of the deployed code, in hex.
    pub code_sha256: String,
    /// The name of the parameter that holds the function's secrets, if it
    /// has any.
    pub secrets_parameter: Option<String>,
}

/// Names the parameter that holds a function's secrets.
const SECRETS_ENV: &str = "SPELTER_SECRETS";
/// The version of that parameter the function was deployed with.
const SECRETS_VERSION_ENV: &str = "SPELTER_SECRETS_VERSION";

/// What Lambda hands a running function.
pub struct FunctionEnv {
    config: SdkConfig,
    secrets: OnceCell<BTreeMap<String, String>>,
}

impl FunctionEnv {
    async fn load() -> Self {
        FunctionEnv {
            config: aws_config::load_defaults(BehaviorVersion::latest()).await,
            secrets: OnceCell::new(),
        }
    }

    /// The SDK configuration of the running function: its role's
    /// credentials and its region. Build service clients from it.
    pub fn config(&self) -> &SdkConfig {
        &self.config
    }

    /// An environment variable a binding asked for.
    pub fn var(&self, name: &str) -> Result<String> {
        std::env::var(name).map_err(|_| {
            Error::msg(format!(
                "the environment variable {name} is not set; was this function deployed by the program that is running?"
            ))
        })
    }

    /// A secret a binding asked for. The function's secrets are fetched
    /// together, once per cold start.
    pub async fn secret(&self, name: &str) -> Result<Secret<String>> {
        let secrets = self
            .secrets
            .get_or_try_init(|| async {
                let parameter = self.var(SECRETS_ENV)?;
                let found = aws_sdk_ssm::Client::new(&self.config)
                    .get_parameter()
                    .name(&parameter)
                    .with_decryption(true)
                    .send()
                    .await
                    .map_err(|error| describe(&error).context("reading the function's secrets"))?;
                let value = found
                    .parameter()
                    .and_then(|parameter| parameter.value())
                    .unwrap_or("{}");
                let secrets: BTreeMap<String, String> = serde_json::from_str(value)?;
                Ok::<_, Error>(secrets)
            })
            .await?;
        secrets.get(name).cloned().map(Secret::new).ok_or_else(|| {
            Error::msg(format!(
                "the secret {name} was not deployed with this function"
            ))
        })
    }
}

/// A Lambda function as a resource: its props, without its code.
///
/// Programs declare a [`Function`], which carries a handler. This is what
/// that turns into, and the type of the handle `Scope::add` returns.
#[spelter::resource("AWS.Lambda.Function", attrs = FunctionAttrs, provider = Aws, binding = FunctionBinding, hooks = FunctionResource::hooks)]
pub struct FunctionResource {
    /// Memory in MB. Lambda scales CPU with it. Defaults to 256.
    pub memory: Option<u32>,
    /// The longest one invocation may run, in seconds. Defaults to 10.
    pub timeout: Option<u32>,
    /// The processor architecture. Defaults to x86-64.
    pub architecture: Architecture,
    /// Give the function a public HTTPS URL that anyone can call.
    pub url: bool,
    /// Environment variables, besides those its bindings add.
    pub env: BTreeMap<String, Input<String>>,
    #[prop(skip)]
    code: Code,
}

impl Host for FunctionResource {
    type Env = FunctionEnv;
}

type PlanFn = Arc<dyn Fn() -> LocalBoxFuture<Result<Vec<Captured>>> + Send + Sync>;
type RunFn = Arc<dyn Fn() -> LocalBoxFuture<Result<()>> + Send + Sync>;

/// The code a function carries, with the type of its bindings erased.
#[derive(Clone, Default)]
#[doc(hidden)]
pub struct Code {
    plan: Option<PlanFn>,
    run: Option<RunFn>,
}

impl std::fmt::Debug for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.run.is_some() {
            "Code(..)"
        } else {
            "Code(none)"
        })
    }
}

impl FunctionResource {
    fn hooks(&self) -> Hooks {
        let plan = self.code.plan.clone();
        let run = self.code.run.clone();
        Hooks {
            plan: plan.map(|plan| -> spelter::PlanHook { Box::new(move || plan()) }),
            runtime: run.map(|run| -> spelter::RuntimeHook { Box::new(move || run()) }),
        }
    }
}

/// An async function from what a function is given and one input to a
/// result: the shape of every handler.
///
/// It is implemented for `async fn(&B, A) -> T` and for async closures of
/// that shape. `B` is the function's [bindings](spelter::Bindings).
pub trait Handler<'a, B: 'a, A>: Fn(&'a B, A) -> <Self as Handler<'a, B, A>>::Future {
    /// The future one call returns.
    type Future: Future<Output = Self::Reply> + Send + 'a;
    /// What the handler answers with.
    type Reply;
}

impl<'a, B: 'a, A, F, Fut> Handler<'a, B, A> for F
where
    F: Fn(&'a B, A) -> Fut,
    Fut: Future + Send + 'a,
{
    type Future = Fut;
    type Reply = Fut::Output;
}

/// One invocation: the payload and Lambda's context for it.
pub type Event<A> = lambda_runtime::LambdaEvent<A>;

type ServeFn<B> = Arc<dyn Fn(B) -> LocalBoxFuture<Result<()>> + Send + Sync>;

/// The bindings type of a function that has no handler yet. It is not a
/// set of bindings, which is why such a function cannot be declared.
pub struct NoHandler(());

/// A Lambda function whose code is this program.
///
/// `B` is everything its handler is given: a struct of bindings.
///
/// ```ignore
/// #[derive(Bindings)]
/// struct Api {
///     notes: s3::GetObject<Notes>,
/// }
///
/// async fn serve(api: &Api, request: lambda::Request) -> Result<String, lambda::Error> {
///     let key = request.uri().path().trim_start_matches('/');
///     Ok(api.notes.get_string(key).await?.unwrap_or_default())
/// }
///
/// fn api() -> lambda::Function<Api> {
///     lambda::Function::new("Api").url(true).http(serve)
/// }
/// ```
///
/// Everything but the handler has a default: 256 MB, a 10 second timeout,
/// x86-64, no URL. A function without a handler cannot be declared.
pub struct Function<B = NoHandler> {
    resource: FunctionResource,
    build: Build,
    serve: Option<ServeFn<B>>,
}

fn serve_failed(error: lambda_runtime::Error) -> Error {
    Error::msg(format!("the Lambda runtime stopped: {error}"))
}

impl Function<NoHandler> {
    /// A function with this logical ID. Give it a handler with
    /// [`http`](Function::http) or [`events`](Function::events).
    pub fn new(id: impl Into<String>) -> Self {
        Function {
            resource: FunctionResource::new(id),
            build: Build::default(),
            serve: None,
        }
    }
}

impl<B> Function<B> {
    /// Memory in MB. Lambda scales CPU with it. Defaults to 256.
    pub fn memory(mut self, megabytes: u32) -> Self {
        self.resource = self.resource.memory(megabytes);
        self
    }

    /// The longest one invocation may run, in seconds. Defaults to 10.
    pub fn timeout(mut self, seconds: u32) -> Self {
        self.resource = self.resource.timeout(seconds);
        self
    }

    /// Give the function a public HTTPS URL that anyone can call.
    pub fn url(mut self, public: bool) -> Self {
        self.resource = self.resource.url(public);
        self
    }

    /// Run on 64-bit ARM (Graviton).
    pub fn arm64(mut self) -> Self {
        self.resource = self.resource.architecture(Architecture::Arm64);
        self
    }

    /// Set an environment variable. Use a binding for anything a resource
    /// provides, and a [`SecretValue`] for anything sensitive.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<Input<String>>) -> Self {
        self.resource.env.insert(name.into(), value.into());
        self
    }

    /// How to build the function's code, when the default does not fit.
    pub fn build(mut self, build: Build) -> Self {
        self.build = build;
        self
    }

    /// Keep the function in AWS when it leaves the stack.
    pub fn retain(mut self) -> Self {
        self.resource = ResourceExt::retain(self.resource);
        self
    }

    /// Serve HTTP: requests to the function's URL, or from API Gateway or
    /// a load balancer.
    ///
    /// The handler is an async function of the function's bindings and the
    /// request. It returns a response, a string, or JSON.
    pub fn http<B2, F, R, E>(self, handler: F) -> Function<B2>
    where
        B2: Send + Sync + 'static,
        F: for<'a> Handler<'a, B2, Request, Reply = std::result::Result<R, E>>
            + Send
            + Sync
            + 'static,
        R: lambda_http::IntoResponse + 'static,
        E: std::fmt::Debug + Into<lambda_runtime::Diagnostic> + 'static,
    {
        let handler = Arc::new(handler);
        let serve: ServeFn<B2> = Arc::new(move |given: B2| {
            let handler = handler.clone();
            Box::pin(async move {
                let given = Arc::new(given);
                let service = lambda_http::service_fn(move |request: Request| {
                    let (given, handler) = (given.clone(), handler.clone());
                    async move { (*handler)(&given, request).await }
                });
                lambda_http::run(service).await.map_err(serve_failed)
            })
        });
        Function {
            resource: self.resource,
            build: self.build,
            serve: Some(serve),
        }
    }

    /// Serve events: anything that invokes the function with a JSON
    /// payload.
    ///
    /// The handler is an async function of the function's bindings and an
    /// [`Event`], whose payload is deserialized into the type the handler
    /// asks for. What it returns is serialized as the result.
    pub fn events<B2, A, F, R, E>(self, handler: F) -> Function<B2>
    where
        B2: Send + Sync + 'static,
        A: DeserializeOwned + Send + 'static,
        F: for<'a> Handler<'a, B2, Event<A>, Reply = std::result::Result<R, E>>
            + Send
            + Sync
            + 'static,
        R: Serialize + 'static,
        E: std::fmt::Debug + Into<lambda_runtime::Diagnostic> + 'static,
    {
        let handler = Arc::new(handler);
        let serve: ServeFn<B2> = Arc::new(move |given: B2| {
            let handler = handler.clone();
            Box::pin(async move {
                let given = Arc::new(given);
                let service = lambda_runtime::service_fn(move |event: Event<A>| {
                    let (given, handler) = (given.clone(), handler.clone());
                    async move { (*handler)(&given, event).await }
                });
                lambda_runtime::run(service).await.map_err(serve_failed)
            })
        });
        Function {
            resource: self.resource,
            build: self.build,
            serve: Some(serve),
        }
    }
}

impl<B, P> Declaration<P> for Function<B>
where
    B: Bindings<FunctionResource, P> + Send + Sync,
    P: Has<Aws> + Send + Sync + 'static,
{
    type Resource = FunctionResource;

    fn provider(providers: &P) -> Aws {
        providers.get().clone()
    }

    fn into_resource(self, cx: &Scope<P>) -> FunctionResource {
        let mut resource = self.resource;
        let Some(serve) = self.serve else {
            // Unreachable from outside: only `http` and `events` produce a
            // function whose bindings type implements `Bindings`.
            return resource;
        };
        let (at_plan, at_runtime) = (cx.clone(), cx.clone());
        let build = self.build;
        let architecture = resource.architecture;
        let name = resource.id().to_string();
        resource.code = Code {
            plan: Some(Arc::new(move || {
                let (scope, build, name) = (at_plan.clone(), build.clone(), name.clone());
                Box::pin(async move {
                    let mut bindings = plan_bindings::<FunctionResource, P, B>(&scope)?;
                    let artifact = build::build(&build, architecture)
                        .await
                        .with_context(|| format!("building {name}"))?;
                    bindings.push(Captured::capture(&FunctionBinding {
                        code: Some(artifact),
                        ..FunctionBinding::default()
                    })?);
                    Ok(bindings)
                })
            })),
            run: Some(Arc::new(move || {
                let (scope, serve) = (at_runtime.clone(), serve.clone());
                Box::pin(async move {
                    let env = FunctionEnv::load().await;
                    let given: B = connect_bindings::<FunctionResource, P, B>(&scope, &env).await?;
                    serve(given).await
                })
            })),
        };
        resource
    }
}

/// A secret the function reads at start.
///
/// `S` names the secret, declared with [`spelter::secret!`]. Its value is
/// read from the deployer's environment when the stack is planned, and the
/// deploy fails before changing anything if it is missing.
///
/// The value never goes into the function's environment variables, which
/// anyone who can read the function's configuration can see, and never
/// into spelter's state. It is stored in an encrypted Parameter Store
/// parameter that only this function's role may read, and fetched once per
/// cold start.
///
/// ```ignore
/// spelter::secret! {
///     /// The Stripe API key.
///     pub StripeKey = "STRIPE_API_KEY";
/// }
///
/// #[derive(Bindings)]
/// struct Api {
///     stripe: lambda::SecretValue<StripeKey>,
/// }
///
/// // in the handler:
/// let key: &str = api.stripe.expose();
/// ```
pub struct SecretValue<S> {
    value: Secret<String>,
    source: PhantomData<fn() -> S>,
}

impl<S> Deref for SecretValue<S> {
    type Target = Secret<String>;

    fn deref(&self) -> &Secret<String> {
        &self.value
    }
}

impl<S> std::fmt::Debug for SecretValue<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretValue(<redacted>)")
    }
}

impl<S: SecretSource, P> Bindings<FunctionResource, P> for SecretValue<S> {
    fn attach(cx: &Attach<'_, FunctionResource, P>) -> Result<()> {
        cx.attach(FunctionBinding {
            secrets: BTreeMap::from([(S::NAME.to_string(), S::read()?)]),
            ..FunctionBinding::default()
        });
        Ok(())
    }

    async fn connect(cx: &Connect<'_, FunctionResource>) -> Result<Self> {
        Ok(SecretValue {
            value: cx.env().secret(S::NAME).await?,
            source: PhantomData,
        })
    }
}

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

/// Store the function's secrets in its parameter, or remove the parameter
/// if it has none. Returns the parameter's name and version if it exists
/// afterwards. The version changes only when a secret does.
async fn sync_secrets(
    ssm: &aws_sdk_ssm::Client,
    function: &str,
    secrets: &BTreeMap<String, String>,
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

/// What a function's props and bindings add up to.
struct Wiring {
    env: HashMap<String, String>,
    statements: Vec<Statement>,
    secrets: BTreeMap<String, String>,
    code: CodeArtifact,
}

fn wiring(request: &Reconcile<'_, FunctionResource>) -> Result<Wiring> {
    let mut env: HashMap<String, String> = request
        .news
        .env
        .iter()
        .map(|(key, value)| (key.clone(), (**value).clone()))
        .collect();
    let mut statements = Vec::new();
    let mut secrets = BTreeMap::new();
    let mut code = None;
    for binding in request.bindings {
        for (key, value) in &binding.env {
            env.insert(key.clone(), (**value).clone());
        }
        statements.extend(binding.statements.iter().cloned());
        for (name, secret) in &binding.secrets {
            secrets.insert(name.clone(), secret.expose().clone());
        }
        if let Some(artifact) = &binding.code {
            code = Some(artifact.clone());
        }
    }
    // These tell the program, started by Lambda, which function it is.
    env.insert(FUNCTION_ENV.to_string(), request.cx.fqn.to_string());
    env.insert(STAGE_ENV.to_string(), request.cx.stage.to_string());
    let code = code.ok_or_else(|| Error::msg("the function was declared without its code"))?;
    Ok(Wiring {
        env,
        statements,
        secrets,
        code,
    })
}

impl Provider<FunctionResource> for Aws {
    async fn reconcile(&self, request: Reconcile<'_, FunctionResource>) -> Result<FunctionAttrs> {
        let identity = self.identity().await?;
        let config = self.config().await;
        let iam = aws_sdk_iam::Client::new(config);
        let lambda = aws_sdk_lambda::Client::new(config);
        let ssm = aws_sdk_ssm::Client::new(config);
        let name = request
            .cx
            .physical_name_with(&NameOptions::default().max_length(64));
        let mut wiring = wiring(&request)?;

        if wiring.code.size > MAX_DIRECT_UPLOAD {
            return Err(Error::msg(format!(
                "the function's zip is {} MB; Lambda accepts at most 50 MB uploaded directly",
                wiring.code.size / (1024 * 1024)
            )));
        }
        let zip_path = wiring.code.path();
        let zip = tokio::fs::read(&zip_path).await.map_err(|error| {
            Error::msg(format!(
                "the built function is missing from {}: {error}",
                zip_path.display()
            ))
        })?;

        // Secrets go into one encrypted parameter. The function is told
        // its name and allowed to read that parameter and no other. The
        // version is in the environment so that a changed secret starts
        // fresh instances, which read it again.
        let parameter = sync_secrets(&ssm, &name, &wiring.secrets).await?;
        if let Some((parameter, version)) = &parameter {
            wiring
                .env
                .insert(SECRETS_ENV.to_string(), parameter.clone());
            wiring
                .env
                .insert(SECRETS_VERSION_ENV.to_string(), version.to_string());
            wiring.statements.push(Statement::allow(
                ["ssm:GetParameter"],
                [format!(
                    "arn:{}:ssm:{}:{}:parameter{parameter}",
                    identity.partition, identity.region, identity.account_id
                )],
            ));
        }

        // The role and its policy come first: the function cannot be
        // created without a role, and should never run without its
        // permissions.
        let role_arn = ensure_role(&iam, &name, &identity.partition).await?;
        sync_policy(&iam, &name, &wiring.statements).await?;

        let memory = request.news.memory.unwrap_or(256) as i32;
        let timeout = request.news.timeout.unwrap_or(10) as i32;
        let architecture = match request.news.architecture {
            Architecture::X86_64 => SdkArchitecture::X8664,
            Architecture::Arm64 => SdkArchitecture::Arm64,
        };
        let environment = Environment::builder()
            .set_variables(Some(wiring.env.clone()))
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
                // A new role takes a few seconds to become usable by
                // Lambda. Until then, creating the function fails.
                let created = Retry::new()
                    .attempts(12)
                    .run(
                        || {
                            lambda
                                .create_function()
                                .function_name(&name)
                                .runtime(Runtime::Providedal2023)
                                .handler("bootstrap")
                                .role(&role_arn)
                                .architectures(architecture.clone())
                                .memory_size(memory)
                                .timeout(timeout)
                                .environment(environment.clone())
                                .code(
                                    FunctionCode::builder()
                                        .zip_file(Blob::new(zip.clone()))
                                        .build(),
                                )
                                .send()
                        },
                        |error| {
                            code(error) == Some("InvalidParameterValueException")
                                && describe(error).to_string().contains("cannot be assumed")
                        },
                    )
                    .await
                    .map_err(|error| {
                        describe(&error).context(format!("creating function {name}"))
                    })?;
                created.function_arn().map(str::to_string).ok_or_else(|| {
                    Error::msg(format!(
                        "Lambda created function {name} but did not return its ARN"
                    ))
                })?
            }
            Some(live) => {
                settled(&lambda, &name).await?;
                let same_code = live.code_sha256() == Some(wiring.code.sha256_base64().as_str())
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
                    && live_env == Some(&wiring.env);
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
        let url = sync_url(&lambda, &name, request.news.url).await?;

        Ok(FunctionAttrs {
            arn,
            role_name: name.clone(),
            role_arn,
            url,
            code_sha256: wiring.code.sha256,
            secrets_parameter: parameter.map(|(name, _)| name),
            name,
        })
    }

    async fn delete(&self, request: Delete<'_, FunctionResource>) -> Result<()> {
        let identity = self.identity().await?;
        let config = self.config().await;
        let iam = aws_sdk_iam::Client::new(config);
        let lambda = aws_sdk_lambda::Client::new(config);
        let ssm = aws_sdk_ssm::Client::new(config);
        let name = &request.output.name;
        let role = &request.output.role_name;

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
        sync_policy(&iam, role, &[])
            .await
            .or_else(ignore_missing_role)?;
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

/// Removing a policy from a role that is already gone is not a failure.
fn ignore_missing_role(error: Error) -> Result<()> {
    if error.to_string().contains("NoSuchEntity") {
        Ok(())
    } else {
        Err(error)
    }
}
