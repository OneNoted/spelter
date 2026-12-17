//! The function resource, its provider and its runtime entry.

use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;

use aws_config::{BehaviorVersion, SdkConfig};
use lambda_http::Request;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Data, Declaration, Error, Given, Grant, Host, Run, SecretSource};

use super::build::{Build, CodeArtifact};
use crate::aws::{Aws, describe};
use crate::iam::Statement;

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
    /// Memory in MB, timeout in seconds and the selected CPU architecture.
    #[serde(default)]
    pub memory: u32,
    #[serde(default)]
    pub timeout: u32,
    #[serde(default)]
    pub architecture: Architecture,
    /// Detect environment changes without exposing variable values.
    #[serde(default)]
    pub environment_sha256: String,
    /// The name of the parameter that holds the function's secrets, if it
    /// has any.
    pub secrets_parameter: Option<String>,
}

/// Holds what the function's bindings wired, by field, as JSON.
pub(crate) const WIRING_ENV: &str = "SPELTER_WIRING";
/// Names the parameter that holds the wiring that is secret.
pub(crate) const SECRETS_ENV: &str = "SPELTER_SECRETS";
/// A cold start must fetch the version deployed with this function.
pub(crate) const SECRETS_VERSION_ENV: &str = "SPELTER_SECRETS_VERSION";

/// What Lambda hands a running function.
pub struct Env {
    config: SdkConfig,
}

impl Env {
    pub(crate) fn new(config: SdkConfig) -> Self {
        Self { config }
    }

    /// The SDK configuration of the running function: its role's
    /// credentials and its region. Build service clients from it.
    pub fn config(&self) -> &SdkConfig {
        &self.config
    }
}

/// What the deploy wired for the running function, by field: the plain
/// part from its environment, the secret part from its parameter. The
/// function's secrets are fetched together, once per cold start.
async fn wiring(config: &SdkConfig) -> Result<BTreeMap<String, Data>> {
    let variable = std::env::var(WIRING_ENV).map_err(|_| {
        Error::msg(format!(
            "the environment variable {WIRING_ENV} is not set; was this function deployed by the program that is running?"
        ))
    })?;
    let plain: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&variable).with_context(|| format!("reading {WIRING_ENV}"))?;
    let mut wiring: BTreeMap<String, Data> = plain
        .into_iter()
        .map(|(field, value)| (field, Data::from(value)))
        .collect();
    if let Ok(parameter) = std::env::var(SECRETS_ENV) {
        let version = std::env::var(SECRETS_VERSION_ENV)
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                Error::invalid("the deployment did not pin the secret parameter version")
            })?;
        let found = aws_sdk_ssm::Client::new(config)
            .get_parameter()
            .name(format!("{parameter}:{version}"))
            .with_decryption(true)
            .send()
            .await
            .map_err(|error| describe(&error).context("reading the function's secrets"))?;
        let value = found
            .parameter()
            .filter(|p| {
                p.version() == version
                    && p.name() == Some(&parameter)
                    && p.r#type() == Some(&aws_sdk_ssm::types::ParameterType::SecureString)
            })
            .and_then(|p| p.value())
            .ok_or_else(|| {
                Error::invalid("SSM did not return the deployed SecureString version")
            })?;
        let secrets: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(value).map_err(|_| Error::invalid("invalid secret wiring"))?;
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
    /// Memory in MB.
    #[serde(default)]
    pub memory: Option<u32>,
    /// The longest one invocation may run, in seconds.
    #[serde(default)]
    pub timeout: Option<u32>,
    /// The processor architecture.
    #[serde(default)]
    pub architecture: Architecture,
    /// Whether the function has a public HTTPS URL.
    #[serde(default)]
    pub url: bool,
    /// Environment variables set by the program.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The function's built code.
    pub code: CodeArtifact,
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

type ServeFn<B> = Arc<dyn Fn(B) -> LocalBoxFuture<'static, Result<()>> + Send + Sync>;

/// The bindings type of a function that has no handler yet. It is not a
/// set of bindings, which is why such a function cannot be declared.
pub struct NoHandler(());

/// A Lambda function whose code is this program.
///
/// `B` is everything its handler is given: a struct of bindings.
///
/// ```no_run
/// use spelter::prelude::*;
/// use spelter_aws::{lambda, s3};
///
/// declare! { pub Notes: s3::Bucket = s3::Bucket::new("Notes"); }
///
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
    declaration: Declaration,
    build: Build,
    architecture: Architecture,
    serve: Option<ServeFn<B>>,
}

fn serve_failed(error: lambda_runtime::Error) -> Error {
    Error::msg(format!("the Lambda runtime stopped: {error}"))
}

impl Function<NoHandler> {
    /// A function with this ID. Give it a handler with
    /// [`http`](Function::http) or [`events`](Function::events).
    pub fn new(id: impl Into<String>) -> Self {
        Function {
            declaration: Declaration::new(id),
            build: Build::default(),
            architecture: Architecture::default(),
            serve: None,
        }
        .with_code()
    }
}

/// A capability asks a Lambda function's role to allow an IAM statement.
impl Host for Function {
    type Allow = Statement;
    type Env = Env;
}

