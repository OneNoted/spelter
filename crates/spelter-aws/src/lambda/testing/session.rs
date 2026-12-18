//! One local Lambda runtime per deployed function, sharing a private Invoke endpoint.
use std::{collections::BTreeMap, env, net::Ipv4Addr, path::PathBuf, sync::Arc, time::Duration};

#[cfg(feature = "sqs")]
use crate::sqs::{Queue, QueueAttrs, Subscription, SubscriptionAttrs};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};
use spelter::{App, Deployment, LocalState};
use tokio::{
    net::TcpListener,
    process::{Child, Command},
    task::JoinSet,
    time::timeout,
};

use super::LocalLambda;
mod reload;
use crate::{
    Aws,
    lambda::{Function, FunctionAttrs, compile::LOCAL_BOOTSTRAP},
};

/// What the session's own steps fail with.
type Error = Box<dyn std::error::Error + Send + Sync>;

type Runtimes = BTreeMap<String, Arc<LocalLambda>>;
type Tasks = JoinSet<Result<(), Error>>;

/// The local Invoke API: what Lambda answers for each outcome, as the AWS
/// SDK reads it (<https://docs.aws.amazon.com/lambda/latest/api/API_Invoke.html>).
async fn invoke(
    State(pool): State<Arc<Runtimes>>,
    Path(arn): Path<String>,
    body: Bytes,
) -> Response {
    let Some(runtime) = pool.get(&arn) else {
        return refusal(
            StatusCode::NOT_FOUND,
            "ResourceNotFoundException",
            format!("Function not found: {arn}"),
        );
    };
    if body.len() > super::url::REQUEST_LIMIT {
        return refusal(
            StatusCode::PAYLOAD_TOO_LARGE,
            "RequestTooLargeException",
            format!(
                "Request must be smaller than {} bytes for the InvokeFunction operation",
                super::url::REQUEST_LIMIT
            ),
        );
    }
    answer(runtime.dispatch(body.to_vec()).await, runtime.timeout)
}

/// An Invoke the service refused, with its error code where the SDK reads
/// it.
fn refusal(status: StatusCode, code: &str, message: String) -> Response {
    (
        status,
        [("x-amzn-errortype", code)],
        serde_json::json!({ "Type": "User", "message": message }).to_string(),
    )
        .into_response()
}

/// What Lambda answers an invocation that ran: the reply, or the error the
/// function or Lambda gave, marked as a function error.
fn answer(
    outcome: Result<std::result::Result<Bytes, Bytes>, spelter::Error>,
    timeout: Duration,
) -> Response {
    let unhandled = |body: Bytes| ([("x-amz-function-error", "Unhandled")], body).into_response();
    match outcome {
        Ok(Ok(reply)) => reply.into_response(),
        Ok(Err(reply)) => unhandled(reply),
        Err(error) if error.kind() == spelter::ErrorKind::NotReady => unhandled(Bytes::from(
            serde_json::json!({
                "errorType": "Sandbox.Timedout",
                "errorMessage": format!("Task timed out after {:.2} seconds", timeout.as_secs_f64()),
            })
            .to_string(),
        )),
        Err(error) => unhandled(Bytes::from(
            serde_json::json!({
                "errorType": "Runtime.ExitError",
                "errorMessage": format!("Runtime exited with error: {error}"),
            })
            .to_string(),
        )),
    }
}

async fn listen(tasks: &mut Tasks, port: u16, router: Router) -> Result<String, Error> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let url = format!("http://{}", listener.local_addr()?);
    tasks.spawn(async move {
        axum::serve(listener, router).await?;
        Ok(())
    });
    Ok(url)
}

