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
    lambda::{Error, Function, FunctionAttrs, compile::LOCAL_BOOTSTRAP},
};

type Runtimes = BTreeMap<String, Arc<LocalLambda>>;
type Tasks = JoinSet<Result<(), Error>>;

async fn invoke(
    State(pool): State<Arc<Runtimes>>,
    Path(arn): Path<String>,
    body: Bytes,
) -> Response {
    let Some(runtime) = pool.get(&arn) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match runtime.dispatch(body.to_vec()).await {
        Ok(Ok(reply)) => reply.into_response(),
        Ok(Err(reply)) => ([("x-amz-function-error", "Unhandled")], reply).into_response(),
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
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
            .layer(DefaultBodyLimit::max(6 * 1024 * 1024))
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
