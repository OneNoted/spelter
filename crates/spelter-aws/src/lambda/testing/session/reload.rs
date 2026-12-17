//! An edit runs the new program against the same private emulator. Keep
//! serving the old handlers until every new runtime reports ready.

use spelter::{CargoWorkspace, SourceChanges};
use std::{collections::BTreeMap, env, net::Ipv4Addr, path::PathBuf, sync::Arc};
use tokio::{net::TcpListener, process::Command, sync::watch};

use super::super::http;
use super::{Error, Handlers, Launch, LocalLambda, stopped};

struct Endpoint {
    url: String,
    handler: watch::Sender<Arc<LocalLambda>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Endpoint {
    async fn start(port: u16, runtime: Arc<LocalLambda>) -> Result<Self, Error> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let (handler, rx) = watch::channel(runtime);
        let server = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, http::router(rx)).await {
                eprintln!("local HTTP listener failed: {error}");
            }
        });
        Ok(Self {
            url,
            handler,
            server,
        })
    }
}

#[derive(Default)]
struct Listeners(BTreeMap<String, Endpoint>);

impl Listeners {
    async fn attach(
        &mut self,
        handlers: &Handlers,
        selected: Option<&str>,
        stage: &str,
        port: u16,
    ) -> Result<(), Error> {
        let mut routes: Vec<_> = handlers
            .functions
            .iter()
            .filter(|f| f.attrs.url.is_some() || selected == Some(f.id.as_str()))
            .collect();
        if let Some(id) = selected {
            let index = routes
                .iter()
                .position(|f| f.id == id)
                .ok_or_else(|| format!("no Lambda function named {id:?} in this stack"))?;
            routes.swap(0, index);
        }
        // Acquire all new sockets before redirecting any existing traffic.
        let mut new = BTreeMap::new();
        for (i, f) in routes.iter().enumerate() {
            if !self.0.contains_key(&f.id) {
                let port = if i == 0 && self.0.is_empty() { port } else { 0 };
                new.insert(
                    f.id.clone(),
                    Endpoint::start(port, f.runtime.clone()).await?,
                );
            }
        }
        self.0.extend(new);
        self.0.retain(|id, _| routes.iter().any(|f| &f.id == id));
        for f in &routes {
            let socket = &self.0[&f.id];
            socket.handler.send_replace(f.runtime.clone());
            println!("{} ready at {} (stage {stage})", f.id, socket.url);
        }
        for f in &handlers.functions {
            if !self.0.contains_key(&f.id) {
                println!("{} ready (stage {stage})", f.id);
            }
        }
        if let (Some(path), Some(first)) = (env::var_os("SPELTER_DEV_READY_FILE"), routes.first()) {
            let path = PathBuf::from(path);
            let temp = path.with_extension("tmp");
            std::fs::write(&temp, &self.0[&first.id].url)?;
            std::fs::rename(temp, path)?;
        }
        Ok(())
    }
}

async fn watcher() -> Result<(SourceChanges, Command), Error> {
    let sources = CargoWorkspace::discover(std::process::Command::new("cargo")).await?;
    let mut command = Command::from(sources.command(|tool| std::process::Command::new(tool))?);
    command.args(env::args_os().skip(1)).kill_on_drop(true);
    Ok((sources.changes()?, command))
}

async fn rebuild(command: &mut Command, stack: &str, stage: &str) -> Result<Handlers, Error> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("handlers.json");
    let status = command.env("SPELTER_DEV_LAUNCH", &path).status().await?;
    if !status.success() {
        return Err(format!("rebuild exited with {status}").into());
    }
    let launch: Launch = serde_json::from_slice(&std::fs::read(path)?)?;
    if launch.stack != stack || launch.stage != stage {
        return Err("the stack or stage changed. Restart dev".into());
    }
    Handlers::start(launch).await
}

pub(super) async fn serve(launch: Launch, selected: Option<&str>, port: u16) -> Result<(), Error> {
    let stage = launch.stage.clone();
    let stack = launch.stack.clone();
    let watch = watcher().await;
    let mut handlers = Handlers::start(launch).await?;
    let mut listeners = Listeners::default();
    listeners.attach(&handlers, selected, &stage, port).await?;
    let (mut changes, mut command) = match watch {
        Ok(watch) => watch,
        Err(error) => {
            eprintln!("Automatic rebuild disabled: {error}");
            return stopped(&mut handlers.tasks).await;
        }
    };
    loop {
        tokio::select! {
            result = stopped(&mut handlers.tasks) => return result,
            edit = changes.changed() => if edit.is_none() {
                return Err("Cargo source watcher stopped".into());
            },
        }
        eprintln!("Rebuilding {stack}…");
        let update = async {
            let next = rebuild(&mut command, &stack, &stage).await?;
            listeners.attach(&next, selected, &stage, port).await?;
            Ok::<_, Error>(next)
        }
        .await;
        match update {
            Ok(next) => handlers = next,
            Err(error) => eprintln!("{error}. Keeping the previous handlers."),
        }
    }
}
