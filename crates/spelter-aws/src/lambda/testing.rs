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
//! Each process is one execution environment and runs one invocation at a
//! time. When all are busy, [`LocalLambda::more_environments`] asks for
//! another, as Lambda would start one; `dev` starts it. Responses are
//! buffered. The deadline bounds how long the caller waits, but cannot stop
//! code in another process. The emulator does not enforce the function's
//! IAM role.
//!
//! [runtime API]: https://docs.aws.amazon.com/lambda/latest/dg/runtimes-api.html

mod http;
#[cfg(feature = "sqs")]
mod queue;
mod session;
pub(crate) mod url;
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
    spelter::connect::<super::Function, B>(
        wiring,
        &super::Env::new(config.clone(), environment.clone()),
    )
    .await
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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use spelter::{Error, FUNCTION_ENV, Result, STAGE_ENV};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc, oneshot, watch};

type Reply = std::result::Result<Bytes, Bytes>;

/// The most execution environments `dev` starts for one function. More
/// invocations at once than this wait for one to be free; Lambda would
/// start more, up to the account's concurrency.
const ENVIRONMENTS: usize = 10;

struct Invocation {
    id: String,
    deadline_ms: String,
    payload: Vec<u8>,
    reply: oneshot::Sender<Reply>,
}

struct Shared {
    ready: watch::Sender<Option<std::result::Result<(), String>>>,
    queue: Mutex<mpsc::Receiver<Invocation>>,
    /// Invocations environments have taken and not answered.
    active: std::sync::Mutex<Taken>,
    next_id: AtomicU64,
    arn: String,
    /// Environments started or asked for.
    environments: AtomicUsize,
    more: mpsc::UnboundedSender<()>,
}

/// Invocations environments have taken and not answered, by request ID.
#[derive(Default)]
struct Taken {
    /// Those whose callers still wait.
    waiting: HashMap<String, oneshot::Sender<Reply>>,
    /// Those whose callers gave up at the deadline. Each holds an
    /// environment until it answers, which it may never do, so only as
    /// many are kept as there can be environments: an older one belongs to
    /// an environment that has stopped.
    abandoned: VecDeque<String>,
}

impl Taken {
    /// Environments that are running an invocation.
    fn busy(&self) -> usize {
        self.waiting.len() + self.abandoned.len()
    }

    /// The caller of `id` gave up waiting.
    fn abandon(&mut self, id: &str) {
        if self.waiting.remove(id).is_some() {
            self.abandoned.push_back(id.to_owned());
            if self.abandoned.len() > ENVIRONMENTS {
                self.abandoned.pop_front();
            }
        }
    }
}

/// A stand-in for the Lambda runtime API on a local port.
pub struct LocalLambda {
    address: String,
    timeout: Duration,
    sender: mpsc::Sender<Invocation>,
    shared: Arc<Shared>,
    wanted: std::sync::Mutex<Option<mpsc::UnboundedReceiver<()>>>,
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
    /// The response headers, names in lowercase. A header the function
    /// gave twice has its values joined by commas.
    pub headers: BTreeMap<String, String>,
    /// The cookies the function set: each is a `Set-Cookie` header.
    pub cookies: Vec<String>,
    /// The body. Binary bodies are decoded from the base64 Lambda uses.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// The body as text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// A function served on a local port as its function URL would serve it.
/// Dropping it stops the listener.
pub struct LocalUrl {
    /// `http://127.0.0.1:PORT`.
    pub url: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for LocalUrl {
    fn drop(&mut self) {
        self.server.abort();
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
        let (more, wanted) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            ready: watch::channel(None).0,
            queue: Mutex::new(receiver),
            active: std::sync::Mutex::default(),
            next_id: AtomicU64::new(1),
            arn,
            environments: AtomicUsize::new(1),
            more,
        });
        let router = Router::new()
            .route("/2018-06-01/runtime/invocation/next", get(next))
            .route(
                "/2018-06-01/runtime/invocation/{id}/{outcome}",
                post(complete),
            )
            .route("/2018-06-01/runtime/init/error", post(init_error))
            // Read every answer whole: one over Lambda's limit fails the
            // invocation, as in Lambda, and the runtime carries on.
            .layer(DefaultBodyLimit::disable())
            .with_state(shared.clone());
        let listener = tokio::spawn(async move {
            let _ = axum::serve(socket, router).await;
        });
        Ok(Self {
            address,
            timeout,
            sender,
            shared,
            wanted: std::sync::Mutex::new(Some(wanted)),
            listener,
        })
    }

    /// Requests for another execution environment: one arrives whenever an
    /// invocation comes while every environment is busy, up to ten. Start
    /// one more process, as the first was started, for each. Without them
    /// such an invocation waits, so a handler that calls its own URL waits
    /// for itself. Only the first call returns the receiver.
    pub fn more_environments(&self) -> Option<mpsc::UnboundedReceiver<()>> {
        self.wanted.lock().ok()?.take()
    }

