use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use aws_config::{BehaviorVersion, SdkConfig};
use lambda_http::Request;
use serde::{Deserialize, Serialize};
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{
    Data, Declaration, Error, Given, Grant, Host, Run, SecretSource, SecretValue, Var, Variable,
    interpolate,
};

use super::build::{Build, CodeArtifact};
use super::trigger::{Answer, Respond, Trigger};
use crate::aws::Aws;
use crate::iam::Statement;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Architecture {
    /// Lambda's default.
    #[default]
    #[serde(rename = "x86_64")]
    X86_64,
    /// Graviton.
    #[serde(rename = "arm64")]
    Arm64,
}

#[spelter::attrs]
pub struct FunctionAttrs {
    pub name: String,
    /// The function's `live` alias, which points at the version the last deploy
    /// published. Granting or invoking it reaches only that version.
    pub arn: String,
    pub role_name: String,
    pub role_arn: String,
    /// The alias's public URL, if it has one.
    pub url: Option<String>,
    /// Of the deployed code, in hex.
    pub code_sha256: String,
    /// In MB.
    #[serde(default)]
    pub memory: u32,
    #[serde(default)]
    pub timeout: u32,
    #[serde(default)]
    pub architecture: Architecture,
    /// Shows environment changes without exposing values.
    #[serde(default)]
    pub environment_sha256: String,
    /// The parameter that holds the function's secrets, if any.
    pub secrets_parameter: Option<String>,
    /// The CloudWatch Logs group its logs go to.
    #[serde(default)]
    pub log_group: Option<String>,
}

pub(crate) const WIRING_ENV: &str = "SPELTER_WIRING";
pub(crate) const SECRETS_ENV: &str = "SPELTER_SECRETS";
pub(crate) const SECRETS_VERSION_ENV: &str = "SPELTER_SECRETS_VERSION";

/// What Lambda hands a running function: its role's credentials and its
/// environment.
pub struct Env {
    config: SdkConfig,
    variables: HashMap<String, String>,
}

impl Env {
    pub(crate) fn new(config: SdkConfig, variables: HashMap<String, String>) -> Self {
        Self { config, variables }
    }

    /// The running function's role credentials and region. Build service
    /// clients from it.
    pub fn config(&self) -> &SdkConfig {
        &self.config
    }

    pub fn var(&self, name: &str) -> Option<&str> {
        self.variables.get(name).map(String::as_str)
    }
}

/// A statement in the function's role, or an environment variable it starts
/// with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Allow {
    /// What a [`spelter::Var`] field reads. Public, and permits nothing.
    Variable {
        variable: String,
        value: String,
    },
    Statement(Statement),
}

pub(crate) async fn wiring(
    config: &SdkConfig,
    variable: impl Fn(&str) -> Option<String>,
) -> Result<BTreeMap<String, Data>> {
    let wired = variable(WIRING_ENV).ok_or_else(|| {
        Error::msg(format!(
            "the environment variable {WIRING_ENV} is not set; was this function deployed by the program that is running?"
        ))
    })?;
    let plain: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&wired).with_context(|| format!("reading {WIRING_ENV}"))?;
    let mut wiring: BTreeMap<String, Data> = plain
        .into_iter()
        .map(|(field, value)| (field, Data::from(value)))
        .collect();
    if let Some(parameter) = variable(SECRETS_ENV) {
        let version = variable(SECRETS_VERSION_ENV)
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                Error::invalid("the deployment did not pin the secret parameter version")
            })?;
        let value = super::ssm::get_parameter(config, &parameter, version).await?;
        let secrets: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&value).map_err(|_| Error::invalid("invalid secret wiring"))?;
        for (field, value) in secrets {
            if wiring.contains_key(&field) {
                return Err(Error::invalid(
                    "a binding has both secret and public wiring",
                ));
            }
            wiring.insert(field, Data::Leaf(spelter::Hidden::new(value)));
        }
    }
    Ok(wiring)
}

