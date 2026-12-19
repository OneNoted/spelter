use std::time::Duration;

use spelter::{Bindings, Connected, Connector, Result, ResultExt, Scope, bail};
use spelter_kubernetes::{Deployment, Job, Namespace, RustImage, service, shutdown};

service!(pub Queue, "queue", 6379);

#[derive(Bindings)]
pub struct Link {
    queue: Queue,
}

impl Connector for Link {
    type Client = tokio::net::TcpStream;

    async fn open(self) -> Result<Self::Client> {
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

#[derive(Bindings)]
pub struct Unreachable {
    _queue: Connected<Link>,
}

spelter::declare! {
    pub Consumer: Deployment<Unreachable> = Deployment::new("consumer").handler(wait).build(image());
    pub Idle: Deployment<()> = Deployment::new("idle").handler(idle).build(image());
    pub Hello: Job<()> = Job::new("hello").handler(hello).build(image());
    pub Probe: Job<()> = Job::new("probe").handler(probe).build(image());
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

pub fn image() -> RustImage {
    RustImage::new()
        .binary("kubernetes-fixture")
        .package("kubernetes-fixture")
        .linker("rust-lld")
        .c_compiler("gcc")
}

pub async fn stack(cx: Scope) -> Result<()> {
    let ns = Namespace::existing(&cx, "fixture");
    ns.existing_service("queue", 6379)?;
    ns.add(Consumer);
    ns.add(Idle);
    ns.add(Hello);
    ns.add(Probe);
    ns.add(Faulty);
    if std::env::var(spelter::FUNCTION_ENV).as_deref() == Ok("faulty") {
        std::fs::read_to_string("/etc/faulty.toml").context("reading /etc/faulty.toml")?;
    }
    Ok(())
}
