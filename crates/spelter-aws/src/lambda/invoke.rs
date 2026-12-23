use std::marker::PhantomData;

#[cfg(not(target_arch = "wasm32"))]
use aws_sdk_lambda::Client;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use spelter::{Error, Grant, prelude::*};

use super::{Env, Function, Trigger};
use crate::iam::{Needs, Reaches};
#[cfg(feature = "cloudflare")]
use spelter_cloudflare::worker::Worker;

#[cfg(not(target_arch = "wasm32"))]
mod live;
#[cfg(feature = "cloudflare")]
mod signed;

/// `lambda:InvokeFunction` on `F`, typed by its declaration: for
/// `lambda::Function<PublishDeps, Job, String>`, [`invoke`](Invoke::invoke)
/// takes a `&Job` and returns a `String`. Enable the `invoke` feature on
/// `spelter-aws` in the caller.
///
/// With the `testing` feature, [`Invoke::answering`] calls a handler directly
/// in a native test.
pub struct Invoke<F> {
    target: Target,
    function: PhantomData<fn() -> F>,
}

#[cfg(all(feature = "testing", not(spelter_function)))]
type Answer = std::sync::Arc<
    dyn Fn(
            serde_json::Value,
        ) -> spelter::futures::future::BoxFuture<'static, Result<serde_json::Value>>
        + Send
        + Sync,
>;

type Answered = (Option<String>, Option<Vec<u8>>);

enum Target {
    #[cfg(not(target_arch = "wasm32"))]
    Live { client: Client, arn: String },
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(Answer),
    #[cfg(feature = "cloudflare")]
    Signed {
        client: crate::worker::Client,
        arn: String,
    },
}

fn invoke<H, F, R>(cx: &Scope) -> Result<Grant<H, String>>
where
    H: Reaches,
    F: Declare<Resource = R> + Default + 'static,
    R: spelter::Resource<Attrs = super::FunctionAttrs>,
{
    let target = cx.resolve::<F>();
    let capability = "AWS.Lambda.InvokeFunction";
    let needs = [Needs::new(["lambda:InvokeFunction"], [&target.arn])];
    let grant = H::wired::<F>(capability, "FUNCTION", &target.arn).may("invoke", &target);
    H::reach::<F, _>(cx, capability, &needs, grant)
}

/// Only a function invoked with JSON can be called.
impl<F, B, E, R> Bindings<Function> for Invoke<F>
where
    F: Declare<Resource = Function<B, E, R>> + Default + 'static,
    B: Bindings<Function> + Send + Sync,
    E: Trigger<R> + Serialize,
    R: DeserializeOwned + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
        invoke::<_, F, _>(cx)
    }

    #[cfg(target_arch = "wasm32")]
    async fn connect(_: String, _: &Env) -> Result<Self> {
        Err(super::elsewhere())
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn connect(arn: String, env: &Env) -> Result<Self> {
        Ok(Self {
            target: Target::Live {
                client: Client::new(env.config()),
                arn,
            },
            function: PhantomData,
        })
    }
}

#[cfg(feature = "cloudflare")]
impl<F, B, E, R> Bindings<Worker> for Invoke<F>
where
    F: Declare<Resource = Function<B, E, R>> + Default + 'static,
    B: Bindings<Function> + Send + Sync,
    E: Trigger<R> + Serialize,
    R: DeserializeOwned + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Worker, String>> {
        invoke::<_, F, _>(cx)
    }

    async fn connect(wired: String, env: &spelter_cloudflare::worker::Env) -> Result<Self> {
        let (client, arn) = crate::worker::Client::connect(env, &wired)?;
        Ok(Self {
            target: Target::Signed { client, arn },
            function: PhantomData,
        })
    }
}

#[cfg(test)]
impl<F> Invoke<F> {
    pub(crate) fn through(client: Client, arn: &str) -> Self {
        Self {
            target: Target::Live {
                client,
                arn: arn.to_owned(),
            },
            function: PhantomData,
        }
    }
}