/// The props of a [`Function`] as its provider reads them.
#[derive(Clone, Debug, Deserialize)]
pub struct FunctionProps {
    /// In MB.
    #[serde(default)]
    pub memory: Option<u32>,
    /// The longest one invocation may run, in seconds.
    #[serde(default)]
    pub timeout: Option<u32>,
    #[serde(default)]
    pub architecture: Architecture,
    /// Whether the function has a public HTTPS URL.
    #[serde(default)]
    pub url: bool,
    /// Set by the program.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub code: CodeArtifact,
    /// A deploy that removes something the old version needs waits out its
    /// whole timeout instead of at most a minute.
    #[serde(default)]
    pub finish_old_invocations: bool,
}

/// The shape of every handler: an async function from what the function is
/// given and one event to an answer.
///
/// Implemented for `async fn(&B, E) -> T` and async closures of that shape. `B`
/// is the function's [bindings](spelter::Bindings).
pub trait Handler<'a, B: 'a, E>: Fn(&'a B, E) -> <Self as Handler<'a, B, E>>::Future {
    type Future: Future<Output = Self::Reply> + Send + 'a;
    type Reply;
}

impl<'a, B: 'a, E, F, Fut> Handler<'a, B, E> for F
where
    F: Fn(&'a B, E) -> Fut,
    Fut: Future + Send + 'a,
{
    type Future = Fut;
    type Reply = Fut::Output;
}

type ServeFn<B> = Arc<dyn Fn(B) -> LocalBoxFuture<'static, Result<()>> + Send + Sync>;

/// The bindings and event of a function with no handler yet. A function cannot
/// be given either, so such a function cannot be declared.
pub struct NoHandler(());

/// The reply of a function nothing invokes directly, such as one started by a
/// URL or a queue.
pub struct NoReply(());

const EVENT_FIELD: &str = "@event";
const HANDLER_FIELD: &str = "@handler";
pub(crate) const LOGS_FIELD: &str = "@logs";
pub(crate) const LOGS: &str = "AWS.Logs.PutLogEvents";

/// A function may write to its own log group and no other. Of the three
/// permissions Lambda lists for sending logs, `logs:CreateLogGroup`,
/// `logs:CreateLogStream` and `logs:PutLogEvents`
/// (<https://docs.aws.amazon.com/lambda/latest/dg/monitoring-cloudwatchlogs.html>),
/// its role gets the last two, on the group's streams: the group is made
/// before the function.
fn logs(cx: &Scope, id: &str) -> Result<Given> {
    let group = cx.reference::<crate::logs::Group>(&format!("{id}Logs"));
    let streams = interpolate!("{}:*", group.arn);
    let grant = Grant::<Function, String>::new(LOGS, &group.name)
        .may("write logs to", &group)
        .allow(Statement::allow(
            ["logs:CreateLogStream", "logs:PutLogEvents"],
            [streams],
        ));
    Given::grant(cx, grant)?.nest(LOGS_FIELD)
}

/// A Lambda function whose code is this program.
///
/// `B` is everything its handler is given: a struct of bindings. `E` is
/// the event its handler takes, and the event chooses what starts it:
///
/// - [`Request`](crate::lambda::Request): HTTP. Give it a public URL with
///   [`url`](Function::url).
/// - [`sqs::Batch<Q>`](crate::sqs::Batch): messages from the queue `Q`. The
///   function may poll and delete from `Q`, and its event source mapping is
///   declared with it.
/// - Anything else that deserializes: the function is invoked with it as
///   JSON. `R` is what it returns, and
///   [`lambda::Invoke`](crate::lambda) uses both to call it with types.
///
/// ```no_run
/// use spelter::prelude::*;
/// use spelter_aws::{lambda, s3};
///
/// declare! {
///     pub Notes: s3::Bucket = s3::Bucket::new("Notes");
///     pub Read: lambda::Function<ReadDeps, String, Option<String>> =
///         lambda::Function::new("Read").handler(read);
/// }
///
/// #[derive(Bindings)]
/// pub struct ReadDeps {
///     notes: s3::GetObject<Notes>,
/// }
///
/// async fn read(deps: &ReadDeps, name: String) -> Result<Option<String>> {
///     Ok(deps.notes.get_string(&name).await?)
/// }
///
/// async fn serve(deps: &ReadDeps, request: lambda::Request) -> Result<String> {
///     let name = request.uri().path().trim_start_matches('/');
///     Ok(deps.notes.get_string(name).await?.unwrap_or_default())
/// }
///
/// async fn stack(cx: Scope) -> Result<Outputs> {
///     cx.add(Read);
///     let api = cx.add(lambda::Function::new("Api").handler(serve).url(true));
///     Ok(outputs! { url: api.url })
/// }
/// ```
///
/// Everything but the handler has a default: 256 MB, a 10 second timeout,
/// x86-64, no URL. A function without a handler cannot be declared.
pub struct Function<B = NoHandler, E = NoHandler, R = NoReply>
where
    E: Trigger<R>,
{
    pub(crate) declaration: Declaration,
    build: Build,
    architecture: Architecture,
    serve: Option<ServeFn<B>>,
    options: E::Options,
    log_retention: Option<Input<u32>>,
    env_names: Vec<String>,
    event: PhantomData<fn(E) -> R>,
}

pub(super) fn serve_failed(error: lambda_runtime::Error) -> Error {
    Error::msg(format!("the Lambda runtime stopped: {error}"))
}

impl Function {
    /// Give it code with [`handler`](Function::handler).
    pub fn new(id: impl Into<String>) -> Self {
        Function {
            declaration: Declaration::new(id),
            build: Build::default(),
            architecture: Architecture::default(),
            serve: None,
            options: (),
            log_retention: None,
            env_names: Vec::new(),
            event: PhantomData,
        }
        .with_code()
    }

    /// A plain `async fn` taking what the function is given and the event.
    ///
    /// The event chooses the trigger ([`Trigger`]) and what the handler may
    /// return ([`Answer`]). Call [`lambda::context`](crate::lambda::context)
    /// inside it for the request ID and deadline.
    pub fn handler<B, E, R, F, O>(self, handler: F) -> Function<B, E, R>
    where
        B: Send + Sync + 'static,
        E: Trigger<R>,
        F: for<'a> Handler<'a, B, E, Reply = O> + Send + Sync + 'static,
        O: Answer<E, R>,
    {
        let handler = Arc::new(handler);
        let respond: Respond<B, E, E::Out> = Arc::new(move |given: &B, event: E| {
            let handler = handler.clone();
            Box::pin(async move { (*handler)(given, event).await.answer().await })
        });
        Function {
            declaration: self.declaration,
            build: self.build,
            architecture: self.architecture,
            serve: Some(Arc::new(move |given: B| E::serve(given, respond.clone()))),
            options: E::Options::default(),
            log_retention: self.log_retention,
            env_names: self.env_names,
            event: PhantomData,
        }
    }
}

/// A capability asks for an IAM statement on the function's role or an
/// environment variable.
impl Host for Function {
    type Allow = Allow;
    type Env = Env;
}

impl<B, E: Trigger<R>, R> Function<B, E, R> {
    /// The trigger's [`Options`](Trigger::Options) for how the event reaches
    /// the function. Triggers in other crates add methods for it with an
    /// extension trait on `Function<B, E>`.
    pub fn options_mut(&mut self) -> &mut E::Options {
        &mut self.options
    }

    #[cfg(not(spelter_function))]
    fn with_code(mut self) -> Self {
        let code = Output::shared(super::compile::Package {
            build: self.build.clone(),
            architecture: self.architecture,
        });
        self.declaration.set::<CodeArtifact>("code", code);
        self
    }

    #[cfg(spelter_function)]
    fn with_code(self) -> Self {
        self
    }

    /// In MB. Lambda scales CPU with it. Defaults to 256.
    pub fn memory(mut self, megabytes: impl Into<Input<u32>>) -> Self {
        self.declaration.set("memory", megabytes);
        self
    }

    /// In seconds, from 1 through 1,800. Defaults to 10.
    pub fn timeout(mut self, seconds: impl Into<Input<u32>>) -> Self {
        self.declaration.set("timeout", seconds);
        self
    }

    /// Wait out the old version's whole timeout, up to 30 minutes, before
    /// removing anything it needs.
    ///
    /// Invocations already running finish on the old version. Permissions,
    /// secrets or the version itself that the new version drops are removed
    /// after the old timeout, but by default after at most a minute. A longer
    /// invocation may lose them: AWS does not document what deleting a version
    /// does to a running invocation. A plan says when this can happen.
    pub fn let_old_invocations_finish(mut self) -> Self {
        self.declaration.set::<bool>("finish_old_invocations", true);
        self
    }

    /// Keep log events this many days: one of 1, 3, 5, 7, 14, 30, 60, 90, 120,
    /// 150, 180, 365, 400, 545, 731, 1096, 1827, 2192, 2557, 2922, 3288 or
    /// 3653. Without it they are kept for ever.
    ///
    /// The log group is declared with the function, with the function's ID
    /// followed by `Logs` (see [`logs::Group`](crate::logs::Group)), and goes
    /// with its history when the function goes.
    pub fn log_retention(mut self, days: impl Into<Input<u32>>) -> Self {
        self.log_retention = Some(days.into());
        self
    }

    /// Run on Graviton.
    pub fn arm64(mut self) -> Self {
        self.architecture = Architecture::Arm64;
        self.declaration
            .set::<Architecture>("architecture", Architecture::Arm64);
        self.with_code()
    }

    /// Environment variables for libraries that read their own, such as
    /// `RUST_LOG`.
    ///
    /// For values your code reads, declare [`spelter::vars!`] and read a
    /// [`spelter::Var`] field instead. Secrets cannot be environment variables.
    /// Use a [`spelter::SecretValue`].
    pub fn env<K: Into<String>, V: EnvValue>(
        mut self,
        variables: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let variables: Vec<(String, Input<String>)> = variables
            .into_iter()
            .map(|(name, value)| (name.into(), value.into_input()))
            .collect();
        self.env_names = variables.iter().map(|(name, _)| name.clone()).collect();
        self.declaration
            .set("env", Input::<BTreeMap<String, String>>::map(variables));
        self
    }

    /// When the default build does not fit.
    pub fn build(mut self, build: Build) -> Self {
        self.build = build;
        self.with_code()
    }
}

/// Text, or an output that is not a secret.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be an environment variable",
    label = "not text that an environment variable can hold",
    note = "anyone who can read the function's configuration can read its environment, so a secret, or text built from one, cannot be in it",
    note = "give a secret to the code with a `spelter::SecretValue<S>` field in its bindings"
)]
pub trait EnvValue {
    #[doc(hidden)]
    fn into_input(self) -> Input<String>;
}

