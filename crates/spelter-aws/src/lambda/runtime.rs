use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::Arc;

use aws_config::{BehaviorVersion, SdkConfig};
pub use lambda_http::{self, Body, Request, RequestExt, Response};
use lambda_runtime::LambdaEvent;
pub use lambda_runtime::{self, Context, Diagnostic};
use serde::Serialize;
use serde::de::DeserializeOwned;
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Bindings, Data, Error, Run};

use super::function::{Function, ServeFn, handler_wiring};
use super::trigger::Respond;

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

fn serve_failed(error: lambda_runtime::Error) -> Error {
    Error::msg(format!("the Lambda runtime stopped: {error}"))
}

pub(super) fn run<B: Bindings<Function>>(serve: ServeFn<B>) -> Run {
    Box::new(move || {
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
    })
}

tokio::task_local! {
    static CONTEXT: Context;
}

pub(super) fn context() -> Option<Context> {
    CONTEXT.try_with(Clone::clone).ok()
}

async fn within<T>(context: Option<Context>, work: impl Future<Output = T>) -> T {
    match context {
        Some(context) => CONTEXT.scope(context, work).await,
        None => work.await,
    }
}

pub(super) fn http<B: Send + Sync + 'static>(
    given: B,
    respond: Respond<B, Request, Response<Body>>,
) -> LocalBoxFuture<'static, Result<()>> {
    Box::pin(async move {
        let given = Arc::new(given);
        let service = lambda_http::service_fn(move |request: Request| {
            let (given, respond) = (given.clone(), respond.clone());
            let context = request.lambda_context_ref().cloned();
            async move { within(context, respond(&given, request)).await }
        });
        lambda_http::run(service).await.map_err(serve_failed)
    })
}

pub(super) fn events<A, B, E, O>(
    given: B,
    decode: fn(A) -> E,
    respond: Respond<B, E, O>,
) -> LocalBoxFuture<'static, Result<()>>
where
    A: DeserializeOwned + Send + 'static,
    B: Send + Sync + 'static,
    E: Send + 'static,
    O: Serialize + Send + 'static,
{
    Box::pin(async move {
        let given = Arc::new(given);
        let service = lambda_runtime::service_fn(move |event: LambdaEvent<A>| {
            let (given, respond) = (given.clone(), respond.clone());
            async move {
                let LambdaEvent { payload, context } = event;
                within(Some(context), respond(&given, decode(payload))).await
            }
        });
        let runtime: LocalBoxFuture<'_, _> = Box::pin(lambda_runtime::run(service));
        runtime.await.map_err(serve_failed)
    })
}
