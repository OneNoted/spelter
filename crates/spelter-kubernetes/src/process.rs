//! Typed processes. The program that declares a workload is the program
//! its pod runs, and the pod finds its process the way the program declared it.
use crate::{Pod, connect};
use spelter::{Bindings, Result, bail};
use std::{future::Future, path::PathBuf, task::Poll};

/// The provider sets this to a file on a pod volume for workers without a
/// port. The runtime creates the file once the process is running.
pub(crate) const READY_FILE: &str = "SPELTER_READY";
/// The argument of the exec readiness probe that checks the file.
pub(crate) const READY_PROBE: &str = "--spelter-ready";

/// Use as a graceful shutdown future for HTTP servers and consumers.
/// On a cluster this receives SIGTERM. A process that cannot listen for
/// signals starts draining immediately and reports the startup error.
pub async fn shutdown() {
    if let Err(error) = spelter::shutdown_signal().await {
        eprintln!("Cannot listen for shutdown signals: {error}");
    }
}

/// Implement this on the type holding the workload's clients. Use the same
/// type with `image.deployment::<T>()`, `image.job::<T>()` or `image.cron_job::<T>()`.
///
/// Deployed from a `RustImage` build without a port, the
/// process is ready once its bindings connect and `run` has started.
pub trait Process: Bindings<Pod> {
    /// The workload's name.
    const NAME: &'static str;

    /// Set automatically for a Server. Zero denotes a non-HTTP process.
    #[doc(hidden)]
    const SERVICE_PORT: u16 = 0;

    /// Called only in the pod, after connecting the bindings.
    fn run(self) -> impl Future<Output = Result<()>>;

    /// Set defaults when running this process as a Deployment, before
    /// any stage-specific choices such as replica count.
    fn configure(deployment: crate::Deployment) -> crate::Deployment {
        deployment
    }
}

/// A network process. Consumers bind [Service](crate::Service) parameterized
/// by this type and receive its address, never its credentials. The process
/// and its Kubernetes Service share one name and port.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no Kubernetes service endpoint",
    note = "implement Server for a Rust service or use service! for an external endpoint"
)]
pub trait Server: Bindings<Pod> {
    /// Service DNS label and workload name.
    const SERVICE: &'static str;
    const PORT: u16;
    /// Optional HTTP readiness path. Defaults to a TCP check.
    const READINESS: Option<&'static str> = None;

    fn serve(self) -> impl Future<Output = Result<()>>;
}

impl<S: Server> Process for S {
    const NAME: &'static str = S::SERVICE;
    const SERVICE_PORT: u16 = S::PORT;

    fn run(self) -> impl Future<Output = Result<()>> {
        self.serve()
    }

    fn configure(deployment: crate::Deployment) -> crate::Deployment {
        let deployment = deployment.port(S::PORT);
        match S::READINESS {
            Some(path) => deployment.readiness(path),
            None => deployment,
        }
    }
}

/// What a pod runs for the typed process `P`: the readiness check when
/// kubelet asks for it, otherwise the process. The provider tells the pod
/// which workload it is, and the program finds this the way it declared it.
pub(crate) fn run<P: Process>() -> spelter::Run {
    Box::new(|| {
        Box::pin(async {
            if std::env::args().nth(1).as_deref() == Some(READY_PROBE) {
                // Checked by kubelet every probe period. Keep it to one stat call.
                let ready =
                    std::env::var_os(READY_FILE).is_some_and(|path| PathBuf::from(path).exists());
                return if ready { Ok(()) } else { bail!("not ready") };
            }
            eprintln!("Starting {}", P::NAME);
            start::<P>().await
        })
    })
}

/// Connect the bindings, then mark the process ready once its own code
/// is running, that is after the first poll that did not finish it.
async fn start<P: Process>() -> Result<()> {
    let mut ready = std::env::var_os(READY_FILE).map(PathBuf::from);
    // The volume outlives a container restart. Never reuse a stale mark.
    if let Some(path) = &ready
        && let Err(error) = std::fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error.into());
    }
    let process = connect::<P>().await?;
    let mut run = std::pin::pin!(process.run());
    std::future::poll_fn(|cx| {
        let poll = run.as_mut().poll(cx);
        if poll.is_pending()
            && let Some(path) = ready.take()
            && let Err(error) = std::fs::write(path, b"")
        {
            return Poll::Ready(Err(error.into()));
        }
        poll
    })
    .await
}

impl crate::Image {
    /// Run a Rust process as a Deployment, with its typed clients.
    pub fn deployment<P: Process>(&self) -> crate::Deployment {
        P::configure(crate::Deployment::new(P::NAME, self).process::<P>())
    }
    /// Run a Rust process to completion, for example a database migration.
    pub fn job<P: Process>(&self) -> crate::Job {
        crate::Job::new(P::NAME, self).process::<P>()
    }
    /// Run a Rust process on a schedule.
    pub fn cron_job<P: Process>(&self, schedule: impl Into<String>) -> crate::CronJob {
        crate::CronJob::new(P::NAME, self, schedule).process::<P>()
    }
}
