//! An isolated kind session. Only the parent owns the cluster, credentials
//! and state. Rebuilt programs supply closed declarations, not apply commands.
use std::{env, path::PathBuf, process::Stdio, time::Duration};

use serde_json::Value;
use spelter::{
    App, CargoWorkspace, Contribution, Dev, DevTarget, Document, Error, MemoryState, Result,
    ResultExt, bail,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

use crate::{Kubernetes, kind::Kind};

spelter::contribute!(Contribution {
    name: "kubernetes",
    commands: &[],
    backends: &[],
    dev: Some(|app, dev| Box::pin(run(app, dev))),
});

struct Cluster {
    _home: TempDir,
    config: PathBuf,
    name: String,
    context: String,
    provider: Kubernetes,
    state: MemoryState,
    started: bool,
}

impl Cluster {
    fn new(kind: Kind) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let config = home.path().join("kubeconfig");
        let mut bytes = [0; 12];
        getrandom::fill(&mut bytes).map_err(|_| Error::msg("cannot generate a cluster ID"))?;
        let name = format!("spelter-dev-{}", &crate::sha(&bytes)[..14]);
        let context = format!("kind-{name}");
        let mut provider = Kubernetes::from_kubeconfig(&config, &context);
        provider.dev_kind = Some(kind);
        Ok(Self {
            _home: home,
            config,
            name,
            context,
            provider,
            state: MemoryState::new(),
            started: false,
        })
    }

    fn kubectl(&self, namespace: &str) -> Command {
        let mut cmd = Command::new("kubectl");
        cmd.env("KUBECONFIG", &self.config)
            .args(["--context", &self.context, "--namespace", namespace])
            .kill_on_drop(true);
        cmd
    }

    async fn start(&mut self) -> Result<()> {
        let kind = self.provider.kind()?;
        let mut create = kind.create();
        create
            .env("KUBECONFIG", &self.config)
            .args([
                "create",
                "cluster",
                "--name",
                &self.name,
                "--wait",
                "120s",
                "--kubeconfig",
            ])
            .arg(&self.config)
            .stdout(Stdio::null())
            .kill_on_drop(true);
        if let Some(image) = env::var_os("SPELTER_KIND_IMAGE") {
            create.arg("--image").arg(image);
        }
        self.started = true;
        if !create
            .status()
            .await
            .context("starting a disposable cluster with kind")?
            .success()
        {
            bail!("kind could not start {}", self.name);
        }
        self.provider.kind_cluster().await?;
        if let Some(archive) = env::var_os("SPELTER_KIND_ARCHIVE")
            && !kind
                .command()
                .args(["load", "image-archive", "--name", &self.name])
                .arg(archive)
                .env("KUBECONFIG", &self.config)
                .kill_on_drop(true)
                .status()
                .await?
                .success()
        {
            bail!("could not load SPELTER_KIND_ARCHIVE");
        }
        Ok(())
    }

    fn remove(&mut self) -> Result<()> {
        if self.started {
            let status = self
                .provider
                .kind()?
                .command()
                .into_std()
                .env("KUBECONFIG", &self.config)
                .args(["delete", "cluster", "--name", &self.name, "--kubeconfig"])
                .arg(&self.config)
                .status()
                .context("removing the disposable cluster")?;
            if !status.success() {
                bail!("could not delete kind cluster {}", self.name);
            }
            self.started = false;
        }
        Ok(())
    }

    async fn deploy(&self, app: &App, stage: &str, doc: Document) -> Result<()> {
        let deployed = app
            .deploy_dev_document(stage, doc, self.provider.clone(), &self.state)
            .await?;
        let count = deployed
            .changes
            .iter()
            .filter(|(_, action)| *action != spelter::Action::Noop)
            .count();
        eprintln!("{} ready ({count} changes)", app.name());
        Ok(())
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            eprintln!("{error}");
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Service {
    namespace: String,
    name: String,
    port: u16,
}

impl Service {
    fn find(document: &Document, function: Option<&str>) -> Result<Self> {
        let default = document
            .outputs
            .get("service")
            .and_then(|expr| expr.as_str());
        let selected = function.or(default);
        let mut services = vec![];
        for resource in &document.resources {
            if resource.kind != "Kubernetes.Object" {
                continue;
            }
            let Some(object) = resource
                .inputs
                .props
                .get("manifest")
                .and_then(|tree| tree.as_plain())
            else {
                continue;
            };
            if object["kind"] != "Service" {
                continue;
            }
            let (Some(name), Some(namespace), Some(port)) = (
                object["metadata"]["name"].as_str(),
                object["metadata"]["namespace"].as_str(),
                object["spec"]["ports"][0]["port"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok()),
            ) else {
                continue;
            };
            if selected.is_none_or(|value| value == name || value == resource.id) {
                services.push(Self {
                    name: name.into(),
                    namespace: namespace.into(),
                    port,
                });
            }
        }
        match services.len() {
            1 => Ok(services.pop().unwrap()),
            0 => bail!("no matching Kubernetes Service with a port"),
            _ => bail!("select the Kubernetes Service with dev NAME or a service stack output"),
        }
    }

    async fn forward(&self, cluster: &Cluster, port: u16) -> Result<(Child, u16)> {
        let local = if port == 0 {
            String::new()
        } else {
            port.to_string()
        };
        let mut child = cluster
            .kubectl(&self.namespace)
            .args([
                "port-forward",
                "--address",
                "127.0.0.1",
                &format!("service/{}", self.name),
                &format!("{local}:{}", self.port),
            ])
            .stdout(Stdio::piped())
            .spawn()
            .context("forwarding a Kubernetes service")?;
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = timeout(Duration::from_secs(30), lines.next_line())
            .await
            .map_err(|_| Error::msg("timed out waiting for kubectl port-forward"))??
            .ok_or_else(|| Error::msg("kubectl exited before forwarding the Service"))?;
        let port = line
            .strip_prefix("Forwarding from 127.0.0.1:")
            .and_then(|s| s.split_once(' '))
            .and_then(|(p, _)| p.parse::<u16>().ok())
            .ok_or_else(|| Error::msg("kubectl did not report a loopback port"))?;
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        eprintln!("{} at http://127.0.0.1:{port}", self.name);
        Ok((child, port))
    }

    fn logs(&self, cluster: &Cluster) -> Result<Child> {
        Ok(cluster
            .kubectl(&self.namespace)
            .args([
                "logs",
                "--follow",
                "--all-pods",
                "--ignore-errors",
                "--max-log-requests=32",
                "--prefix",
                "--tail=20",
                &format!("service/{}", self.name),
            ])
            .stdout(Stdio::inherit())
            .spawn()?)
    }
}

async fn prepare(command: &mut Command) -> Result<Document> {
    let output = command
        .stdout(Stdio::piped())
        .spawn()?
        .wait_with_output()
        .await?;
    if !output.status.success() {
        bail!("build failed. Keeping the last successful deployment");
    }
    let value = serde_json::from_slice::<Value>(&output.stdout)?;
    let document = Document::read(&value)?;
    document.check_isolated()?;
    Ok(document)
}

async fn session(
    cluster: &mut Cluster,
    app: &App,
    stage: &str,
    doc: Document,
    target: DevTarget,
) -> Result<()> {
    let (function, port) = match &target {
        DevTarget::Stack { function, port } => (function.as_deref(), *port),
        _ => (None, 0),
    };
    let mut service = Service::find(&doc, function)?;
    cluster.start().await?;
    cluster.deploy(app, stage, doc).await?;
    let (mut forward, port) = service.forward(cluster, port).await?;
    if let DevTarget::Command { program, args } = target {
        let mut command = Command::new(program);
        cluster.provider.kind()?.configure(&mut command);
        command
            .args(args)
            .kill_on_drop(true)
            .env("KUBECONFIG", &cluster.config)
            .env("SPELTER_KUBE_CONTEXT", &cluster.context)
            .env("SPELTER_KUBE_NAMESPACE", &service.namespace)
            .env("SPELTER_URL", format!("http://127.0.0.1:{port}"))
            .env_remove("SPELTER_CARGO_LAUNCHER");
        let status = tokio::select! {
            result=command.status()=> result?,
            result=forward.wait()=> bail!("port forwarding stopped ({})",result?),
        };
        if !status.success() {
            bail!("local command failed ({status})");
        }
        return Ok(());
    }

    let sources = CargoWorkspace::discover(std::process::Command::new("cargo")).await?;
    let mut changes = sources.changes()?;
    let mut build = Command::from(sources.command(|tool| std::process::Command::new(tool))?);
    build
        .args([
            "dev",
            "--provider",
            "kubernetes",
            "--stage",
            stage,
            "--prepare",
        ])
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut logs = service.logs(cluster)?;
    loop {
        tokio::select! {
            result = forward.wait() => {
                eprintln!("port forwarding stopped ({}), reconnecting",result?);
                (forward,_) = service.forward(cluster,port).await?;
            }
            Some(()) = changes.changed() => {
                eprintln!("Rebuilding {}…",app.name());
                let deployed = async {
                    let doc = prepare(&mut build).await?;
                    let next = Service::find(&doc,function)?;
                    cluster.deploy(app,stage,doc).await?;
                    Ok::<_, Error>(next)
                }.await;
                match deployed {
                    Err(error) => eprintln!("{error}"),
                    Ok(next) => {
                        let _ = logs.kill().await;
                        let _ = forward.kill().await;
                        service = next;
                        (forward,_) = service.forward(cluster,port).await?;
                        logs = service.logs(cluster)?;
                    }
                }
            }
        }
    }
}

async fn run(app: &App, dev: Dev) -> Result<()> {
    let document = app.dev_document(&dev.stage).await?;
    if matches!(dev.target, DevTarget::Prepare { .. }) {
        println!("{}", document.write());
        return Ok(());
    }
    let mut cluster = Cluster::new(Kind::dev().await?)?;
    let result = tokio::select! {
        result = session(&mut cluster,app,&dev.stage,document,dev.target) => result,
        signal = spelter::shutdown_signal() => signal,
    };
    cluster.remove()?;
    result
}
