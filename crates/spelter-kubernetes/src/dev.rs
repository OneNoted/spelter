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
    reusable: bool,
    started: bool,
    deployed: bool,
}

fn reusable_cluster_name() -> Result<Option<String>> {
    let Ok(raw) = env::var("SPELTER_DEV_CLUSTER") else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed, "0" | "false" | "FALSE") {
        return Ok(None);
    }
    let name = if matches!(trimmed, "1" | "true" | "TRUE") {
        "spelter-dev".to_owned()
    } else {
        trimmed.to_owned()
    };
    if !crate::manifest::dns_label(&name) {
        bail!(
            "SPELTER_DEV_CLUSTER must be a lowercase DNS label (1-63 letters, digits or hyphens), got {name:?}"
        );
    }
    Ok(Some(name))
}

/// The ConfigMap, in `kube-system`, that says `cargo spelter dev` made a
/// cluster. A dev session deploys into a cluster and destroys what it
/// deployed, so it reuses only a cluster made for that.
const MADE_BY_DEV: &str = "spelter-dev-cluster";

impl Cluster {
    fn new(kind: Kind) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let config = home.path().join("kubeconfig");
        let (name, reusable) = match reusable_cluster_name()? {
            Some(name) => (name, true),
            None => {
                let mut bytes = [0; 12];
                getrandom::fill(&mut bytes)
                    .map_err(|_| Error::msg("cannot generate a cluster ID"))?;
                (format!("spelter-dev-{}", &crate::sha(&bytes)[..14]), false)
            }
        };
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
            reusable,
            started: false,
            deployed: false,
        })
    }

    fn kubectl(&self, namespace: &str) -> Command {
        let mut cmd = Command::new("kubectl");
        cmd.env("KUBECONFIG", &self.config)
            .args(["--context", &self.context, "--namespace", namespace])
            .kill_on_drop(true);
        cmd
    }

    async fn exists(&self, kind: &Kind) -> Result<bool> {
        let output = kind
            .command()
            .args(["get", "clusters"])
            .kill_on_drop(true)
            .output()
            .await
            .context("listing kind clusters")?;
        if !output.status.success() {
            return Ok(false);
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.trim() == self.name))
    }

    async fn start(&mut self) -> Result<()> {
        let kind = self.provider.kind()?;
        let mut reused = false;
        if self.reusable && self.exists(&kind).await? {
            let exported = kind
                .command()
                .env("KUBECONFIG", &self.config)
                .args(["export", "kubeconfig", "--name", &self.name, "--kubeconfig"])
                .arg(&self.config)
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .status()
                .await
                .context("exporting kubeconfig for reusable kind cluster")?;
            if !exported.success() {
                bail!(
                    "could not export kubeconfig for reusable kind cluster {}",
                    self.name
                );
            }
            let ready = timeout(
                Duration::from_secs(10),
                Command::new("kubectl")
                    .env("KUBECONFIG", &self.config)
                    .args(["--context", &self.context, "get", "--raw", "/readyz"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status(),
            )
            .await
            .ok()
            .and_then(|res| res.ok())
            .is_some_and(|status| status.success());
            if !ready {
                bail!(
                    "reusable kind cluster {} is not reachable; remove it with `kind delete cluster --name {}`",
                    self.name,
                    self.name
                );
            }
            let ours = Command::new("kubectl")
                .env("KUBECONFIG", &self.config)
                .args(["--context", &self.context, "--namespace", "kube-system"])
                .args(["get", "configmap", MADE_BY_DEV])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status()
                .await
                .is_ok_and(|status| status.success());
            if !ours {
                bail!(
                    "kind cluster {name} was not made by cargo spelter dev, so it is not used: a dev session deploys into its cluster and destroys what it deployed. Give SPELTER_DEV_CLUSTER another name, or delete the cluster with `kind delete cluster --name {name}`",
                    name = self.name
                );
            }
            eprintln!("Reusing kind cluster {}", self.name);
            reused = true;
        }
        if !reused {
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
            if self.reusable {
                let marked = Command::new("kubectl")
                    .env("KUBECONFIG", &self.config)
                    .args(["--context", &self.context, "--namespace", "kube-system"])
                    .args(["create", "configmap", MADE_BY_DEV])
                    .stdout(Stdio::null())
                    .kill_on_drop(true)
                    .status()
                    .await
                    .context("marking the cluster as made by cargo spelter dev")?;
                if !marked.success() {
                    bail!("could not mark kind cluster {} as a dev cluster", self.name);
                }
            }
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

    async fn cleanup(&mut self, app: &App, stage: &str) -> Result<()> {
        if self.reusable && self.deployed {
            app.destroy_dev_document(stage, self.provider.clone(), &self.state)
                .await?;
            self.deployed = false;
        }
        Ok(())
    }

    fn remove(&mut self) -> Result<()> {
        if !self.reusable && self.started {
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

    async fn deploy(&mut self, app: &App, stage: &str, doc: Document) -> Result<()> {
        self.deployed = true;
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

    async fn forward(&self, cluster: &Cluster, port: u16, announce: bool) -> Result<(Child, u16)> {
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
            .stderr(Stdio::null())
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
        if announce {
            eprintln!("{} at http://127.0.0.1:{port}", self.name);
        }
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

/// Keep the user's loopback port open across rollouts while `kubectl
/// port-forward` is replaced by one to the newly rolled pods.
///
/// Between a pod stopping and the switch to the forward for its
/// replacement, a connection through the old forward is closed without an
/// answer. A request is sent again after the switch only if that can do
/// no harm: see [`repeatable`]. Everything else is passed through as it
/// comes, in both directions at once.
struct ForwardProxy {
    port: u16,
    upstream: tokio::sync::watch::Sender<(u64, std::net::SocketAddr)>,
    task: tokio::task::JoinHandle<()>,
}

impl ForwardProxy {
    async fn bind(port: u16, backend_port: u16) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .context("binding local port for Kubernetes dev")?;
        let port = listener.local_addr()?.port();
        let initial = std::net::SocketAddr::from(([127, 0, 0, 1], backend_port));
        let (upstream, rx) = tokio::sync::watch::channel((0u64, initial));
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let rx = rx.clone();
                tokio::spawn(proxy_connection(client, rx));
            }
        });
        Ok(Self {
            port,
            upstream,
            task,
        })
    }

    fn switch(&self, backend_port: u16) {
        let next = self.upstream.borrow().0 + 1;
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], backend_port));
        let _ = self.upstream.send((next, addr));
    }
}

impl Drop for ForwardProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Whether what a client sent first is a whole request that may be sent a
/// second time: a GET, HEAD or OPTIONS whose headers are complete and end
/// what was sent. A request with a body, one still arriving, or one that
/// changes something is sent once.
fn repeatable(sent: &[u8]) -> bool {
    [&b"GET "[..], b"HEAD ", b"OPTIONS "]
        .iter()
        .any(|method| sent.starts_with(method))
        && sent.ends_with(b"\r\n\r\n")
        && sent.windows(4).filter(|w| w == b"\r\n\r\n").count() == 1
}

/// Wait for the forward to be switched away from `generation`, for at
/// most two seconds.
async fn switched(
    rx: &mut tokio::sync::watch::Receiver<(u64, std::net::SocketAddr)>,
    generation: u64,
) -> bool {
    let changed = timeout(Duration::from_secs(2), async {
        while rx.borrow().0 == generation {
            if rx.changed().await.is_err() {
                return false;
            }
        }
        true
    })
    .await;
    matches!(changed, Ok(true))
}

async fn proxy_connection(
    mut client: tokio::net::TcpStream,
    mut rx: tokio::sync::watch::Receiver<(u64, std::net::SocketAddr)>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // What the client sends first, if it sends at once. A protocol where
    // the server speaks first sends nothing here.
    let mut sent = vec![0u8; 16 * 1024];
    let length = match timeout(Duration::from_millis(50), client.read(&mut sent)).await {
        Ok(Ok(0)) | Ok(Err(_)) => return,
        Ok(Ok(length)) => length,
        Err(_) => 0,
    };
    sent.truncate(length);
    let again = repeatable(&sent);
    let mut reply = vec![0u8; 16 * 1024];
    for attempt in 0..2 {
        let (generation, addr) = *rx.borrow_and_update();
        let last = attempt == 1;
        // A connection that is refused has taken nothing: any request may
        // go to the next forward.
        let Ok(mut backend) = tokio::net::TcpStream::connect(addr).await else {
            if last || !switched(&mut rx, generation).await {
                return;
            }
            continue;
        };
        if backend.write_all(&sent).await.is_err() {
            if last || !again || !switched(&mut rx, generation).await {
                return;
            }
            continue;
        }
        if again {
            // The old pod may have stopped just before the rollout switched
            // the forward: it then closes without a byte. Only a request
            // that may be sent twice waits to see.
            match backend.read(&mut reply).await {
                Ok(length) if length > 0 => {
                    if client.write_all(&reply[..length]).await.is_err() {
                        return;
                    }
                }
                _ => {
                    if last || !switched(&mut rx, generation).await {
                        return;
                    }
                    continue;
                }
            }
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut backend).await;
        return;
    }
}

fn current_binary_name() -> Option<String> {
    let path = env::current_exe().ok()?;
    let stem = path.file_stem()?.to_string_lossy();
    Some(stem.strip_suffix(" (deleted)").unwrap_or(&stem).to_owned())
}

async fn prepare(
    sources: &CargoWorkspace,
    bin_name: Option<&str>,
    stage: &str,
) -> Result<Document> {
    let (exe, prebuilt) = if let Some(bin) = bin_name {
        let mut native =
            std::pin::pin!(sources.compile_stack(|tool| std::process::Command::new(tool)));
        let mut musl = std::pin::pin!(crate::image::prebuild_dev_binary(sources, bin));
        tokio::select! {
            res = &mut native => {
                let exe = res.map_err(|_| Error::msg("build failed. Keeping the last successful deployment"))?;
                let prebuilt = musl.await;
                (exe, prebuilt)
            }
            prebuilt = &mut musl => {
                let exe = native.await.map_err(|_| Error::msg("build failed. Keeping the last successful deployment"))?;
                (exe, prebuilt)
            }
        }
    } else {
        let exe = sources
            .compile_stack(|tool| std::process::Command::new(tool))
            .await
            .map_err(|_| Error::msg("build failed. Keeping the last successful deployment"))?;
        (exe, None)
    };
    let mut command = Command::new(exe);
    command
        .args([
            "dev",
            "--provider",
            "kubernetes",
            "--stage",
            stage,
            "--prepare",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    if let Some(prebuilt) = prebuilt {
        command.env("SPELTER_PREBUILT_KUBE_BIN", prebuilt);
    } else {
        command.env_remove("SPELTER_PREBUILT_KUBE_BIN");
    }
    let output = command.spawn()?.wait_with_output().await?;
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
    cluster.deploy(app, stage, doc).await.map_err(|error| {
        if !cluster.reusable {
            return error;
        }
        // Nothing here deletes what it cannot show to be this session's.
        // What an earlier session left, killed before it could clean up,
        // is refused like anything else that exists already.
        error.context(format!(
            "deploying into the reused kind cluster {name}. If a dev session that was killed left objects there, delete the cluster with `kind delete cluster --name {name}` and start again",
            name = cluster.name
        ))
    })?;
    if let DevTarget::Command { program, args } = target {
        let (mut forward, port) = service.forward(cluster, port, true).await?;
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
    let bin_name = current_binary_name();
    let (mut forward, backend_port) = service.forward(cluster, 0, false).await?;
    let proxy = ForwardProxy::bind(port, backend_port).await?;
    eprintln!("{} at http://127.0.0.1:{}", service.name, proxy.port);
    let mut logs = service.logs(cluster)?;
    loop {
        tokio::select! {
            result = forward.wait() => {
                eprintln!("port forwarding stopped ({}), reconnecting", result?);
                let (next_forward, backend_port) = service.forward(cluster, 0, false).await?;
                proxy.switch(backend_port);
                forward = next_forward;
            }
            Some(()) = changes.changed() => {
                eprintln!("Rebuilding {}…", app.name());
                let deployed = async {
                    let doc = prepare(&sources, bin_name.as_deref(), stage).await?;
                    let next = Service::find(&doc, function)?;
                    cluster.deploy(app, stage, doc).await?;
                    Ok::<_, Error>(next)
                }.await;
                match deployed {
                    Err(error) => eprintln!("{error}"),
                    Ok(next) => {
                        let _ = logs.kill().await;
                        let name_changed = next.name != service.name;
                        service = next;
                        let (next_forward, backend_port) = service.forward(cluster, 0, false).await?;
                        proxy.switch(backend_port);
                        let _ = forward.kill().await;
                        forward = next_forward;
                        if name_changed {
                            eprintln!("{} at http://127.0.0.1:{}", service.name, proxy.port);
                        }
                        logs = service.logs(cluster)?;
                    }
                }
            }
        }
    }
}

async fn run(app: &App, dev: Dev) -> Result<()> {
    let prepare = matches!(dev.target, DevTarget::Prepare { .. });
    if !prepare {
        Command::new("kind").arg("version").output().await.context(
            "Could not start kind. Install kind and run cargo spelter doctor kubernetes",
        )?;
    }
    let document = app.dev_document(&dev.stage).await?;
    if prepare {
        println!("{}", document.write());
        return Ok(());
    }
    let mut cluster = Cluster::new(Kind::dev().await?)?;
    let result = tokio::select! {
        result = session(&mut cluster, app, &dev.stage, document, dev.target) => result,
        signal = spelter::shutdown_signal() => signal,
    };
    if cluster.reusable {
        if let Err(error) = cluster.cleanup(app, &dev.stage).await {
            eprintln!("{error}");
        }
    } else {
        cluster.remove()?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn only_a_whole_request_that_changes_nothing_may_be_sent_twice() {
        assert!(repeatable(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n"));
        assert!(repeatable(b"HEAD /a HTTP/1.1\r\n\r\n"));
        assert!(repeatable(b"OPTIONS * HTTP/1.1\r\n\r\n"));
        // It changes something.
        assert!(!repeatable(b"POST / HTTP/1.1\r\ncontent-length: 0\r\n\r\n"));
        assert!(!repeatable(b"DELETE /a HTTP/1.1\r\n\r\n"));
        // Its headers are still arriving, or more follows them.
        assert!(!repeatable(b"GET / HTTP/1.1\r\nhost: x\r\n"));
        assert!(!repeatable(
            b"GET / HTTP/1.1\r\n\r\nGET /b HTTP/1.1\r\n\r\n"
        ));
        assert!(!repeatable(b"GET / HTTP/1.1\r\n\r\nbody"));
        // The server speaks first.
        assert!(!repeatable(b""));
    }

    /// A backend that reads a request with a `content-length` body and
    /// answers with the number of body bytes it read.
    async fn counting(listener: TcpListener, requests: Arc<AtomicUsize>) {
        while let Ok((mut stream, _)) = listener.accept().await {
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut received = Vec::new();
                let mut buffer = [0u8; 8192];
                let (head, length) = loop {
                    let Ok(n) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    received.extend_from_slice(&buffer[..n]);
                    if let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&received[..end]).to_lowercase();
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: "))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (end + 4, length);
                    }
                };
                while received.len() < head + length {
                    let Ok(n) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    received.extend_from_slice(&buffer[..n]);
                }
                requests.fetch_add(1, Ordering::SeqCst);
                let body = length.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    }

    /// A backend as a forward to a pod that has stopped: it takes the
    /// request and closes without a byte.
    async fn gone(listener: TcpListener, requests: Arc<AtomicUsize>) {
        while let Ok((mut stream, _)) = listener.accept().await {
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                if stream.read(&mut buffer).await.is_ok_and(|n| n > 0) {
                    requests.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    }

    async fn listen() -> (TcpListener, u16) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    async fn ask(port: u16, request: Vec<u8>) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(&request).await.unwrap();
        let mut reply = Vec::new();
        let _ = stream.read_to_end(&mut reply).await;
        String::from_utf8_lossy(&reply).into_owned()
    }

    #[tokio::test]
    async fn a_body_larger_than_the_first_read_is_passed_through_as_it_comes() {
        let (listener, backend) = listen().await;
        let served = Arc::new(AtomicUsize::new(0));
        tokio::spawn(counting(listener, served.clone()));
        let proxy = ForwardProxy::bind(0, backend).await.unwrap();
        let body = vec![b'x'; 200 * 1024];
        let mut request = format!(
            "POST /len HTTP/1.1\r\ncontent-length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        request.extend_from_slice(&body);
        let reply = timeout(Duration::from_secs(10), ask(proxy.port, request))
            .await
            .expect("the proxy waited for an answer before passing the body on");
        assert!(reply.ends_with("204800"), "{reply}");
        assert_eq!(served.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_get_cut_off_by_a_stopped_pod_is_answered_after_the_switch() {
        let (old, old_port) = listen().await;
        let (new, new_port) = listen().await;
        let (lost, served) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        tokio::spawn(gone(old, lost.clone()));
        tokio::spawn(counting(new, served.clone()));
        let proxy = ForwardProxy::bind(0, old_port).await.unwrap();
        let port = proxy.port;
        let asked = tokio::spawn(ask(port, b"GET / HTTP/1.1\r\nhost: x\r\n\r\n".to_vec()));
        while lost.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        proxy.switch(new_port);
        let reply = timeout(Duration::from_secs(10), asked)
            .await
            .unwrap()
            .unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert_eq!(served.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_post_cut_off_by_a_stopped_pod_is_never_sent_to_another() {
        let (old, old_port) = listen().await;
        let (new, new_port) = listen().await;
        let (lost, served) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        tokio::spawn(gone(old, lost.clone()));
        tokio::spawn(counting(new, served.clone()));
        let proxy = ForwardProxy::bind(0, old_port).await.unwrap();
        let port = proxy.port;
        let request = b"POST /pay HTTP/1.1\r\ncontent-length: 2\r\n\r\nok".to_vec();
        let asked = tokio::spawn(ask(port, request));
        while lost.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        proxy.switch(new_port);
        let reply = timeout(Duration::from_secs(10), asked)
            .await
            .unwrap()
            .unwrap();
        assert!(reply.is_empty(), "{reply}");
        assert_eq!(
            served.load(Ordering::SeqCst),
            0,
            "the request was sent twice"
        );
    }

    #[tokio::test]
    async fn a_connection_refused_takes_nothing_so_any_request_waits_for_the_switch() {
        let (closed, closed_port) = listen().await;
        drop(closed);
        let (new, new_port) = listen().await;
        let served = Arc::new(AtomicUsize::new(0));
        tokio::spawn(counting(new, served.clone()));
        let proxy = ForwardProxy::bind(0, closed_port).await.unwrap();
        let port = proxy.port;
        let request = b"POST /pay HTTP/1.1\r\ncontent-length: 2\r\n\r\nok".to_vec();
        let asked = tokio::spawn(ask(port, request));
        tokio::time::sleep(Duration::from_millis(200)).await;
        proxy.switch(new_port);
        let reply = timeout(Duration::from_secs(10), asked)
            .await
            .unwrap()
            .unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert_eq!(served.load(Ordering::SeqCst), 1);
    }
}
