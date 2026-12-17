//! Run a function on your own machine.
//!
//! Lambda starts a function's program and feeds it invocations over a
//! local HTTP interface, the [runtime API]. [`LocalLambda`] is a small
//! stand-in for that interface, so a test can start the program exactly
//! as Lambda would and invoke it:
//!
//! ```no_run
//! use spelter_aws::lambda::testing::LocalLambda;
//! use serde_json::json;
//!
//! // Pass env!("CARGO_BIN_EXE_my-app") from the integration test.
//! async fn exercise(binary: &str, bucket: &str) -> spelter::Result<()> {
//!     let local = LocalLambda::start().await?;
//!     let _function = tokio::process::Command::new(binary)
//!         .envs(local.env("Api", "test"))
//!         .envs(local.wiring(&json!({ "notes": bucket })))
//!         .kill_on_drop(true)
//!         .spawn()?;
//!     let response = local.http("GET", "/hello", "").await?;
//!     assert_eq!(response.status, 200);
//!     Ok(())
//! }
//! ```
//!
//! One invocation runs at a time. Responses are buffered. The deadline
//! bounds how long the caller waits, but cannot stop code in another
//! process. The emulator does not enforce the function's IAM role.
//!
//! [runtime API]: https://docs.aws.amazon.com/lambda/latest/dg/runtimes-api.html

mod http;
#[cfg(feature = "sqs")]
mod queue;
mod session;
pub(crate) use session::serve_stack;
pub use session::{FunctionLog, LocalStack, Stream};

/// Connect the bindings `B` from the environment Lambda hands one version
/// of a function, exactly as a cold start of that version does: the plain
/// wiring from the environment, the secret wiring from the parameter
/// version it names, then each field's client. An error is the one that
/// version would fail to start with.
///
/// The emulator does not run Rust functions. A test that must know whether
/// a deployed version would start reads its environment and calls this.
pub async fn cold_start<B>(
    config: &aws_config::SdkConfig,
    environment: &std::collections::HashMap<String, String>,
) -> spelter::Result<B>
where
    B: spelter::Bindings<super::Function>,
{
    let wiring = super::function::wiring(config, |name| environment.get(name).cloned()).await?;
    let wiring = super::function::handler_wiring(wiring);
    spelter::connect::<super::Function, B>(wiring, &super::Env::new(config.clone())).await
}

/// Run deployment tests with the private emulator's placeholder instead of
/// cross-compiling the app. Scoped to this future, including nested plans.
pub async fn with_local_bootstrap<T>(test: impl Future<Output = T>) -> spelter::Result<T> {
    crate::emulator::config().await?;
    let bootstrap = std::env::var_os("SPELTER_DEV_BOOTSTRAP")
        .ok_or_else(|| spelter::Error::invalid("run this test inside dev -- COMMAND"))?;
    Ok(super::compile::LOCAL_BOOTSTRAP
        .scope(bootstrap.into(), test)
        .await)
}

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use spelter::{Error, FUNCTION_ENV, Result, STAGE_ENV};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc, oneshot, watch};

type Reply = std::result::Result<Bytes, Bytes>;

struct Invocation {
    deadline_ms: String,
    payload: Vec<u8>,
    reply: oneshot::Sender<Reply>,
}

struct Active {
    id: String,
    reply: oneshot::Sender<Reply>,
}

struct Shared {
    ready: watch::Sender<Option<std::result::Result<(), String>>>,
    queue: Mutex<mpsc::Receiver<Invocation>>,
    active: Mutex<Option<Active>>,
    next_id: AtomicU64,
    arn: String,
}

/// A stand-in for the Lambda runtime API on a local port.
pub struct LocalLambda {
    address: String,
    timeout: Duration,
    sender: mpsc::Sender<Invocation>,
    shared: Arc<Shared>,
    listener: tokio::task::JoinHandle<()>,
}

impl Drop for LocalLambda {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

/// What a function answered to an HTTP request.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    /// The status code.
    pub status: u16,
    /// The response headers, names in lowercase.
    pub headers: BTreeMap<String, String>,
    /// The body. Binary bodies are decoded from the base64 Lambda uses.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// The body as text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl LocalLambda {
    /// Listen on a free local port.
    pub async fn start() -> Result<LocalLambda> {
        Self::start_with_timeout(Duration::from_secs(30)).await
    }

    /// Set the maximum time a local caller will wait for an invocation.
    pub async fn start_with_timeout(timeout: Duration) -> Result<Self> {
        Self::for_function(
            "arn:aws:lambda:us-east-1:000000000000:function:local".into(),
            timeout,
        )
        .await
    }

