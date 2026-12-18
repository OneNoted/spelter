//! `Website` as a Worker module sees it. Built to run on Cloudflare, a
//! program whose `main` returns a `Website` is only its Worker: the
//! module runs `main`, and the site's program declares the Worker so
//! that the module finds its handlers. Everything about deploying it is
//! left out of this build, as `--cfg spelter_function` leaves out the
//! deployer.

use std::path::PathBuf;
use std::process::{ExitCode, Termination};
use std::sync::Arc;

use spelter::{App, Bindings, Declare, Outputs, Scope, Stack};

use crate::worker::Worker;

type AddWorker = Arc<dyn Fn(&Scope) + Send + Sync>;

/// A Rust Worker with an optional production domain. See the deploying
/// build's documentation.
pub struct Website {
    stack: String,
    worker: AddWorker,
}

impl Website {
    pub fn new<D, B>(stack: &str, _domain: &str, worker: D) -> Self
    where
        D: Declare<Resource = Worker<B>> + Clone + Send + Sync + 'static,
        B: Bindings<Worker> + spelter::Keeps<crate::CarriedByARelease>,
    {
        Self::private(stack, worker)
    }

    pub fn private<D, B>(stack: &str, worker: D) -> Self
    where
        D: Declare<Resource = Worker<B>> + Clone + Send + Sync + 'static,
        B: Bindings<Worker> + spelter::Keeps<crate::CarriedByARelease>,
    {
        Website {
            stack: stack.into(),
            worker: Arc::new(move |cx: &Scope| {
                cx.add(worker.clone());
            }),
        }
    }

    pub fn state_d1(self, _: &str) -> Self {
        self
    }

    pub fn logs(self, _: bool) -> Self {
        self
    }

    pub fn preview_stages(self, _: &str) -> Self {
        self
    }

    pub fn build(self, _: WorkerBuild) -> Self {
        self
    }

    pub fn profile(self, _: &str) -> Self {
        self
    }

    pub fn assets(self, _: impl Into<PathBuf>) -> Self {
        self
    }

    pub fn browser(self, _: BrowserWasm) -> Self {
        self
    }

    pub fn compatibility_date(self, _: &str) -> Self {
        self
    }

    pub fn cpu_ms(self, _: u32) -> Self {
        self
    }

    pub fn subrequests(self, _: u32) -> Self {
        self
    }

    pub fn app(self) -> App {
        let worker = self.worker;
        Stack::new(self.stack).program(move |cx| {
            worker(&cx);
            std::future::ready(Ok(Outputs::default()))
        })
    }
}

impl Termination for Website {
    fn report(self) -> ExitCode {
        self.app().main()
    }
}

/// How a `Website` is built. The Worker module needs none of it.
#[derive(Clone, Default)]
pub struct WorkerBuild;

impl WorkerBuild {
    pub fn rust() -> Self {
        WorkerBuild
    }

    pub fn cwd(self, _: impl Into<PathBuf>) -> Self {
        self
    }

    pub fn profile(self, _: &str) -> Self {
        self
    }

    pub fn browser(self, _: BrowserWasm) -> Self {
        self
    }

    pub fn command(self, _: &str, _: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self
    }

    pub fn assets(self, _: impl Into<PathBuf>) -> Self {
        self
    }
}

/// A browser crate published with a `Website`'s assets.
#[derive(Clone)]
pub struct BrowserWasm;

impl BrowserWasm {
    pub fn new(_: &str, _: impl Into<PathBuf>) -> Self {
        BrowserWasm
    }

    pub fn feature(self, _: &str) -> Self {
        self
    }
}
