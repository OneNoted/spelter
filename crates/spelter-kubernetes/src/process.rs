//! Run multiple typed workloads from one image. The process name and the
//! binding type are shared by the pod declaration and the runtime dispatcher.
pub(crate) mod table;
use crate::{Pod, connect};
use spelter::{Bindings, Result, bail};
use std::{future::Future, path::PathBuf, pin::Pin, task::Poll};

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
    /// The workload name and first argument of the executable.
    const NAME: &'static str;

    /// Set automatically for a Server. Zero denotes a non-HTTP process.
    #[doc(hidden)]
    const SERVICE_PORT: u16 = 0;

    /// Called only in the pod, after connecting the bindings.
    fn run(self) -> impl Future<Output = Result<()>>;

    /// Set defaults when running this process as a Deployment, before
    /// any stage-specific choices such as replica count.
    #[cfg(feature = "deploy")]
    fn configure(deployment: crate::Deployment) -> crate::Deployment {
        deployment
    }
}

/// A network process. Consumers bind [Service](crate::Service) parameterized
/// by this type and receive its address, never its credentials. The process
/// dispatcher and the Kubernetes Service share one name and port.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no Kubernetes service endpoint",
    note = "implement Server for a Rust service or use service! for an external endpoint"
)]
pub trait Server: Bindings<Pod> {
    /// Service DNS label and process name.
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

    #[cfg(feature = "deploy")]
    fn configure(deployment: crate::Deployment) -> crate::Deployment {
        let deployment = deployment.port(S::PORT);
        match S::READINESS {
            Some(path) => deployment.readiness(path),
            None => deployment,
        }
    }
}

type Run = Pin<Box<dyn Future<Output = Result<()>>>>;

/// Declare the processes the binary can run and select one by its first
/// argument. With `--help` list names without connecting to any services.
///
/// ```no_run
/// # use spelter_kubernetes::Process;
/// # #[derive(spelter::Bindings)] struct Api {}
/// # impl Process for Api {
/// #     const NAME: &'static str = "api";
/// #     async fn run(self) -> spelter::Result<()> { Ok(()) }
/// # }
/// # #[derive(spelter::Bindings)] struct Migration {}
/// # impl Process for Migration {
/// #     const NAME: &'static str = "migration";
/// #     async fn run(self) -> spelter::Result<()> { Ok(()) }
/// # }
/// async fn run() -> spelter::Result<()> {
///     spelter_kubernetes::dispatch!(Api, Migration).await
/// }
/// ```
///
/// Planning reads the same table in the compiled Linux image. Each typed
/// workload must have an entry with its name, port and binding declaration.
#[macro_export]
macro_rules! dispatch {
    ($($process:ty),+ $(,)?) => {{
        use $crate::__private::BindingContract as __Contract;
        const TABLE: __Contract = __Contract::Group(&[
            $(__Contract::Group(&[
                __Contract::Label(<$process as $crate::Process>::NAME),
                __Contract::Number(<$process as $crate::Process>::SERVICE_PORT as u64),
                <$process as $crate::__private::Bindings<$crate::Pod>>::CONTRACT,
            ]),)+
        ]);
        // A read-only data section with byte alignment, shared by the runtime
        // and the host. It contains neither pointers nor executable code.
        #[cfg_attr(all(target_os = "linux", target_env = "musl"),
            unsafe(link_section = ".spelter.processes.v1"))]
        #[used]
        static PROCESSES: [u8; $crate::__private::length(TABLE)] =
            $crate::__private::bytes(TABLE);

        $crate::__private::dispatch_table(
            &PROCESSES,
            [$($crate::__private::Entry::of::<$process>()),+],
        )
    }};
}

#[doc(hidden)]
pub struct Entry(fn() -> Run);

impl Entry {
    pub fn of<P: Process>() -> Self {
        Self(|| Box::pin(start::<P>()))
    }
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

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Descriptor {
    pub name: String,
    pub port: u16,
    pub bindings: serde_json::Value,
}

impl Descriptor {
    #[cfg(feature = "deploy")]
    pub fn of<P: Process>() -> Self {
        Self {
            name: P::NAME.into(),
            port: P::SERVICE_PORT,
            bindings: serde_json::to_value(P::CONTRACT).expect("serializable binding contract"),
        }
    }

    /// Follow the common field names in derived contracts. A custom
    /// contract can be opaque, so stop at the last identifiable field.
    #[cfg(feature = "deploy")]
    pub fn mismatch(&self, compiled: &Self) -> String {
        fn field(value: &serde_json::Value) -> Option<(&str, &serde_json::Value)> {
            let [name, ty, inner] = value.as_array()?.as_slice() else {
                return None;
            };
            let name = name.as_str()?;
            (ty.is_string()
                && !name.is_empty()
                && name.chars().all(|c| c.is_alphanumeric() || c == '_'))
            .then_some((name, inner))
        }
        let mut path = self.name.clone();
        let (mut expected, mut found) = (&self.bindings, &compiled.bindings);
        while let (Some(left), Some(right)) = (expected[1].as_array(), found[1].as_array()) {
            let Some(i) = (0..left.len().max(right.len())).find(|&i| left.get(i) != right.get(i))
            else {
                break;
            };
            let a = left.get(i).and_then(field);
            let b = right.get(i).and_then(field);
            let Some((name, _)) = a.or(b) else {
                break;
            };
            path.push('.');
            path.push_str(name);
            match (a, b) {
                (Some((_, l)), Some((rname, r))) if rname == name => (expected, found) = (l, r),
                _ => break,
            }
        }
        path
    }

    pub fn parse(table: &[u8]) -> Result<Vec<Self>> {
        let entries: Vec<(String, u16, serde_json::Value)> = serde_json::from_slice(table)
            .map_err(|_| spelter::Error::invalid("invalid Spelter process table"))?;
        let mut names = std::collections::BTreeSet::new();
        entries
            .into_iter()
            .map(|(name, port, bindings)| {
                if name.is_empty()
                    || name.starts_with('-')
                    || name.chars().any(char::is_control)
                    || !names.insert(name.clone())
                {
                    bail!("invalid or duplicate Kubernetes process name {name:?}");
                }
                Ok(Self {
                    name,
                    port,
                    bindings,
                })
            })
            .collect()
    }
}

#[doc(hidden)]
pub async fn dispatch_table(
    table: &'static [u8],
    entries: impl IntoIterator<Item = Entry>,
) -> Result<()> {
    let command = std::env::args().nth(1).unwrap_or_default();
    if command == READY_PROBE {
        // Checked by kubelet every probe period. Keep it to one stat call.
        let ready = std::env::var_os(READY_FILE).is_some_and(|path| PathBuf::from(path).exists());
        return if ready { Ok(()) } else { bail!("not ready") };
    }
    let processes = Descriptor::parse(table)?;
    let count = processes.len();
    let commands = processes
        .into_iter()
        .map(|p| p.name)
        .zip(entries)
        .collect::<std::collections::BTreeMap<_, _>>();
    if commands.len() != count {
        bail!("incomplete process dispatcher");
    }
    if let Some(Entry(start)) = commands.get(&command) {
        eprintln!("Starting {command}");
        return start().await;
    }
    let names = commands.into_keys().collect::<Vec<_>>().join(", ");
    if command == "--help" {
        println!("Available processes  {names}");
        return Ok(());
    }
    bail!("expected a process name from [{names}]")
}

#[cfg(feature = "deploy")]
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