    async fn for_function(arn: String, timeout: Duration) -> Result<Self> {
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let address = socket.local_addr()?.to_string();
        let (sender, receiver) = mpsc::channel(1);
        let shared = Arc::new(Shared {
            ready: watch::channel(None).0,
            queue: Mutex::new(receiver),
            active: Mutex::new(None),
            next_id: AtomicU64::new(1),
            arn,
        });
        let router = Router::new()
            .route("/2018-06-01/runtime/invocation/next", get(next))
            .route(
                "/2018-06-01/runtime/invocation/{id}/{outcome}",
                post(complete),
            )
            .route("/2018-06-01/runtime/init/error", post(init_error))
            .layer(DefaultBodyLimit::max(6 * 1024 * 1024))
            .with_state(shared.clone());
        let listener = tokio::spawn(async move {
            let _ = axum::serve(socket, router).await;
        });
        Ok(Self {
            address,
            timeout,
            sender,
            shared,
            listener,
        })
    }

    /// Wait for the first runtime poll or a failed initialization.
    pub async fn ready(&self) -> Result<()> {
        self.shared
            .ready
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .map_err(|_| Error::msg("local Lambda stopped before its first poll"))?
            .as_ref()
            .unwrap()
            .clone()
            .map_err(Error::msg)
    }

    /// What a deploy wires to the function, by field: for
    /// `struct Api { notes: s3::GetObject<Notes> }`, `{"notes": "<bucket>"}`.
    /// A deploy works this out from the function's bindings; a test that
    /// starts the function by hand says it here.
    pub fn wiring(&self, wiring: &Value) -> Vec<(String, String)> {
        vec![(super::function::WIRING_ENV.to_string(), wiring.to_string())]
    }

    /// Where the function finds the part of its wiring that is secret: the
    /// name and version of a Parameter Store SecureString holding it as JSON, by field.
    pub fn secret_wiring(&self, parameter: &str, version: i64) -> Vec<(String, String)> {
        vec![
            (
                super::function::SECRETS_ENV.to_string(),
                parameter.to_string(),
            ),
            (
                super::function::SECRETS_VERSION_ENV.to_string(),
                version.to_string(),
            ),
        ]
    }

    /// The environment Lambda would start the program with, for the
    /// function with this ID in this stage. Add its
    /// [wiring](LocalLambda::wiring), and credentials.
    pub fn env(&self, function: &str, stage: &str) -> Vec<(String, String)> {
        [
            ("AWS_LAMBDA_RUNTIME_API", self.address.as_str()),
            ("AWS_LAMBDA_FUNCTION_NAME", function),
            ("AWS_LAMBDA_FUNCTION_VERSION", "$LATEST"),
            ("AWS_LAMBDA_FUNCTION_MEMORY_SIZE", "256"),
            ("AWS_LAMBDA_LOG_GROUP_NAME", "/aws/lambda/local"),
            ("AWS_LAMBDA_LOG_STREAM_NAME", "local"),
            (FUNCTION_ENV, function),
            (STAGE_ENV, stage),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
    }

    /// Invoke the function with a JSON payload and wait for its result.
    pub async fn invoke(&self, payload: &Value) -> Result<Value> {
        match self.dispatch(serde_json::to_vec(payload)?).await? {
            Ok(body) => Ok(serde_json::from_slice(&body)?),
            Err(body) => Err(Error::msg(format!(
                "the function failed: {}",
                String::from_utf8_lossy(&body)
            ))),
        }
    }

    async fn dispatch(&self, payload: Vec<u8>) -> Result<Reply> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let deadline_ms = now.saturating_add(self.timeout).as_millis().to_string();
        tokio::time::timeout(self.timeout, async {
            self.ready().await?;
            let (reply, answer) = oneshot::channel();
            self.sender
                .send(Invocation {
                    payload,
                    reply,
                    deadline_ms,
                })
                .await
                .map_err(|_| Error::msg("the local Lambda runtime has stopped"))?;
            answer
                .await
                .map_err(|_| Error::msg("the function went away before it answered"))
        })
        .await
        .map_err(|_| {
            Error::not_ready(format!(
                "local Lambda invocation timed out after {:?}",
                self.timeout
            ))
        })?
    }

    /// Send the function an HTTP request, the way its URL would.
    pub async fn http(
        &self,
        method: &str,
        path: &str,
        body: impl AsRef<[u8]>,
    ) -> Result<HttpResponse> {
        self.http_with_headers(method, path, &[], body).await
    }