#[cfg(all(feature = "testing", not(spelter_function)))]
impl<F, B, E, R> Invoke<F>
where
    F: Declare<Resource = Function<B, E, R>>,
    E: Trigger<R> + Serialize + DeserializeOwned,
    R: Serialize + DeserializeOwned,
{
    /// For a native test: `Invoke::answering(move |job| publish(&deps, job))`
    /// calls the target's own handler. Events and replies go through JSON and
    /// Lambda's 6 MB limit, and errors arrive as the deployed
    /// [`InvokeError::Handler`] would.
    pub fn answering<A, Fut>(answer: A) -> Self
    where
        A: Fn(E) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<R>> + Send + 'static,
    {
        let answer = std::sync::Arc::new(answer);
        Invoke {
            target: Target::Answering(std::sync::Arc::new(move |event| {
                let answer = answer.clone();
                Box::pin(async move {
                    let event: E = serde_json::from_value(event)?;
                    Ok(serde_json::to_value(answer(event).await?)?)
                })
            })),
            function: PhantomData,
        }
    }
}

#[cfg(not(spelter_function))]
impl<F, B, E, R> crate::DeploymentClient for Invoke<F>
where
    F: Declare<Resource = Function<B, E, R>> + Default + 'static,
    B: Bindings<Function> + Send + Sync,
    E: Trigger<R> + Serialize,
    R: DeserializeOwned + 'static,
{
    type Target = Function<B, E, R>;
    fn wiring(attrs: super::FunctionAttrs) -> String {
        attrs.arn
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Failure {
    error_type: Option<String>,
    error_message: Option<String>,
}

/// Why a call through [`Invoke`] did not return the reply. Only a throttled
/// call is worth repeating as it was.
///
/// It converts into a `spelter::Error` with `?`, with the handler's kind for
/// [`InvokeError::Handler`], `NotReady` for a throttled call, the inner kind
/// for [`InvokeError::Other`], and `Other` otherwise. The kind travels as its
/// [`source`](std::error::Error::source), an [`ErrorKind`](spelter::ErrorKind).
#[derive(Debug)]
#[non_exhaustive]
pub enum InvokeError {
    /// The handler returned an error. `kind` names its
    /// [`ErrorKind`](spelter::ErrorKind) (`NotFound`, `Conflict`, `NotReady`,
    /// `Invalid`), or is [`HANDLER_ERROR`](crate::lambda::HANDLER_ERROR) for
    /// any other. `message` names the function and holds the handler's message.
    Handler { kind: String, message: String },
    /// The function ran past its timeout (`Sandbox.Timedout`).
    TimedOut { message: String },
    /// Concurrency or the request rate is at its limit
    /// (`TooManyRequestsException`). On Lambda, the SDK has already retried.
    Throttled { message: String },
    /// The event is over Lambda's 6 MB synchronous limit
    /// (`RequestTooLargeException`).
    RequestTooLarge { message: String },
    /// The reply is over Lambda's 6 MB synchronous limit
    /// (`Function.ResponseSizeTooLarge`).
    ResponseTooLarge { message: String },
    /// The program did not start or exited before answering (`Runtime.`
    /// errors), or Lambda could not start it, as for a broken package or an
    /// inactive function. `kind` is Lambda's error code.
    CouldNotRun { kind: String, message: String },
    /// Access denied, a missing function, a network failure, or a reply that is
    /// not the declared type.
    Other(Error),
}

impl std::fmt::Display for InvokeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InvokeError::Handler { kind, message } => {
                write!(f, "the handler failed ({kind}): {message}")
            }
            InvokeError::TimedOut { message } => write!(f, "the function timed out: {message}"),
            InvokeError::Throttled { message } => write!(f, "Lambda throttled the call: {message}"),
            InvokeError::RequestTooLarge { message } => {
                write!(f, "the event is larger than Lambda takes: {message}")
            }
            InvokeError::ResponseTooLarge { message } => {
                write!(f, "the reply is larger than Lambda returns: {message}")
            }
            InvokeError::CouldNotRun { kind, message } => {
                write!(f, "Lambda could not run the function ({kind}): {message}")
            }
            InvokeError::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for InvokeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        let kind = match self {
            InvokeError::Handler { kind, .. } => super::trigger::error_kind(kind),
            InvokeError::Throttled { .. } => spelter::ErrorKind::NotReady,
            InvokeError::Other(error) => error.kind(),
            _ => return None,
        };
        kind.as_source()
    }
}

