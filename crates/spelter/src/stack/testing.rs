use std::future::Future;
use std::panic::{AssertUnwindSafe, resume_unwind};

use futures::FutureExt;
use spelter_core::{Error, Result};
use spelter_engine::{ApproveAll, Silent};

use super::{App, Deployment, Options, default_stage};

/// A test stage. [`Self::run`] tears down a fresh isolated copy.
/// [`Self::deploy`] and [`Self::destroy`] manage the named stage across tests.
pub struct TestStack<'a> {
    app: &'a App,
    options: Options,
}

impl App {
    /// `SPELTER_TEST_STAGE` or `test_$USER`, independent of the deploy stage,
    /// with the stack's normal providers.
    pub fn test(&self) -> TestStack<'_> {
        TestStack {
            app: self,
            options: Options::stage(default_stage("SPELTER_TEST_STAGE", "test")),
        }
    }
}

impl TestStack<'_> {
    /// Also the prefix for isolated runs.
    #[must_use]
    pub fn stage(mut self, name: impl Into<String>) -> Self {
        self.options.stage = Some(name.into());
        self
    }

    /// Use local providers by default. Explicit remote declarations stay
    /// remote.
    #[must_use]
    pub fn local(mut self) -> Self {
        self.options.local = true;
        self
    }

    /// Repeated calls reuse its state.
    pub async fn deploy(&self) -> Result<Deployment> {
        self.app.deploy(&self.options).await
    }

    pub async fn destroy(&self) -> Result<Deployment> {
        self.app.destroy(&self.options).await
    }

    /// Deploy an isolated stage and run `check` against it. Teardown runs after
    /// success, an error or an unwinding panic. Cancellation or process death
    /// can leave the stage behind. Protection and retention still apply.
    pub async fn run<T, F, Fut>(&self, check: F) -> Result<T>
    where
        F: FnOnce(Deployment) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let prefix = self.app.stage(&self.options)?;
        let nonce = getrandom::u64().map_err(|_| Error::msg("cannot generate a test stage ID"))?;
        let stage = format!("{prefix}_{nonce:016x}");
        let mut options = self.options.clone();
        options.stage = Some(stage.clone());
        if self.app.outputs(&options).await?.is_some()
            || !self.app.resources(&options).await?.is_empty()
        {
            return Err(Error::conflict(format!(
                "test stage {stage} already exists"
            )));
        }
        let collected = self.app.collect(&stage, &options).await?;
        let engine = self.app.engine(&collected, &options, &Silent);
        let outcome = AssertUnwindSafe(async {
            let deployed = engine.deploy(&collected.document, &ApproveAll).await?;
            check(deployed.into()).await
        })
        .catch_unwind()
        .await;
        let cleanup = engine.destroy(self.app.name(), &stage, &ApproveAll).await;
        match outcome {
            Err(panic) => {
                if let Err(error) = cleanup {
                    eprintln!("cleanup of test stage {stage} failed: {error}");
                }
                resume_unwind(panic)
            }
            Ok(result) => match (result, cleanup) {
                (Ok(value), Ok(_)) => Ok(value),
                (Ok(_), Err(error)) => {
                    Err(error.context(format!("cleaning up test stage {stage}")))
                }
                (Err(error), Ok(_)) => Err(error.context(format!("test stage {stage}"))),
                (Err(error), Err(cleanup)) => Err(error.context(format!(
                    "test stage {stage} also failed to clean up: {cleanup}"
                ))),
            },
        }
    }
}
