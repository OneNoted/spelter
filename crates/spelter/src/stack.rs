//! The stack: a program that declares resources, deployed as a unit.

use std::collections::BTreeMap;
use std::future::Future;
use std::process::ExitCode;
use std::sync::Arc;

use futures::future::LocalBoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::engine::{Desired, Engine, Reporter, Silent};
use crate::error::{Error, Result, ResultExt};
use crate::output::Template;
use crate::plan::{Action, Plan};
use crate::provider::{ProviderSet, Providers};
use crate::scope::{Phase, Scope};
use crate::state::{LocalState, ResourceState, StateStore};

/// Set in a deployed function's environment to its fully qualified name.
/// A program that finds it runs that function instead of the CLI.
pub const FUNCTION_ENV: &str = "SPELTER_FUNCTION";
/// Selects the stage. Also set in a deployed function's environment.
pub const STAGE_ENV: &str = "SPELTER_STAGE";

type Program<P> = Box<dyn Fn(Scope<P>) -> LocalBoxFuture<'static, Result<Template>>>;

/// The starting point of every spelter program.
///
/// ```no_run
/// use std::process::ExitCode;
/// use spelter::prelude::*;
///
/// fn main() -> ExitCode {
///     Stack::new("my-app")
///         .program(|cx| async move {
///             // declare resources on `cx` here
///             let _ = cx;
///             Ok(outputs! {})
///         })
///         .main()
/// }
/// ```
///
/// Run the binary with `deploy`, `plan` or `destroy`.
///
/// `P` is the stack's providers. A new stack has none, so nothing can be
/// declared on it until [`Stack::providers`] is called; a resource whose
/// provider is missing does not compile.
pub struct Stack<P = ()> {
    name: String,
    providers: P,
    state: Option<Arc<dyn StateStore>>,
}

impl Stack<()> {
    /// A stack with this name. The name scopes state and is the first part
    /// of every physical name.
    pub fn new(name: impl Into<String>) -> Self {
        Stack {
            name: name.into(),
            providers: (),
            state: None,
        }
    }
}

impl<P: ProviderSet> Stack<P> {
    /// What this stack deploys with: a cloud's provider, or several
    /// combined with [`providers!`](crate::providers).
    pub fn providers<Q: ProviderSet>(self, providers: Q) -> Stack<Q> {
        Stack {
            name: self.name,
            providers,
            state: self.state,
        }
    }

    /// Keep state in this store instead of on the local disk.
    pub fn state(mut self, store: impl StateStore) -> Self {
        self.state = Some(Arc::new(store));
        self
    }

    /// The program: an async function that declares resources on the scope
    /// it is given and returns the stack's outputs.
    ///
    /// It runs on every deploy to collect what should exist, and again
    /// inside each deployed function, so keep it to declarations.
    pub fn program<F, Fut, O>(self, program: F) -> App<P>
    where
        F: Fn(Scope<P>) -> Fut + 'static,
        Fut: Future<Output = Result<O>> + 'static,
        O: Serialize + 'static,
    {
        let program: Program<P> = Box::new(move |scope| {
            let future = program(scope);
            Box::pin(async move {
                let outputs = future.await?;
                Template::capture(&outputs).context("serializing the stack outputs")
            })
        });
        let mut registry = Providers::new();
        self.providers.register(&mut registry);
        App {
            name: self.name,
            providers: Arc::new(self.providers),
            registry,
            state: self
                .state
                .unwrap_or_else(|| Arc::new(LocalState::from_env())),
            program,
        }
    }
}

/// How to run an operation on a stack.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// The stage to target. Defaults to `$SPELTER_STAGE`, then `dev_$USER`.
    pub stage: Option<String>,
    /// Take over resources that exist but were not created by this stack.
    pub adopt: bool,
}

impl Options {
    /// Options targeting this stage.
    pub fn stage(stage: impl Into<String>) -> Self {
        Options {
            stage: Some(stage.into()),
            adopt: false,
        }
    }
}