#[cfg(any(feature = "cloudflare", not(target_arch = "wasm32")))]
fn refusal(code: Option<&str>, described: Error) -> InvokeError {
    let message = described.message().to_owned();
    match code {
        Some("TooManyRequestsException") => InvokeError::Throttled { message },
        Some("RequestTooLargeException" | "SerializedRequestEntityTooLargeException") => {
            InvokeError::RequestTooLarge { message }
        }
        Some(code) if cannot_start(code) => InvokeError::CouldNotRun {
            kind: code.to_owned(),
            message,
        },
        _ => InvokeError::Other(described),
    }
}

/// Lambda's error codes for a function it cannot start, from
/// <https://docs.aws.amazon.com/lambda/latest/api/API_Invoke.html>.
fn cannot_start(code: &str) -> bool {
    matches!(
        code,
        "InvalidRuntimeException"
            | "InvalidZipFileException"
            | "ResourceNotReadyException"
            | "InvalidSubnetIDException"
            | "InvalidSecurityGroupIDException"
            | "SubnetIPAddressLimitReachedException"
            | "RuntimeVersionDeletedException"
            | "RuntimeAliasDeletedException"
    ) || [
        "EC2",
        "ENI",
        "EFS",
        "KMS",
        "SnapStart",
        "CodeArtifactUser",
        "S3Files",
    ]
    .iter()
    .any(|prefix| code.starts_with(prefix))
}

