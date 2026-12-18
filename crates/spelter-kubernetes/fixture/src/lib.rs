//! Workloads for the cluster tests in `spelter-kubernetes`. The tests add
//! these to their own stacks and build this package's binary into the
//! image. A pod runs this package's own program, which adds the same
//! workloads under the same IDs, to find its handler.
use std::time::Duration;

use spelter::{Bindings, Connected, Connector, Result, ResultExt, Scope, bail};
use spelter_kubernetes::{Deployment, Job, Namespace, RustImage, service, shutdown};

service!(pub Queue, "queue", 6379);

/// A client that retries an unreachable service for about sixteen seconds,
/// as real database and queue clients do, and then gives up.
#[derive(Bindings)]
pub struct Link {
    queue: Queue,
}

impl Connector for Link {
    type Client = tokio::net::TcpStream;

    async fn open(self) -> Result<Self::Client> {
        // Bound each attempt. A slow resolver must not stretch the test.
        for _ in 0..16 {
            let attempt = tokio::net::TcpStream::connect(self.queue.address());
            if let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_millis(500), attempt).await
            {
                return Ok(stream);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        bail!("queue unreachable at {}", self.queue.address())
    }
}

/// What a worker whose binding never connects is given.
#[derive(Bindings)]
pub struct Unreachable {
    _queue: Connected<Link>,
}

spelter::declare! {
    /// A worker whose binding never connects.
    pub Consumer: Deployment<Unreachable> = Deployment::new("consumer").handler(wait).build(image());
    /// A worker with no bindings that runs until it is stopped.
    pub Idle: Deployment<()> = Deployment::new("idle").handler(idle).build(image());
    /// A job with no bindings that says hello and finishes.
    pub Hello: Job<()> = Job::new("hello").handler(hello).build(image());
    /// [`probe`], as a job.
    pub Probe: Job<()> = Job::new("probe").handler(probe).build(image());
    /// A job whose pod never reaches its handler: the program body reads a
    /// file the image does not have, see [`stack`].
    pub Faulty: Job<()> = Job::new("faulty").handler(hello).build(image());
}

async fn wait(_: Unreachable) -> Result<()> {
    shutdown().await;
    Ok(())
}

async fn idle(_: ()) -> Result<()> {
    println!("idle and running");
    shutdown().await;
    Ok(())
}

async fn hello(_: ()) -> Result<()> {
    println!("hello from the image");
    Ok(())
}

/// Write a temporary file, then make an HTTPS request to the API server
/// that trusts only the image's system roots. The pod has no API token or
/// mounted cluster CA.
pub async fn probe(_: ()) -> Result<()> {
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let path = std::env::temp_dir().join("spelter-probe");
    std::fs::write(&path, b"scratch")?;
    if std::fs::read(&path)? != b"scratch" {
        bail!("the temporary file did not keep its contents");
    }
    println!("wrote {}", path.display());

    let mut roots = rustls::RootCertStore::empty();
    let (added, _) =
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if added == 0 {
        bail!("the image has no system roots");
    }
    // The image build enables only ring, which the builder then selects.
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let host = "kubernetes.default.svc";
    let stream = tokio::net::TcpStream::connect((host, 443)).await?;
    let name = rustls::pki_types::ServerName::try_from(host)?;
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await?;
    tls.write_all(
        format!("GET /version HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await?;
    let mut response = String::new();
    tls.read_to_string(&mut response).await.ok();
    if !response.starts_with("HTTP/1.1 200") || !response.contains("gitVersion") {
        bail!("unexpected response from {host}");
    }
    println!("verified https://{host} with {added} system roots");
    Ok(())
}

/// The image the tests build from this package. The probe uses ring, which
/// compiles C. On x86-64 Linux the host gcc can build its freestanding C
/// for musl.
pub fn image() -> RustImage {
    RustImage::new()
        .binary("kubernetes-fixture")
        .package("kubernetes-fixture")
        .linker("rust-lld")
        .c_compiler("gcc")
}

/// Every workload the tests run from this image, as they add it.
pub async fn stack(cx: Scope) -> Result<()> {
    let ns = Namespace::existing(&cx, "fixture");
    ns.existing_service("queue", 6379)?;
    ns.add(Consumer);
    ns.add(Idle);
    ns.add(Hello);
    ns.add(Probe);
    ns.add(Faulty);
    // A program body that reads a file fails where the file is missing,
    // as in the image, before the pod finds its handler. Only the faulty
    // job's pod meets this.
    if std::env::var(spelter::FUNCTION_ENV).as_deref() == Ok("faulty") {
        std::fs::read_to_string("/etc/faulty.toml").context("reading /etc/faulty.toml")?;
    }
    Ok(())
}