/// What a deploy or destroy did.
#[derive(Clone, Debug)]
pub struct Deployment {
    /// The stage that was deployed.
    pub stage: String,
    /// The outputs the program returned, resolved.
    pub outputs: Value,
    /// The attributes of every declared resource, by fully qualified name.
    pub resources: BTreeMap<String, Value>,
    /// What was done to each resource, in the order it finished.
    pub changes: Vec<(String, Action)>,
}

impl Deployment {
    /// One stack output, deserialized.
    pub fn output<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let value = self
            .outputs
            .get(name)
            .ok_or_else(|| Error::msg(format!("the stack has no output named {name:?}")))?;
        serde_json::from_value(value.clone())
            .with_context(|| format!("reading the stack output {name:?}"))
    }

    /// What was done to one resource. `None` if it was not touched.
    pub fn action(&self, fqn: &str) -> Option<Action> {
        self.changes
            .iter()
            .find(|(name, _)| name == fqn)
            .map(|(_, action)| *action)
    }
}

/// A stack with its program: everything needed to plan, deploy and destroy.
pub struct App<P = ()> {
    name: String,
    providers: Arc<P>,
    registry: Providers,
    state: Arc<dyn StateStore>,
    program: Program<P>,
}

fn validate_name(kind: &str, name: &str, allow_upper: bool) -> Result<()> {
    let allowed = |c: char| {
        c.is_ascii_digit() || c.is_ascii_lowercase() || (allow_upper && c.is_ascii_uppercase())
    };
    let first_ok = name.chars().next().is_some_and(allowed);
    let rest_ok = name.chars().all(|c| allowed(c) || c == '-' || c == '_');
    if first_ok && rest_ok {
        return Ok(());
    }
    let letters = if allow_upper {
        "letters"
    } else {
        "lowercase letters"
    };
    Err(Error::msg(format!(
        "invalid {kind} name {name:?}: use {letters}, digits, '-' and '_', starting with a letter or digit"
    )))
}

/// The stage to use when none was given: `$SPELTER_STAGE`, else
/// `dev_$USER`, so every developer gets a sandbox of their own.
fn default_stage() -> String {
    if let Ok(stage) = std::env::var(STAGE_ENV)
        && !stage.is_empty()
    {
        return stage;
    }
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let user: String = user
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if user.is_empty() {
        "dev_unknown".to_string()
    } else {
        format!("dev_{user}")
    }
}

impl<P: ProviderSet> App<P> {
    /// The name of the stack.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The stage an operation with these options targets.
    pub fn stage(&self, options: &Options) -> Result<String> {
        let stage = options.stage.clone().unwrap_or_else(default_stage);
        validate_name("stage", &stage, false)?;
        validate_name("stack", &self.name, true)?;
        Ok(stage)
    }

    /// Run the program and collect what it declares, with the providers to
    /// manage it.
    async fn declare(&self, stage: &str) -> Result<(Desired, Providers)> {
        let scope = Scope::new(&self.name, stage, Phase::Plan, self.providers.clone());
        let outputs = (self.program)(scope.clone()).await?;
        scope.run_plan_hooks().await?;
        let (nodes, declared) = scope.take_declared()?;
        let mut providers = self.registry.clone();
        providers.fill_from(declared);
        Ok((
            Desired {
                nodes,
                outputs: Some(outputs),
            },
            providers,
        ))
    }

