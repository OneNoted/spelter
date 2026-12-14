//! A private AWS Emulator for local development and integration tests.
//! Only child processes receive its SDK settings. Concurrent tests can
//! run with separate accounts, trust roots, state and ports.

use std::{env, net::Ipv4Addr, path::Path, process::Stdio, sync::Arc, time::Duration};

use spelter::{App, Dev, DevTarget, Error, Result, ResultExt};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, Command},
    time::{sleep, timeout},
};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        self, ClientConfig, RootCertStore,
        pki_types::{CertificateDer, ServerName, pem::PemObject},
    },
};

/// Load the private SDK configuration supplied by [`Emulator::command`].
/// Refuse to run a local integration test against a regular AWS account.
pub async fn config() -> Result<aws_config::SdkConfig> {
    let url = env::var("AWS_ENDPOINT_URL")
        .context("start a private emulator with dev or scripts/aws-local")?;
    let endpoint = url.parse::<axum::http::Uri>()?;
    if endpoint.scheme_str() != Some("https")
        || endpoint.host() != Some("127.0.0.1")
        || endpoint.port_u16().is_none()
        || endpoint
            .authority()
            .is_some_and(|a| a.as_str().contains('@'))
    {
        return Err(Error::invalid(
            "expected an AWS Emulator HTTPS endpoint on a loopback port",
        ));
    }
    Ok(aws_config::defaults(aws_config::BehaviorVersion::latest())
        .endpoint_url(url)
        .load()
        .await)
}

/// A running emulator. Dropping the handle stops it and removes its state.
/// Use [`Emulator::command`] to run the program under test.
pub struct Emulator {
    server: Child,
    home: TempDir,
    port: u16,
}

fn isolated(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    for (name, _) in env::vars_os() {
        let key = name.to_string_lossy();
        if key.starts_with("AWS_") || key.starts_with("SPELTER_") || key.starts_with("EMULATOR_") {
            command.env_remove(name);
        }
    }
    command.kill_on_drop(true);
    command
}

async fn healthy(port: u16, ca: &Path) -> Result<bool> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file(ca)?)?;
    let tls = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    let mut stream = TlsConnector::from(Arc::new(tls))
        .connect(ServerName::from(Ipv4Addr::LOCALHOST), socket)
        .await?;
    stream
        .write_all(b"GET /__admin/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await?;
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status).await?;
    Ok(status.split_whitespace().nth(1) == Some("200"))
}

async fn ready(home: &Path) -> Result<u16> {
    let root = home.join(".aws/emulator");
    loop {
        if root.is_dir() {
            for entry in std::fs::read_dir(&root)? {
                let folder = entry?.path();
                let Some(port) = folder
                    .file_name()
                    .and_then(|v| v.to_str())
                    .and_then(|s| s.parse::<u16>().ok())
                else {
                    continue;
                };
                if folder.join("emulator_credentials").is_file()
                    && folder.join("config").is_file()
                    && matches!(
                        timeout(
                            Duration::from_secs(2),
                            healthy(port, &folder.join("ca.pem"))
                        )
                        .await,
                        Ok(Ok(true))
                    )
                {
                    return Ok(port);
                }
            }
        }
        sleep(Duration::from_millis(150)).await;
    }
}

impl Emulator {
    /// Start the installed AWS Emulator on a free loopback port. Override
    /// the executable with `AWS_EMULATOR_BIN`.
    pub async fn start() -> Result<Self> {
        let home = tempfile::Builder::new().prefix("spelter-aws-").tempdir()?;
        let bin = env::var_os("AWS_EMULATOR_BIN").unwrap_or_else(|| "aws-emulator".into());
        let mut server = isolated(bin)
            .args(["--bind", "127.0.0.1", "--port", "0", "--telemetry", "off"])
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .context("starting AWS Emulator. Install aws-emulator or set AWS_EMULATOR_BIN")?;
        let port = tokio::select! {
            result = timeout(Duration::from_secs(60), ready(home.path())) =>
                result.context("AWS Emulator did not become ready in 60 seconds")??,
            status = server.wait() => return Err(Error::msg(format!("AWS Emulator exited during startup with {}",status?))),
        };
        std::fs::write(home.path().join("bootstrap"), b"#!/bin/sh\nexit 1\n")?;
        Ok(Self { server, home, port })
    }

    /// Configure a child with the SDK profile, TLS certificate and state
    /// directory of this emulator. The parent environment stays unchanged.
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let home = self.home.path();
        let config = home.join(".aws/emulator").join(self.port.to_string());
        let mut child = isolated(program);
        child
            .env(
                "AWS_ENDPOINT_URL",
                format!("https://127.0.0.1:{}", self.port),
            )
            .env("AWS_CONFIG_FILE", config.join("config"))
            .env(
                "AWS_SHARED_CREDENTIALS_FILE",
                config.join("emulator_credentials"),
            )
            .env("AWS_CA_BUNDLE", config.join("ca.pem"))
            .env("SSL_CERT_FILE", config.join("ca.pem"))
            .env("AWS_REGION", "us-east-1")
            .env("AWS_PROFILE", "default")
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .env("NO_PROXY", "localhost,127.0.0.1")
            .env("SPELTER_DIR", home.join("spelter"))
            .env("SPELTER_DEV_BOOTSTRAP", home.join("bootstrap"));
        child
    }

    async fn run(&mut self, command: &mut Command) -> Result<()> {
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().context("starting the local command")?;
        #[cfg(unix)]
        let group = child
            .id()
            .and_then(|id| rustix::process::Pid::from_raw(id as i32));
        let result = tokio::select! {
            status = child.wait() => match status? {
                s if s.success() => Ok(()),
                s => Err(Error::msg(format!("local command exited with {s}"))),
            },
            status = self.server.wait() => Err(Error::msg(format!("AWS Emulator stopped with {}",status?))),
            signal = shutdown() => signal,
        };
        #[cfg(unix)]
        if let Some(group) = group {
            use rustix::process::{Signal, kill_process_group};
            let _ = kill_process_group(group, Signal::TERM);
            if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
                let _ = kill_process_group(group, Signal::KILL);
            }
        }
        let _ = child.kill().await;
        let _ = self.server.kill().await;
        result
    }
}

async fn shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => (),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

pub(crate) async fn dev(app: &App, dev: Dev) -> Result<()> {
    let (program, args) = match dev.target {
        DevTarget::Prepare { .. } => {
            return Err(Error::invalid(
                "--prepare is only available for local Workers",
            ));
        }
        DevTarget::Stack { function, port } => {
            if env::var_os("SPELTER_DEV_BOOTSTRAP").is_some() {
                return crate::lambda::testing::serve_stack(
                    app,
                    function.as_deref(),
                    &dev.stage,
                    port,
                )
                .await
                .map_err(|error| Error::msg(error.to_string()));
            }
            // Re-enter the CLI under the emulator's SDK and trust settings.
            (
                env::current_exe()?.into_os_string(),
                env::args_os().skip(1).collect(),
            )
        }
        DevTarget::Command { program, args } => (program, args),
    };
    let mut emulator = tokio::select! {
        result = Emulator::start() => result?,
        signal = shutdown() => return signal,
    };
    let mut command = emulator.command(program);
    command.args(args);
    command
        .env("SPELTER_STAGE", &dev.stage)
        .env("SPELTER_TEST_STAGE", &dev.stage);
    emulator.run(&mut command).await
}