impl<B> Function<B> {
    /// The function's code is a prop like any other: the hash of what the
    /// program builds. It is worked out when the stack is planned, so the
    /// build runs then.
    #[cfg(not(spelter_function))]
    fn with_code(mut self) -> Self {
        let code = Output::shared(super::compile::Package {
            build: self.build.clone(),
            architecture: self.architecture,
        });
        self.declaration.set::<CodeArtifact>("code", code);
        self
    }

    /// The running function is the built code. It builds nothing.
    #[cfg(spelter_function)]
    fn with_code(self) -> Self {
        self
    }

    fn with_handler<B2>(self, serve: ServeFn<B2>) -> Function<B2> {
        Function {
            declaration: self.declaration,
            build: self.build,
            architecture: self.architecture,
            serve: Some(serve),
        }
    }

    /// Memory in MB. Lambda scales CPU with it. Defaults to 256.
    pub fn memory(mut self, megabytes: impl Into<Input<u32>>) -> Self {
        self.declaration.set("memory", megabytes);
        self
    }

    /// The longest one invocation may run, in seconds. Defaults to 10.
    pub fn timeout(mut self, seconds: impl Into<Input<u32>>) -> Self {
        self.declaration.set("timeout", seconds);
        self
    }

    /// Give the function a public HTTPS URL that anyone can call.
    pub fn url(mut self, public: bool) -> Self {
        self.declaration.set::<bool>("url", public);
        self
    }

    /// Run on 64-bit ARM (Graviton).
    pub fn arm64(mut self) -> Self {
        self.architecture = Architecture::Arm64;
        self.declaration
            .set::<Architecture>("architecture", Architecture::Arm64);
        self.with_code()
    }

    /// Set environment variables. Use a binding for anything a resource
    /// provides, and a [`SecretValue`] for anything sensitive.
    pub fn env<K: Into<String>, V: Into<Input<String>>>(
        mut self,
        variables: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        self.declaration
            .set("env", Input::<BTreeMap<String, String>>::map(variables));
        self
    }

    /// How to build the function's code, when the default does not fit.
    pub fn build(mut self, build: Build) -> Self {
        self.build = build;
        self.with_code()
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
        self.with_handler(Arc::new(move |given: B2| {
            let handler = handler.clone();
            Box::pin(async move {
                let given = Arc::new(given);
                let service = lambda_http::service_fn(move |request: Request| {
                    let (given, handler) = (given.clone(), handler.clone());
                    async move { (*handler)(&given, request).await }
                });
                lambda_http::run(service).await.map_err(serve_failed)
            })
        }))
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
        self.with_handler(Arc::new(move |given: B2| {
            let handler = handler.clone();
            Box::pin(async move {
                let given = Arc::new(given);
                let service = lambda_runtime::service_fn(move |event: Event<A>| {
                    let (given, handler) = (given.clone(), handler.clone());
                    async move { (*handler)(&given, event).await }
                });
                // Keep the runtime and a deeply nested user future out of
                // the enclosing future's layout. Allocate once per service.
                let runtime: LocalBoxFuture<'_, _> = Box::pin(lambda_runtime::run(service));
                runtime.await.map_err(serve_failed)
            })
        }))
    }
}

/// A function with a handler is a resource. What makes it one that runs
/// code is two methods: what its code is given, and how to run it.
impl<B: Bindings<Function> + Send + Sync> Resource for Function<B> {
    const TYPE: &'static str = "AWS.Lambda.Function";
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
        Given::of::<Function, B>(cx)
    }

    fn run(self) -> Option<Run> {
        let serve = self.serve?;
        Some(Box::new(move || {
            Box::pin(async move {
                let env = Env::new(aws_config::load_defaults(BehaviorVersion::latest()).await);
                let wiring = wiring(&env.config).await?;
                let given: B = spelter::connect::<Function, B>(wiring, &env).await?;
                serve(given).await
            })
        }))
    }
}

/// A secret the function reads at start.
///
/// `S` names the secret, declared with [`spelter::secret!`]. Its value is
/// read from the deployer's environment when the stack is deployed, and
/// the deploy fails before changing anything if it is missing.
///
/// The value never goes into the function's environment variables, which
/// anyone who can read the function's configuration can see, and never
/// into spelter's state. It is stored in an encrypted Parameter Store
/// parameter. The role grants read access to that parameter. At each cold
/// start the function reads the version pinned in its configuration.
///
/// ```
/// use spelter::Bindings;
/// use spelter_aws::lambda;
///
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
/// fn key(api: &Api) -> &str {
///     api.stripe.expose()
/// }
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

impl<S: SecretSource> Bindings<Function> for SecretValue<S> {
    /// What is wired is the secret itself. The function's provider keeps
    /// wiring that is secret out of the function's configuration.
    type Wiring = Secret<String>;

    fn grant(_: &Scope) -> Result<Grant<Function, Secret<String>>> {
        Ok(Grant::new(
            "AWS.Lambda.Secret",
            Input::<Secret<String>>::named::<S>(),
        ))
    }

    async fn connect(value: Secret<String>, _: &Env) -> Result<Self> {
        Ok(SecretValue {
            value,
            source: PhantomData,
        })
    }
}