    fn engine<'a>(
        &'a self,
        stage: &'a str,
        providers: &'a Providers,
        options: &Options,
        reporter: &'a dyn Reporter,
    ) -> Engine<'a> {
        Engine {
            stack: &self.name,
            stage,
            providers,
            state: &*self.state,
            reporter,
            adopt: options.adopt,
        }
    }

    /// What a deploy would change.
    pub async fn plan(&self, options: &Options) -> Result<Plan> {
        let stage = self.stage(options)?;
        let (desired, providers) = self.declare(&stage).await?;
        self.engine(&stage, &providers, options, &Silent)
            .plan(&desired)
            .await
    }

    /// Make the cloud match the program.
    pub async fn deploy(&self, options: &Options) -> Result<Deployment> {
        self.deploy_with(options, &Silent).await
    }

    /// [`App::deploy`], reporting progress as it goes.
    pub async fn deploy_with(
        &self,
        options: &Options,
        reporter: &dyn Reporter,
    ) -> Result<Deployment> {
        let stage = self.stage(options)?;
        let (desired, providers) = self.declare(&stage).await?;
        let applied = self
            .engine(&stage, &providers, options, reporter)
            .apply(&desired)
            .await?;
        Ok(Deployment {
            stage,
            outputs: applied.outputs,
            resources: applied.attrs,
            changes: applied.changes,
        })
    }

    /// What a destroy would delete.
    pub async fn plan_destroy(&self, options: &Options) -> Result<Plan> {
        let stage = self.stage(options)?;
        self.engine(&stage, &self.registry, options, &Silent)
            .plan(&Desired::nothing())
            .await
    }

    /// Delete every resource of the stage, dependents first. Resources
    /// marked `retain` are forgotten and left in the cloud.
    pub async fn destroy(&self, options: &Options) -> Result<Deployment> {
        self.destroy_with(options, &Silent).await
    }

    /// [`App::destroy`], reporting progress as it goes.
    pub async fn destroy_with(
        &self,
        options: &Options,
        reporter: &dyn Reporter,
    ) -> Result<Deployment> {
        let stage = self.stage(options)?;
        let applied = self
            .engine(&stage, &self.registry, options, reporter)
            .apply(&Desired::nothing())
            .await?;
        Ok(Deployment {
            stage,
            outputs: Value::Null,
            resources: applied.attrs,
            changes: applied.changes,
        })
    }

    /// The state records of a stage.
    pub async fn resources(&self, options: &Options) -> Result<Vec<ResourceState>> {
        let stage = self.stage(options)?;
        self.state.list(&self.name, &stage).await
    }

    /// The outputs recorded by the last deploy of a stage. Secret outputs
    /// are sealed: the record holds a fingerprint, not the value.
    pub async fn outputs(&self, options: &Options) -> Result<Option<Value>> {
        let stage = self.stage(options)?;
        self.state.outputs(&self.name, &stage).await
    }

    /// The stages of this stack that have state.
    pub async fn stages(&self) -> Result<Vec<String>> {
        self.state.stages(&self.name).await
    }

    /// Run as the deployed function `function`: find its code in the
    /// program and serve until the process ends.
    pub async fn serve(&self, function: &str) -> Result<()> {
        let stage = self.stage(&Options::default())?;
        let scope = Scope::new(
            &self.name,
            &stage,
            Phase::Runtime {
                function: function.to_string(),
            },
            self.providers.clone(),
        );
        (self.program)(scope.clone()).await?;
        let Some((_, hook)) = scope.take_runtime_hook() else {
            return Err(Error::msg(format!(
                "this program does not declare a function named {function:?}"
            )));
        };
        hook().await
    }

    /// The entry point of the binary. Inside a deployed function it serves
    /// that function. Anywhere else it is the command line: `deploy`,
    /// `plan`, `destroy`, `state`, `outputs`.
    pub fn main(self) -> ExitCode {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("error: could not start the async runtime: {error}");
                return ExitCode::FAILURE;
            }
        };
        runtime.block_on(async {
            match std::env::var(FUNCTION_ENV) {
                Ok(function) if !function.is_empty() => match self.serve(&function).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => {
                        eprintln!("error: {error}");
                        ExitCode::FAILURE
                    }
                },
                _ => crate::cli::run(&self).await,
            }
        })
    }
}