macro_rules! variables {
    ($($text:ty),*) => {$(
        impl EnvValue for $text {
            fn into_input(self) -> Input<String> {
                self.into()
            }
        }
    )*};
}

variables!(
    &str,
    String,
    &String,
    Output<String>,
    &Output<String>,
    Input<String>
);

impl<B> Function<B, Request> {
    /// A public HTTPS URL anyone can call. Only for a handler that takes a
    /// [`Request`].
    pub fn url(mut self, public: bool) -> Self {
        self.declaration.set::<bool>("url", public);
        self
    }
}

pub(crate) const TYPE: &str = "AWS.Lambda.Function";

impl<B, E, R> Resource for Function<B, E, R>
where
    B: Bindings<Function> + Send + Sync,
    E: Trigger<R>,
    R: 'static,
{
    const TYPE: &'static str = TYPE;
    const ORIGIN: &'static str = env!("CARGO_PKG_NAME");
    type Props = FunctionProps;
    type Secrets = ();
    type Attrs = FunctionAttrs;
    type Provider = Aws;

    fn declaration(&self) -> &Declaration {
        &self.declaration
    }

    fn declaration_mut(&mut self) -> &mut Declaration {
        &mut self.declaration
    }

    fn secrets(_: Data) -> Result<()> {
        Ok(())
    }

    fn given(&self, cx: &Scope) -> Result<Given> {
        let handler = Given::of::<Function, B>(cx)?;
        let handler = if handler.is_single() {
            handler.nest(HANDLER_FIELD)?
        } else {
            handler
        };
        let mut given = handler.join(logs(cx, self.declaration.id())?)?;
        let trigger = E::grant(cx)?;
        if !trigger.is_empty() {
            given = given.join(trigger.nest(EVENT_FIELD)?)?;
        }
        check_environment(&given.known_allow(), &self.env_names)?;
        Ok(given)
    }

    fn companions(&self, cx: &Scope, this: &Handle<Self>) {
        E::companions(cx, this, &self.options);
        let id = this.id().rsplit('/').next().unwrap_or_default();
        let mut group = crate::logs::Group::new(format!("{id}Logs"));
        if let Some(days) = &self.log_retention {
            group = group.retention(days.clone());
        }
        cx.add(group);
    }

    fn run(self) -> Option<Run> {
        let serve = self.serve?;
        Some(Box::new(move || {
            Box::pin(async move {
                let env = Env::new(
                    aws_config::load_defaults(BehaviorVersion::latest()).await,
                    std::env::vars().collect(),
                );
                let wiring =
                    handler_wiring(wiring(&env.config, |name| std::env::var(name).ok()).await?);
                let given: B = spelter::connect::<Function, B>(wiring, &env).await?;
                serve(given).await
            })
        }))
    }
}