    /// Serve the function on a local port the way its function URL does:
    /// each request becomes the event Lambda would hand the function, and
    /// its answer the response a caller would get. Pass 0 for a free port.
    pub async fn serve_url(self: &Arc<Self>, port: u16) -> Result<LocalUrl> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let (_, runtime) = watch::channel(self.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, http::router(runtime)).await;
        });
        Ok(LocalUrl { url, server })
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
    /// `struct ApiDeps { notes: s3::GetObject<Notes> }`, `{"notes": "<bucket>"}`.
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
        let id = format!(
            "local-{}",
            self.shared.next_id.fetch_add(1, Ordering::Relaxed)
        );
        let answered = tokio::time::timeout(self.timeout, async {
            self.ready().await?;
            // Every environment is busy: Lambda would start another.
            let busy = self.shared.active.lock().map(|a| a.busy()).unwrap_or(0);
            let started = self.shared.environments.load(Ordering::SeqCst);
            if busy >= started
                && started < ENVIRONMENTS
                && self
                    .shared
                    .environments
                    .compare_exchange(started, started + 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                let _ = self.shared.more.send(());
            }
            let (reply, answer) = oneshot::channel();
            self.sender
                .send(Invocation {
                    id: id.clone(),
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
        .await;
        if answered.is_err()
            && let Ok(mut active) = self.shared.active.lock()
        {
            active.abandon(&id);
        }
        answered.map_err(|_| {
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

    /// [`LocalLambda::http`] with request headers. A header given twice
    /// reaches the function once, its values joined by commas, as Lambda
    /// joins them.
    pub async fn http_with_headers(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: impl AsRef<[u8]>,
    ) -> Result<HttpResponse> {
        let event = serde_json::to_vec(&url::event(method, path, headers, body.as_ref())?)?;
        if event.len() > url::REQUEST_LIMIT {
            return Ok(HttpResponse {
                status: 413,
                headers: [("content-type".to_owned(), "application/json".to_owned())].into(),
                cookies: Vec::new(),
                body: json!({
                    "Message": format!(
                        "Request must be smaller than {} bytes for the InvokeFunction operation",
                        url::REQUEST_LIMIT
                    )
                })
                .to_string()
                .into_bytes(),
            });
        }
        match self.dispatch(event).await? {
            Ok(reply) => url::response(&reply),
            Err(body) => Err(Error::msg(format!(
                "the function failed: {}",
                String::from_utf8_lossy(&body)
            ))),
        }
    }
}

/// While an environment waits for an invocation.
async fn next(State(shared): State<Arc<Shared>>) -> Response {
    shared.ready.send_if_modified(|result| {
        if result.is_some() {
            return false;
        }
        *result = Some(Ok(()));
        true
    });
    let mut queue = shared.queue.lock().await;
    while let Some(call) = queue.recv().await {
        if call.reply.is_closed() {
            continue;
        }
        let id = call.id;
        if let Ok(mut active) = shared.active.lock() {
            active.waiting.insert(id.clone(), call.reply);
        }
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
    let Some(reply) = shared.active.lock().ok().and_then(|mut active| {
        // A late answer frees the environment; nobody may get it.
        active.abandoned.retain(|abandoned| *abandoned != id);
        active.waiting.remove(&id)
    }) else {
        return StatusCode::NOT_FOUND;
    };
    // The caller gave up, at the deadline: nobody may get this reply.
    if reply.is_closed() {
        return StatusCode::NOT_FOUND;
    }
    let (result, status) = match outcome.as_str() {
        "response" if body.len() > url::RESPONSE_LIMIT => (
            Err(Bytes::from(
                json!({
                    "errorType": "Function.ResponseSizeTooLarge",
                    "errorMessage": format!(
                        "Response payload size exceeded maximum allowed payload size ({} bytes).",
                        url::RESPONSE_LIMIT
                    ),
                })
                .to_string(),
            )),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        "response" => (Ok(body), StatusCode::ACCEPTED),
        "error" => (Err(body), StatusCode::ACCEPTED),
        _ => return StatusCode::NOT_FOUND,
    };
    let _ = reply.send(result);
    status
}

async fn init_error(State(shared): State<Arc<Shared>>, body: Bytes) -> StatusCode {
    let message = format!(
        "the function could not start: {}",
        String::from_utf8_lossy(&body)
    );
    shared.ready.send_replace(Some(Err(message)));
    StatusCode::ACCEPTED
}

#[cfg(test)]
mod tests {
    use super::{ENVIRONMENTS, Taken};
    use tokio::sync::oneshot;

    #[test]
    fn invocations_nobody_waits_for_are_kept_only_while_they_can_hold_an_environment() {
        let mut taken = Taken::default();
        let mut callers = Vec::new();
        for n in 0..3 * ENVIRONMENTS {
            let (reply, answer) = oneshot::channel();
            callers.push(answer);
            taken.waiting.insert(format!("local-{n}"), reply);
            // Its caller gave up, and the environment never answers.
            taken.abandon(&format!("local-{n}"));
        }
        assert!(taken.waiting.is_empty());
        assert_eq!(taken.abandoned.len(), ENVIRONMENTS);
        assert_eq!(taken.busy(), ENVIRONMENTS);
        // The newest are those environments could still be running.
        assert_eq!(
            taken.abandoned.front().map(String::as_str),
            Some(format!("local-{}", 2 * ENVIRONMENTS).as_str())
        );
        // Abandoning what nobody took, or twice, keeps nothing.
        taken.abandon("local-0");
        taken.abandon("never-taken");
        assert_eq!(taken.busy(), ENVIRONMENTS);
    }
}