    /// [`LocalLambda::http`] with request headers.
    pub async fn http_with_headers(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: impl AsRef<[u8]>,
    ) -> Result<HttpResponse> {
        let (raw_path, query) = path.split_once('?').unwrap_or((path, ""));
        let mut request_headers = serde_json::Map::new();
        request_headers.insert(
            "host".to_string(),
            json!("local.lambda-url.us-east-1.on.aws"),
        );
        request_headers.insert("content-type".to_string(), json!("text/plain"));
        for (name, value) in headers {
            request_headers.insert(name.to_lowercase(), json!(value));
        }
        let (body, encoded) = match std::str::from_utf8(body.as_ref()) {
            Ok(text) => (std::borrow::Cow::Borrowed(text), false),
            Err(_) => (
                std::borrow::Cow::Owned(STANDARD.encode(body.as_ref())),
                true,
            ),
        };
        let event = json!({
            "version": "2.0",
            "routeKey": "$default",
            "rawPath": raw_path,
            "rawQueryString": query,
            "headers": request_headers,
            "requestContext": {
                "accountId": "anonymous",
                "apiId": "local",
                "domainName": "local.lambda-url.us-east-1.on.aws",
                "domainPrefix": "local",
                "http": {
                    "method": method,
                    "path": raw_path,
                    "protocol": "HTTP/1.1",
                    "sourceIp": "127.0.0.1",
                    "userAgent": "spelter-local-lambda",
                },
                "requestId": "local",
                "routeKey": "$default",
                "stage": "$default",
                "time": "01/Jan/2026:00:00:00 +0000",
                "timeEpoch": 1767225600000u64,
            },
            "body": body,
            "isBase64Encoded": encoded,
        });
        let result = self.invoke(&event).await?;
        let status = result["statusCode"].as_u64().unwrap_or(200) as u16;
        let headers = result["headers"]
            .as_object()
            .map(|headers| {
                headers
                    .iter()
                    .filter_map(|(name, value)| {
                        Some((name.to_lowercase(), value.as_str()?.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let text = result["body"].as_str().unwrap_or_default();
        let body = if result["isBase64Encoded"].as_bool().unwrap_or(false) {
            STANDARD.decode(text)?
        } else {
            text.as_bytes().to_vec()
        };
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

async fn next(State(shared): State<Arc<Shared>>) -> Response {
    shared.ready.send_if_modified(|result| {
        if result.is_some() {
            return false;
        }
        *result = Some(Ok(()));
        true
    });
    let Ok(mut queue) = shared.queue.try_lock() else {
        return StatusCode::CONFLICT.into_response();
    };
    if shared
        .active
        .lock()
        .await
        .as_ref()
        .is_some_and(|active| !active.reply.is_closed())
    {
        return StatusCode::CONFLICT.into_response();
    }
    while let Some(call) = queue.recv().await {
        if call.reply.is_closed() {
            continue;
        }
        let id = format!("local-{}", shared.next_id.fetch_add(1, Ordering::Relaxed));
        *shared.active.lock().await = Some(Active {
            id: id.clone(),
            reply: call.reply,
        });
        return (
            [
                ("content-type", "application/json"),
                ("lambda-runtime-aws-request-id", id.as_str()),
                ("lambda-runtime-deadline-ms", call.deadline_ms.as_str()),
                ("lambda-runtime-invoked-function-arn", shared.arn.as_str()),
                (
                    "lambda-runtime-trace-id",
                    "Root=1-00000000-000000000000000000000000",
                ),
            ],
            call.payload,
        )
            .into_response();
    }
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

async fn complete(
    State(shared): State<Arc<Shared>>,
    Path((id, outcome)): Path<(String, String)>,
    body: Bytes,
) -> StatusCode {
    let result = match outcome.as_str() {
        "response" => Ok(body),
        "error" => Err(body),
        _ => return StatusCode::NOT_FOUND,
    };
    let Some(active) = shared
        .active
        .lock()
        .await
        .take_if(|pending| pending.id == id)
    else {
        return StatusCode::NOT_FOUND;
    };
    let _ = active.reply.send(result);
    StatusCode::ACCEPTED
}

async fn init_error(State(shared): State<Arc<Shared>>, body: Bytes) -> StatusCode {
    let message = format!(
        "the function could not start: {}",
        String::from_utf8_lossy(&body)
    );
    shared.ready.send_replace(Some(Err(message)));
    StatusCode::ACCEPTED
}