pub(crate) fn handler_wiring(mut wiring: BTreeMap<String, Data>) -> BTreeMap<String, Data> {
    wiring.retain(|path, _| path == HANDLER_FIELD || !path.starts_with('@'));
    if let Some(single) = wiring.remove(HANDLER_FIELD) {
        wiring.insert(String::new(), single);
    }
    wiring
}

const ENVIRONMENT_VARIABLES: &str =
    "https://docs.aws.amazon.com/lambda/latest/dg/configuration-envvars.html";

/// The names Lambda reserves, which a function's configuration cannot set:
/// "Reserved environment variables" in
/// <https://docs.aws.amazon.com/lambda/latest/dg/configuration-envvars.html#configuration-envvars-runtime>.
/// AWS reserves these names, not the prefixes they share: it lists
/// `AWS_XRAY_DAEMON_ADDRESS`, for one, among those a function may set.
const LAMBDA_RESERVED: [&str; 21] = [
    "_HANDLER",
    "_X_AMZN_TRACE_ID",
    "AWS_DEFAULT_REGION",
    "AWS_REGION",
    "AWS_EXECUTION_ENV",
    "AWS_LAMBDA_FUNCTION_NAME",
    "AWS_LAMBDA_FUNCTION_MEMORY_SIZE",
    "AWS_LAMBDA_FUNCTION_VERSION",
    "AWS_LAMBDA_INITIALIZATION_TYPE",
    "AWS_LAMBDA_LOG_GROUP_NAME",
    "AWS_LAMBDA_LOG_STREAM_NAME",
    "AWS_ACCESS_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_LAMBDA_RUNTIME_API",
    "LAMBDA_TASK_ROOT",
    "LAMBDA_RUNTIME_DIR",
    "AWS_LAMBDA_MAX_CONCURRENCY",
    "AWS_LAMBDA_METADATA_API",
    "AWS_LAMBDA_METADATA_TOKEN",
];