impl<F, B, E, R> Invoke<F>
where
    F: Declare<Resource = Function<B, E, R>>,
    E: Trigger<R> + Serialize,
    R: DeserializeOwned,
{
    pub async fn invoke(&self, event: &E) -> Result<R, InvokeError> {
        let (failure, reply): Answered = match self.target {
            #[cfg(not(target_arch = "wasm32"))]
            Target::Live {
                ref client,
                ref arn,
            } => {
                let event = serde_json::to_vec(event).map_err(|e| InvokeError::Other(e.into()))?;
                live::call(client, arn, event).await?
            }
            #[cfg(feature = "cloudflare")]
            Target::Signed {
                ref client,
                ref arn,
            } => {
                let event = serde_json::to_vec(event).map_err(|e| InvokeError::Other(e.into()))?;
                signed::call(client, arn, event).await?
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Target::Answering(ref answer) => {
                use super::testing::url::{REQUEST_LIMIT, RESPONSE_LIMIT};
                let event = serde_json::to_vec(event).map_err(|e| InvokeError::Other(e.into()))?;
                if event.len() > REQUEST_LIMIT {
                    return Err(InvokeError::RequestTooLarge {
                        message: format!(
                            "RequestTooLargeException: Request must be smaller than {REQUEST_LIMIT} bytes for the InvokeFunction operation"
                        ),
                    });
                }
                let event =
                    serde_json::from_slice(&event).map_err(|e| InvokeError::Other(e.into()))?;
                return match answer(event).await {
                    Ok(reply) => {
                        let reply =
                            serde_json::to_vec(&reply).map_err(|e| InvokeError::Other(e.into()))?;
                        if reply.len() > RESPONSE_LIMIT {
                            let body = serde_json::json!({
                                "errorType": "Function.ResponseSizeTooLarge",
                                "errorMessage": format!(
                                    "Response payload size exceeded maximum allowed payload size ({RESPONSE_LIMIT} bytes)."
                                ),
                            });
                            return Err(failed(
                                super::declared_name::<F>(),
                                "Unhandled",
                                body.to_string().as_bytes(),
                            ));
                        }
                        serde_json::from_slice(&reply)
                            .context("reading the Lambda response")
                            .map_err(InvokeError::Other)
                    }
                    Err(error) => {
                        let body = serde_json::to_vec(&super::diagnose(error))
                            .map_err(|e| InvokeError::Other(e.into()))?;
                        Err(failed(super::declared_name::<F>(), "Unhandled", &body))
                    }
                };
            }
        };
        if let Some(kind) = failure {
            let body = reply.unwrap_or_default();
            return Err(failed(super::declared_name::<F>(), &kind, &body));
        }
        let reply = reply.ok_or_else(|| {
            InvokeError::Other(Error::msg("Lambda omitted the invocation response"))
        })?;
        serde_json::from_slice(&reply)
            .context("reading the Lambda response")
            .map_err(InvokeError::Other)
    }
}

fn failed(function: &str, kind: &str, body: &[u8]) -> InvokeError {
    let Failure {
        error_type,
        error_message,
    } = serde_json::from_slice(body).unwrap_or(Failure {
        error_type: None,
        error_message: None,
    });
    let message = format!(
        "{function} failed ({kind}): {}",
        error_message.as_deref().unwrap_or("Lambda gave no message")
    );
    match error_type.as_deref() {
        Some("Sandbox.Timedout") => InvokeError::TimedOut { message },
        Some("Function.ResponseSizeTooLarge") => InvokeError::ResponseTooLarge { message },
        Some(runtime) if runtime.starts_with("Runtime.") => InvokeError::CouldNotRun {
            kind: runtime.to_owned(),
            message,
        },
        other => InvokeError::Handler {
            kind: other.unwrap_or("Unknown").to_owned(),
            message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{InvokeError, failed};

    #[derive(Debug)]
    enum Mine {
        Call(InvokeError),
    }

    impl From<InvokeError> for Mine {
        fn from(error: InvokeError) -> Self {
            Mine::Call(error)
        }
    }

    fn not_found() -> InvokeError {
        let body = serde_json::to_vec(&crate::lambda::diagnose(spelter::Error::not_found(
            "no such job",
        )))
        .unwrap();
        failed("publish", "Unhandled", &body)
    }

    #[test]
    fn an_invoke_error_goes_where_any_error_goes_and_keeps_its_kind() {
        use std::error::Error as _;
        fn boxed() -> Result<(), Box<dyn std::error::Error + Send + Sync + 'static>> {
            Err(not_found())?
        }
        fn mine() -> Result<(), Mine> {
            Err(not_found())?
        }
        fn spelter() -> spelter::Result<()> {
            Err(not_found())?
        }
        let error = boxed().unwrap_err();
        assert!(error.downcast_ref::<InvokeError>().is_some(), "{error}");
        assert!(matches!(
            mine(),
            Err(Mine::Call(InvokeError::Handler { .. }))
        ));
        let error = spelter().unwrap_err();
        assert_eq!(error.kind(), spelter::ErrorKind::NotFound);
        assert_eq!(
            error.to_string(),
            "the handler failed (NotFound): publish failed (Unhandled): no such job"
        );
        assert_eq!(not_found().source().unwrap().to_string(), "not found");
        let throttled = InvokeError::Throttled {
            message: "slow down".into(),
        };
        assert_eq!(
            spelter::Error::from(throttled).kind(),
            spelter::ErrorKind::NotReady
        );
        let other = InvokeError::Other(spelter::Error::conflict("taken").context("calling"));
        let other = spelter::Error::from(other);
        assert_eq!(other.kind(), spelter::ErrorKind::Conflict);
        assert_eq!(other.to_string(), "calling: taken");
        assert!(
            InvokeError::Other(spelter::Error::msg("network down"))
                .source()
                .is_none()
        );
        let timed_out = InvokeError::TimedOut {
            message: "late".into(),
        };
        assert!(timed_out.source().is_none());
        assert_eq!(
            spelter::Error::from(timed_out).kind(),
            spelter::ErrorKind::Other
        );
    }

    #[test]
    fn a_handler_error_reaches_the_caller_with_its_type_and_message() {
        let body = serde_json::to_vec(&crate::lambda::diagnose(spelter::Error::msg(
            "the queue is full",
        )))
        .unwrap();
        let error = failed("publish", "Unhandled", &body);
        assert!(
            matches!(&error, InvokeError::Handler { kind, .. } if kind == "HandlerError"),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the handler failed (HandlerError): publish failed (Unhandled): the queue is full"
        );
        let body = serde_json::to_vec(&crate::lambda::diagnose(spelter::Error::not_found(
            "no such job",
        )))
        .unwrap();
        let error = failed("publish", "Unhandled", &body);
        assert!(matches!(&error, InvokeError::Handler { kind, .. } if kind == "NotFound"));
        assert_eq!(
            spelter::Error::from(error).kind(),
            spelter::ErrorKind::NotFound
        );
        let error = failed("publish", "Unhandled", b"not json");
        assert!(matches!(&error, InvokeError::Handler { kind, .. } if kind == "Unknown"));
        assert!(
            error.to_string().ends_with("Lambda gave no message"),
            "{error}"
        );
    }
}