/// A line emitted by a local handler. The resource ID includes its scope.
#[derive(Clone, Debug)]
pub struct FunctionLog {
    pub function: String,
    pub stream: Stream,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stream {
    Stdout,
    Stderr,
}

type Logs = tokio::sync::broadcast::Sender<FunctionLog>;

async fn forward_logs(
    id: &str,
    stream: Stream,
    pipe: impl tokio::io::AsyncRead + Unpin,
    logs: &Logs,
) -> std::io::Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(pipe).split(b'\n');
    while let Some(bytes) = lines.next_segment().await? {
        let message = String::from_utf8_lossy(&bytes).into_owned();
        if let Err(undelivered) = logs.send(FunctionLog {
            function: id.into(),
            stream,
            message,
        }) {
            let line = undelivered.0.message;
            match stream {
                Stream::Stdout => println!("[{id}] {line}"),
                Stream::Stderr => eprintln!("[{id}] {line}"),
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
struct FunctionProcess {
    id: String,
    attrs: FunctionAttrs,
    runtime: Arc<LocalLambda>,
}

impl FunctionProcess {
    async fn start(
        &self,
        executable: &std::path::Path,
        client: &aws_sdk_lambda::Client,
        endpoint: &str,
        stage: &str,
    ) -> Result<Child, Error> {
        // What callers reach: the version behind the function's alias.
        let config = client
            .get_function_configuration()
            .function_name(&self.attrs.arn)
            .send()
            .await?;
        let vars = config
            .environment()
            .and_then(|env| env.variables())
            .ok_or("missing deployed environment")?;
        Ok(Command::new(executable)
            .env_clear()
            .envs(vars)
            .envs(env::vars_os().filter(|(k, _)| {
                let key = k.to_string_lossy();
                key.starts_with("AWS_")
                    || matches!(key.as_ref(), "SSL_CERT_FILE" | "NO_PROXY" | "PATH")
            }))
            .envs(self.runtime.env(&self.id, stage))
            .env("AWS_LAMBDA_FUNCTION_NAME", &self.attrs.name)
            .env(
                "AWS_LAMBDA_FUNCTION_VERSION",
                config.version().unwrap_or("$LATEST"),
            )
            .env(
                "AWS_LAMBDA_FUNCTION_MEMORY_SIZE",
                self.attrs.memory.to_string(),
            )
            .env("AWS_ENDPOINT_URL_LAMBDA", endpoint)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?)
    }
}

async fn supervise(id: String, mut child: Child, logs: Logs) -> Result<(), Error> {
    let stdout = child.stdout.take().ok_or("missing handler stdout")?;
    let stderr = child.stderr.take().ok_or("missing handler stderr")?;
    let (status, (), ()) = tokio::try_join!(
        child.wait(),
        forward_logs(&id, Stream::Stdout, stdout, &logs),
        forward_logs(&id, Stream::Stderr, stderr, &logs)
    )?;
    Err(format!("local Lambda {id} exited with {status}").into())
}

/// Start another execution environment of `function` whenever its
/// runtime asks for one, and stop when any of them exits.
async fn grow(
    function: FunctionProcess,
    executable: PathBuf,
    client: aws_sdk_lambda::Client,
    endpoint: String,
    stage: String,
    logs: Logs,
    mut wanted: tokio::sync::mpsc::UnboundedReceiver<()>,
) -> Result<(), Error> {
    let mut environments = JoinSet::new();
    loop {
        tokio::select! {
            Some(()) = wanted.recv() => {
                let child = function.start(&executable, &client, &endpoint, &stage).await?;
                environments.spawn(supervise(function.id.clone(), child, logs.clone()));
            }
            Some(stopped) = environments.join_next() => return stopped?,
            else => std::future::pending::<()>().await,
        }
    }
}

async fn stopped(tasks: &mut Tasks) -> Result<(), Error> {
    tasks
        .join_next()
        .await
        .ok_or("no local services running")??
}

/// The deployed resources and the Rust handlers serving them in a private emulator.
/// Dropping the session stops its listeners and handlers.
pub struct LocalStack {
    pub deployment: Deployment,
    handlers: Handlers,
}

struct Handlers {
    functions: Vec<FunctionProcess>,
    /// Where the session answers Lambda's Invoke API.
    endpoint: String,
    tasks: Tasks,
    logs: Logs,
}

// The only information a freshly rebuilt development program sends back.
// Never transfer deployment outputs, credentials or runtime environments.
#[derive(Serialize, Deserialize)]
struct Launch {
    executable: PathBuf,
    stack: String,
    stage: String,
    functions: BTreeMap<String, FunctionAttrs>,
    #[cfg(feature = "sqs")]
    queues: Vec<QueueAttrs>,
    #[cfg(feature = "sqs")]
    subscriptions: BTreeMap<String, SubscriptionAttrs>,
}

impl Launch {
    fn new(app: &App, deployment: &Deployment, executable: PathBuf) -> Result<Self, Error> {
        Ok(Self {
            executable,
            stack: app.name().to_owned(),
            stage: deployment.stage.clone(),
            functions: deployment
                .resources_of::<Function<(), (), ()>>()?
                .into_iter()
                .map(|(id, f)| (id.to_owned(), f))
                .collect(),
            #[cfg(feature = "sqs")]
            queues: deployment
                .resources_of::<Queue<()>>()?
                .into_values()
                .collect(),
            #[cfg(feature = "sqs")]
            subscriptions: deployment
                .resources_of::<Subscription>()?
                .into_iter()
                .map(|(id, s)| (id.to_owned(), s))
                .collect(),
        })
    }
}

impl LocalStack {
    /// Start all functions from the same application binary inside `dev -- COMMAND`.
    pub async fn start(
        app: &App,
        stage: &str,
        executable: impl AsRef<std::path::Path>,
    ) -> Result<Self, Error> {
        let deployment = deploy(app, stage).await?;
        let launch = Launch::new(app, &deployment, executable.as_ref().to_owned())?;
        let handlers = Handlers::start(launch).await?;
        Ok(Self {
            deployment,
            handlers,
        })
    }

    /// Subscribe to handler output. Slow readers get a lag error. When no
    /// reader is listening, each line goes directly to the terminal.
    pub fn logs(&self) -> tokio::sync::broadcast::Receiver<FunctionLog> {
        self.handlers.logs.subscribe()
    }

    /// Access one local runtime by its logical resource ID.
    pub fn function(&self, id: &str) -> Result<&LocalLambda, Error> {
        self.handlers
            .functions
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.runtime.as_ref())
            .ok_or_else(|| format!("no Lambda function named {id:?} in this stack").into())
    }

    /// Where this session answers Lambda's Invoke API, for a caller outside
    /// it: give it to an SDK configuration as the endpoint, and
    /// `Aws::client::<lambda::Invoke<F>>` calls the function's handler.
    pub fn invoke_endpoint(&self) -> &str {
        &self.handlers.endpoint
    }

    /// Wait until a local listener, event source or child exits.
    pub async fn wait(&mut self) -> Result<(), Error> {
        stopped(&mut self.handlers.tasks).await
    }
}

async fn deploy(app: &App, stage: &str) -> Result<Deployment, Error> {
    let bootstrap = env::var_os("SPELTER_DEV_BOOTSTRAP").ok_or("missing local bootstrap")?;
    let state = LocalState::new(
        PathBuf::from(env::var_os("SPELTER_DIR").ok_or("missing dev state directory")?)
            .join("state"),
    );
    let config = crate::emulator::config().await?;
    let provider = Aws::for_dev(config);
    let deployment = LOCAL_BOOTSTRAP
        .scope(bootstrap.into(), app.deploy_dev(stage, provider, &state))
        .await?;
    Ok(deployment)
}

impl Handlers {
    async fn start(launch: Launch) -> Result<Self, Error> {
        let config = crate::emulator::config().await?;
        let mut functions = Vec::new();
        let mut pool = Runtimes::new();
        for (id, attrs) in launch.functions {
            let runtime = Arc::new(
                LocalLambda::for_function(
                    attrs.arn.clone(),
                    Duration::from_secs(attrs.timeout.into()),
                )
                .await?,
            );
            pool.insert(attrs.arn.clone(), runtime.clone());
            functions.push(FunctionProcess { id, attrs, runtime });
        }
        if functions.is_empty() {
            return Err("this stack has no Lambda functions".into());
        }
        let mut tasks = Tasks::new();
        let (logs, _) = tokio::sync::broadcast::channel(256);
        let pool = Arc::new(pool);
        let routes = Router::new()
            .route("/2015-03-31/functions/{arn}/invocations", post(invoke))
            // `invoke` refuses an event over Lambda's limit as Lambda does.
            .layer(DefaultBodyLimit::disable())
            .with_state(pool.clone());
        let endpoint = listen(&mut tasks, 0, routes).await?;
        let client = aws_sdk_lambda::Client::new(&config);
        for function in &functions {
            let child = function
                .start(&launch.executable, &client, &endpoint, &launch.stage)
                .await?;
            tasks.spawn(supervise(function.id.clone(), child, logs.clone()));
        }
        for f in &functions {
            tokio::select! {
                result = timeout(Duration::from_secs(30), f.runtime.ready()) =>
                    result.map_err(|_| format!("{} did not start in 30 seconds",f.id))??,
                result = stopped(&mut tasks) => { result?; return Err("a dev service stopped during startup".into()); },
            }
        }
        for function in &functions {
            if let Some(wanted) = function.runtime.more_environments() {
                tasks.spawn(grow(
                    function.clone(),
                    launch.executable.clone(),
                    client.clone(),
                    endpoint.clone(),
                    launch.stage.clone(),
                    logs.clone(),
                    wanted,
                ));
            }
        }
        #[cfg(feature = "sqs")]
        {
            let sqs = aws_sdk_sqs::Client::new(&config);
            for source in super::queue::sources(launch.queues, launch.subscriptions, &pool)? {
                tasks.spawn(source.run(sqs.clone()));
            }
        }
        Ok(Self {
            functions,
            endpoint,
            tasks,
            logs,
        })
    }
}

pub(crate) async fn serve_stack(
    app: &App,
    selected: Option<&str>,
    stage: &str,
    port: u16,
) -> Result<(), Error> {
    let deployment = deploy(app, stage).await?;
    let launch = Launch::new(app, &deployment, env::current_exe()?)?;
    if let Some(path) = env::var_os("SPELTER_DEV_LAUNCH") {
        let file = std::fs::File::create_new(path)?;
        serde_json::to_writer(file, &launch)?;
        return Ok(());
    }
    reload::serve(launch, selected, port).await
}

#[cfg(all(test, feature = "invoke"))]
mod tests {
    use std::{sync::Arc, time::Duration};

    use axum::{
        Router,
        body::Bytes,
        extract::{DefaultBodyLimit, Path, State},
        http::StatusCode,
        response::Response,
        routing::post,
    };

    use super::{LocalLambda, Runtimes, answer, invoke, refusal};
    use crate::lambda::{Function, Invoke, InvokeError};

    async fn echo(_: &(), text: String) -> spelter::Result<String> {
        Ok(text)
    }

    spelter::declare! {
        Echo: Function<(), String, String> = Function::new("Echo").handler(echo);
    }

    /// The local Invoke API, and Lambda's answers that cannot happen
    /// locally, for the functions named after them.
    async fn lambda(
        State(pool): State<Arc<Runtimes>>,
        Path(arn): Path<String>,
        body: Bytes,
    ) -> Response {
        let error = |kind: &str, message: &str| {
            Ok(Err(Bytes::from(
                serde_json::json!({ "errorType": kind, "errorMessage": message }).to_string(),
            )))
        };
        let second = Duration::from_secs(1);
        match arn.as_str() {
            "throttled" => refusal(
                StatusCode::TOO_MANY_REQUESTS,
                "TooManyRequestsException",
                "Rate Exceeded.".into(),
            ),
            "broken" => refusal(
                StatusCode::BAD_GATEWAY,
                "InvalidZipFileException",
                "Lambda was unable to unzip the deployment package.".into(),
            ),
            "refusing" => answer(error("HandlerError", "tea is out of stock"), second),
            "chatty" => answer(
                error(
                    "Function.ResponseSizeTooLarge",
                    "Response payload size exceeded maximum allowed payload size (6291556 bytes).",
                ),
                second,
            ),
            _ => invoke(State(pool), Path(arn), body).await,
        }
    }

    /// Ask the runtime API at `address` to report that the function's
    /// program failed to start.
    async fn init_failed(address: &str) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let body = r#"{"errorType":"Runtime.ExitError","errorMessage":"exit status 1"}"#;
        let request = format!(
            "POST /2018-06-01/runtime/init/error HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let _ = stream.read_to_end(&mut Vec::new()).await;
    }

    #[tokio::test]
    async fn a_caller_can_tell_why_an_invocation_failed() {
        let quick = Duration::from_millis(300);
        let idle = Arc::new(
            LocalLambda::for_function("idle".into(), quick)
                .await
                .unwrap(),
        );
        let failed = Arc::new(
            LocalLambda::for_function("failed".into(), quick)
                .await
                .unwrap(),
        );
        init_failed(&failed.address).await;
        let pool = Arc::new(Runtimes::from([
            ("idle".to_owned(), idle),
            ("failed".to_owned(), failed),
        ]));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let routes = Router::new()
            .route("/2015-03-31/functions/{arn}/invocations", post(lambda))
            .layer(DefaultBodyLimit::disable())
            .with_state(pool);
        let server = tokio::spawn(async move { axum::serve(listener, routes).await });
        let config = aws_sdk_lambda::Config::builder()
            .behavior_version(aws_sdk_lambda::config::BehaviorVersion::latest())
            .region(aws_sdk_lambda::config::Region::new("us-east-1"))
            .endpoint_url(&endpoint)
            .credentials_provider(aws_credential_types::Credentials::new(
                "local", "local", None, None, "test",
            ))
            .retry_config(aws_sdk_lambda::config::retry::RetryConfig::disabled())
            .build();
        let client = aws_sdk_lambda::Client::from_conf(config);
        let call = async |name: &str, event: String| {
            Invoke::<Echo>::through(client.clone(), name)
                .invoke(&event)
                .await
                .unwrap_err()
        };
        let small = || "tea".to_owned();
        let error = call("refusing", small()).await;
        assert!(
            matches!(&error, InvokeError::Handler { kind, message } if kind == "HandlerError" && message.contains("tea is out of stock")),
            "{error:?}"
        );
        let error = call("idle", small()).await;
        assert!(matches!(error, InvokeError::TimedOut { .. }), "{error:?}");
        let error = call("throttled", small()).await;
        assert!(matches!(error, InvokeError::Throttled { .. }), "{error:?}");
        let error = call("idle", "x".repeat(7 * 1024 * 1024)).await;
        assert!(
            matches!(error, InvokeError::RequestTooLarge { .. }),
            "{error:?}"
        );
        let error = call("chatty", small()).await;
        assert!(
            matches!(error, InvokeError::ResponseTooLarge { .. }),
            "{error:?}"
        );
        let error = call("failed", small()).await;
        assert!(
            matches!(&error, InvokeError::CouldNotRun { kind, .. } if kind == "Runtime.ExitError"),
            "{error:?}"
        );
        let error = call("broken", small()).await;
        assert!(
            matches!(&error, InvokeError::CouldNotRun { kind, .. } if kind == "InvalidZipFileException"),
            "{error:?}"
        );
        let error = call("missing", small()).await;
        assert!(matches!(error, InvokeError::Other(_)), "{error:?}");
        server.abort();
    }
}