const RUNTIME: &[&str] = &[
    // https://docs.aws.amazon.com/lambda/latest/dg/configuration-envvars.html#configuration-envvars-runtime
    "LANG",
    "PATH",
    "NODE_PATH",
    "NODE_OPTIONS",
    "PYTHONPATH",
    "GEM_PATH",
    "TZ",
    "AWS_XRAY_CONTEXT_MISSING",
    "AWS_XRAY_DAEMON_ADDRESS",
    "AWS_LAMBDA_DOTNET_PREJIT",
    // https://docs.rs/lambda_runtime_api_client/1.1.1/src/lambda_runtime_api_client/tracing.rs.html
    "AWS_LAMBDA_LOG_LEVEL",
    "AWS_LAMBDA_LOG_FORMAT",
    // https://docs.rs/crate/lambda_http/1.3.2/source/src/request.rs#408
    "AWS_LAMBDA_HTTP_IGNORE_STAGE_IN_PATH",
    // https://docs.rs/crate/aws-config/1.14.0/source/src/cache_file_permissions.rs#12
    "AWS_RESTRICT_FILE_PERMISSIONS",
    // https://docs.aws.amazon.com/sdkref/latest/guide/settings-reference.html
    "AWS_ACCOUNT_ID",
    "AWS_ACCOUNT_ID_ENDPOINT_MODE",
    "AWS_AUTH_SCHEME_PREFERENCE",
    "AWS_CA_BUNDLE",
    "AWS_CONFIG_FILE",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_DEFAULTS_MODE",
    "AWS_DISABLE_CLOCK_SKEW_CORRECTION",
    "AWS_DISABLE_REQUEST_COMPRESSION",
    "AWS_EC2_METADATA_DISABLED",
    "AWS_EC2_METADATA_SERVICE_ENDPOINT",
    "AWS_EC2_METADATA_SERVICE_ENDPOINT_MODE",
    "AWS_IGNORE_CONFIGURED_ENDPOINT_URLS",
    "AWS_LOGIN_CACHE_DIRECTORY",
    "AWS_MAX_ATTEMPTS",
    "AWS_PROFILE",
    "AWS_REQUEST_CHECKSUM_CALCULATION",
    "AWS_REQUEST_MIN_COMPRESSION_SIZE_BYTES",
    "AWS_RESPONSE_CHECKSUM_VALIDATION",
    "AWS_RETRY_MODE",
    "AWS_ROLE_ARN",
    "AWS_ROLE_SESSION_NAME",
    "AWS_S3_DISABLE_EXPRESS_SESSION_AUTH",
    "AWS_SDK_UA_APP_ID",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_SIGV4A_SIGNING_REGION_SET",
    "AWS_USE_DUALSTACK_ENDPOINT",
    "AWS_USE_FIPS_ENDPOINT",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    // https://docs.aws.amazon.com/sdkref/latest/guide/feature-ss-endpoints.html
    "AWS_ENDPOINT_URL",
    "AWS_ENDPOINT_URL_S3",
    "AWS_ENDPOINT_URL_SQS",
    "AWS_ENDPOINT_URL_LAMBDA",
    "AWS_ENDPOINT_URL_SSM",
    "AWS_ENDPOINT_URL_STS",
    "AWS_ENDPOINT_URL_SSO",
    "AWS_ENDPOINT_URL_SSO_OIDC",
    // https://man7.org/linux/man-pages/man8/ld.so.8.html
    "LD_LIBRARY_PATH",
    "LD_PRELOAD",
    "LD_AUDIT",
    "LD_BIND_NOW",
    "LD_BIND_NOT",
    "LD_DEBUG",
    "LD_DEBUG_OUTPUT",
    "LD_DYNAMIC_WEAK",
    "LD_HWCAP_MASK",
    "LD_ORIGIN_PATH",
    "LD_PROFILE",
    "LD_PROFILE_OUTPUT",
    "LD_SHOW_AUXV",
    "LD_TRACE_LOADED_OBJECTS",
    "LD_VERBOSE",
    "LD_WARN",
    // https://doc.rust-lang.org/std/backtrace/index.html
    "RUST_BACKTRACE",
    "RUST_LIB_BACKTRACE",
    // https://doc.rust-lang.org/std/thread/index.html#stack-size
    "RUST_MIN_STACK",
    // https://docs.rs/crate/lambda_runtime_api_client/1.1.1/source/src/tracing.rs#65
    "RUST_LOG",
    // https://docs.rs/crate/rustls-native-certs/0.8.5/source/src/lib.rs#201
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    // https://docs.rs/crate/aws-smithy-http-client/1.6.0/source/src/client/proxy.rs#448
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    // https://sourceware.org/glibc/manual/latest/html_node/Tunables.html
    "GLIBC_TUNABLES",
    // https://sourceware.org/glibc/manual/latest/html_node/Memory-Allocation-Tunables.html
    "MALLOC_ARENA_MAX",
    "MALLOC_ARENA_TEST",
    "MALLOC_CHECK_",
    "MALLOC_MMAP_MAX_",
    "MALLOC_MMAP_THRESHOLD_",
    "MALLOC_PERTURB_",
    "MALLOC_TOP_PAD_",
    "MALLOC_TRIM_THRESHOLD_",
    // https://docs.rs/tokio/latest/tokio/runtime/struct.Builder.html#method.worker_threads
    "TOKIO_WORKER_THREADS",
    // https://doc.rust-lang.org/std/env/fn.home_dir.html
    "HOME",
];

fn not_for_a_function(name: &str) -> Option<String> {
    if name.starts_with("SPELTER_") {
        return Some("names that start with SPELTER_ are Spelter's".to_owned());
    }
    if LAMBDA_RESERVED.contains(&name) {
        return Some(format!(
            "Lambda reserves {name} and sets it itself ({ENVIRONMENT_VARIABLES}#configuration-envvars-runtime)"
        ));
    }
    let mut chars = name.chars();
    let shaped = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && name.len() >= 2
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    (!shaped).then(|| {
        format!(
            "Lambda takes a name that starts with a letter and holds only letters, digits and underscores, at least two characters ({ENVIRONMENT_VARIABLES})"
        )
    })
}

fn not_for_a_variable(name: &str) -> Option<String> {
    if let Some(why) = not_for_a_function(name) {
        return Some(format!("{why}. Rename the variable"));
    }
    RUNTIME.contains(&name).then(|| {
        format!("{name} configures the runtime. Rename the variable or set it explicitly with Function::env")
    })
}

fn check_environment(
    allow: &BTreeMap<String, Vec<serde_json::Value>>,
    env: &[String],
) -> Result<()> {
    for name in env {
        if let Some(why) = not_for_a_function(name) {
            return Err(Error::invalid(format!(
                "Function::env sets {name}, and {why}; rename it"
            )));
        }
    }
    let mut variables: BTreeMap<&str, &serde_json::Value> = BTreeMap::new();
    for statement in allow.values().flatten() {
        let Some(name) = statement.get("variable").and_then(|v| v.as_str()) else {
            continue;
        };
        let value = &statement["value"];
        if env.iter().any(|set| set == name) {
            return Err(Error::invalid(format!(
                "the environment variable {name} is set by Function::env and is a declared variable; keep one"
            )));
        }
        if let Some(known) = variables.insert(name, value)
            && known != value
            && !known.is_null()
            && !value.is_null()
        {
            return Err(Error::invalid(format!(
                "two fields set the environment variable {name} to different values; rename one of the declarations"
            )));
        }
    }
    Ok(())
}

/// An environment variable named after the declaration. The plan shows its
/// text.
impl<V: Variable> Bindings<Function> for Var<V> {
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
        let name = Var::<V>::name();
        if let Some(why) = not_for_a_variable(&name) {
            return Err(Error::invalid(format!(
                "the variable {} is the environment variable {name}, and {why}",
                V::NAME
            )));
        }
        let allow = Input::fields([
            ("variable", Input::from(name.clone()).erase()),
            ("value", Input::from(Var::<V>::text(cx.info())?).erase()),
        ]);
        Ok(Grant::new("AWS.Lambda.Variable", name).allow(allow))
    }

    async fn connect(name: String, env: &Env) -> Result<Self> {
        let text = env.var(&name).ok_or_else(|| {
            Error::invalid(format!(
                "the environment variable {name} is not set; was this function deployed by the program that is running?"
            ))
        })?;
        Var::parse(text)
    }
}

/// The value is stored in an encrypted Parameter Store parameter, never in the
/// function's environment variables or Spelter's state. The role may read that
/// parameter, and each cold start reads the version pinned in the function's
/// configuration.
impl<S: SecretSource> Bindings<Function> for SecretValue<S> {
    type Wiring = Secret<String>;

    fn grant(_: &Scope) -> Result<Grant<Function, Secret<String>>> {
        Ok(Grant::new(
            "AWS.Lambda.Secret",
            Input::<Secret<String>>::named::<S>(),
        ))
    }

    async fn connect(value: Secret<String>, _: &Env) -> Result<Self> {
        Ok(SecretValue::from_secret(value))
    }
}

#[cfg(test)]
mod environment_tests {
    use super::*;

    #[test]
    fn lambda_reserves_each_of_its_runtime_names() {
        for name in [
            "_HANDLER",
            "_X_AMZN_TRACE_ID",
            "AWS_DEFAULT_REGION",
            "AWS_REGION",
            "AWS_EXECUTION_ENV",
            "AWS_LAMBDA_FUNCTION_NAME",
            "AWS_LAMBDA_FUNCTION_MEMORY_SIZE",
            "AWS_LAMBDA_FUNCTION_VERSION",
            "AWS_LAMBDA_INITIALIZATION_TYPE",
            "AWS_LAMBDA_LOG_GROUP_NAME",
            "AWS_LAMBDA_LOG_STREAM_NAME",
            "AWS_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_LAMBDA_RUNTIME_API",
            "LAMBDA_TASK_ROOT",
            "LAMBDA_RUNTIME_DIR",
            "AWS_LAMBDA_MAX_CONCURRENCY",
            "AWS_LAMBDA_METADATA_API",
            "AWS_LAMBDA_METADATA_TOKEN",
        ] {
            assert!(
                not_for_a_function(name)
                    .unwrap()
                    .contains("Lambda reserves"),
                "{name}"
            );
        }
    }

    #[test]
    fn a_lambda_name_needs_two_characters() {
        assert!(not_for_a_function("A").is_some());
        assert!(not_for_a_function("AB").is_none());
    }

    #[test]
    fn declared_variables_cannot_change_runtime_settings() {
        for name in RUNTIME.iter().copied().chain([
            "TOKIO_WORKER_THREADS",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
            "GLIBC_TUNABLES",
            "MALLOC_ARENA_MAX",
            "MALLOC_ARENA_TEST",
            "MALLOC_CHECK_",
            "MALLOC_MMAP_MAX_",
            "MALLOC_MMAP_THRESHOLD_",
            "MALLOC_PERTURB_",
            "MALLOC_TOP_PAD_",
            "MALLOC_TRIM_THRESHOLD_",
        ]) {
            assert!(not_for_a_variable(name).is_some(), "{name}");
        }
    }

    #[test]
    fn runtime_prefixes_do_not_claim_every_name_is_read() {
        for name in [
            "AWS_REGION_HINT",
            "RUST_COLOUR",
            "LD_LABEL",
            "RUST_LOG_STYLE",
            "MALLOC_LABEL",
        ] {
            assert_eq!(not_for_a_variable(name), None);
        }
        for name in [
            "AWS_ENDPOINT_URL_S3",
            "AWS_LAMBDA_LOG_LEVEL",
            "AWS_LAMBDA_LOG_FORMAT",
            "AWS_LAMBDA_HTTP_IGNORE_STAGE_IN_PATH",
            "AWS_RESTRICT_FILE_PERMISSIONS",
            "LD_LIBRARY_PATH",
            "RUST_MIN_STACK",
            "RUST_LIB_BACKTRACE",
        ] {
            assert!(not_for_a_variable(name).unwrap().contains("Function::env"));
        }
    }
}
