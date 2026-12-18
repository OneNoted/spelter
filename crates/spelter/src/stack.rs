//! The stack: a program that declares resources, deployed as a unit.

use std::future::Future;
use std::process::ExitCode;
#[cfg(not(spelter_function))]
use std::sync::Arc;

use futures::future::LocalBoxFuture;
use spelter_core::{Document, Error, Result, StateStore};

use crate::scope::{Phase, Scope};
use crate::value::Outputs;

#[cfg(not(spelter_function))]
mod deploy;
#[cfg(not(spelter_function))]
pub use deploy::Deployment;
#[cfg(not(spelter_function))]
mod testing;
#[cfg(not(spelter_function))]
pub use testing::TestStack;

/// Set in a deployed function's environment to its ID. A program that
/// finds it runs that function instead of the command line.
pub const FUNCTION_ENV: &str = "SPELTER_FUNCTION";
/// Selects the stage. Also set in a deployed function's environment.
pub const STAGE_ENV: &str = "SPELTER_STAGE";

type Program = Box<dyn Fn(Scope) -> LocalBoxFuture<'static, Result<Outputs>>>;
#[cfg(not(spelter_function))]
type Provide = Box<dyn Fn(&Scope)>;
#[cfg(not(spelter_function))]
type Build = Box<dyn Fn(&str, Option<&std::path::Path>) -> Result<()>>;

#[cfg(not(spelter_function))]
enum Protection {
    Raw(crate::Secret<[u8; 32]>),
    Source(Box<dyn FnOnce() -> Arc<dyn crate::KeySource> + Send + Sync>),
}

/// Choose the stack name, providers and state store before declaring resources.
///
/// ```no_run
/// use spelter::prelude::*;
///
/// fn main() -> App {
///     Stack::new("my-app").program(|cx| async move {
///         Ok(outputs! { stage: cx.stage() })
///     })
/// }
/// ```
///
/// Run the binary with `graph`, `plan`, `deploy` or `destroy`.
pub struct Stack {
    name: String,
    #[cfg(not(spelter_function))]
    provide: Vec<Provide>,
    #[cfg(not(spelter_function))]
    state: Option<Arc<dyn StateStore>>,
    #[cfg(not(spelter_function))]
    key: Option<Protection>,
    #[cfg(not(spelter_function))]
    next: Option<Arc<dyn crate::KeySource>>,
    #[cfg(not(spelter_function))]
    conversion: Option<(String, String)>,
}

impl Stack {
    /// A stack with this name. The name scopes state and is the first part
    /// of every physical name.
    pub fn new(name: impl Into<String>) -> Self {
        Stack {
            name: name.into(),
            #[cfg(not(spelter_function))]
            provide: Vec::new(),
            #[cfg(not(spelter_function))]
            state: None,
            #[cfg(not(spelter_function))]
            key: None,
            #[cfg(not(spelter_function))]
            next: None,
            #[cfg(not(spelter_function))]
            conversion: None,
        }
    }

    /// Use this provider for the resource types it manages.
    ///
    /// A stack needs no provider handed to it: it builds each one with
    /// `Default`, from the environment, the first time one of its
    /// resources is declared. Call this to configure one yourself, for
    /// example to point it at an emulator.
    #[cfg(not(spelter_function))]
    pub fn provide<P: crate::registry::Manages>(mut self, provider: P) -> Self {
        self.provide.push(Box::new(move |scope| {
            scope.configure(Default::default(), provider.clone())
        }));
        self
    }

    /// A program built to run as a function has no use for a provider.
    #[cfg(spelter_function)]
    pub fn provide<P>(self, _: P) -> Self {
        self
    }

    /// Register the reader for a named secret without evaluating the program.
    /// Use this on the reviewing host for an external document and when a
    /// custom source must also be available during saved apply.
    pub fn provide_secret<S: crate::SecretSource>(self) -> Self {
        #[cfg(not(spelter_function))]
        {
            let mut configured = self;
            configured
                .provide
                .push(Box::new(Scope::provide_secret::<S>));
            configured
        }
        #[cfg(spelter_function)]
        self
    }

    /// Register a named provider. Select it with `resource.provider("west")`
    /// or use `scope.with_provider::<Aws>("west")` for a group of resources.
    #[cfg(not(spelter_function))]
    pub fn provide_as<P: crate::Manages>(mut self, name: impl Into<String>, provider: P) -> Self {
        let config = crate::ProviderConfig {
            local: false,
            name: Some(name.into()),
        };
        self.provide.push(Box::new(move |scope| {
            scope.configure(config.clone(), provider.clone())
        }));
        self
    }

    #[cfg(spelter_function)]
    pub fn provide_as<P>(self, _: impl Into<String>, _: P) -> Self {
        self
    }

    /// Register a named local implementation. A missing local name never
    /// falls back to the default or to a live provider.
    #[cfg(not(spelter_function))]
    pub fn provide_local_as<P: crate::Manages>(
        mut self,
        name: impl Into<String>,
        provider: P,
    ) -> Self {
        let config = crate::ProviderConfig {
            local: true,
            name: Some(name.into()),
        };
        self.provide.push(Box::new(move |scope| {
            scope.configure(config.clone(), provider.clone())
        }));
        self
    }

    #[cfg(spelter_function)]
    pub fn provide_local_as<P>(self, _: impl Into<String>, _: P) -> Self {
        self
    }

    /// Register the local implementation for a provider's resources.
    /// Use `.local()` on a resource or scope to select it.
    #[cfg(not(spelter_function))]
    pub fn provide_local<P: crate::registry::Manages>(mut self, provider: P) -> Self {
        self.provide
            .push(Box::new(move |scope| scope.provide_local(provider.clone())));
        self
    }

    /// Local providers are used only during deployment.
    #[cfg(spelter_function)]
    pub fn provide_local<P>(self, _: P) -> Self {
        self
    }

    /// Wrap stage keys with a random 32-byte key. Use the original key for `state protect` on legacy state.
    /// Keep it outside the state directory and supply it on each deployment.
    pub fn state_key(mut self, key: crate::Secret<[u8; 32]>) -> Self {
        #[cfg(not(spelter_function))]
        {
            self.key = Some(Protection::Raw(key));
        }
        #[cfg(spelter_function)]
        {
            let _ = (&mut self, key);
        }
        self
    }

    pub fn temporarily_allow_state_protection(
        self,
        stage: impl Into<String>,
        digest: impl Into<String>,
    ) -> Self {
        #[cfg(not(spelter_function))]
        return Self {
            conversion: Some((stage.into(), digest.into())),
            ..self
        };
        #[cfg(spelter_function)]
        {
            let _ = (stage, digest);
            self
        }
    }

    /// Protect this stack with a client-side stage key service.
    #[cfg(not(spelter_function))]
    pub fn key_source(self, source: impl crate::KeySource) -> Self {
        self.key_source_with(move || source)
    }

    #[cfg(not(spelter_function))]
    pub fn key_source_with<S: crate::KeySource>(
        mut self,
        make: impl FnOnce() -> S + Send + Sync + 'static,
    ) -> Self {
        self.key = Some(Protection::Source(Box::new(move || Arc::new(make()))));
        self
    }

    #[cfg(spelter_function)]
    pub fn key_source_with<S>(self, _: impl FnOnce() -> S) -> Self {
        self
    }

    #[cfg(spelter_function)]
    pub fn key_source<T>(self, _: T) -> Self {
        self
    }

    /// Read the wrapping passphrase from a named secret only when needed.
    pub fn state_passphrase<S: crate::SecretSource>(self) -> Self {
        #[cfg(not(spelter_function))]
        return self.key_source_with(|| {
            crate::LocalKey::passphrase(|| S::read().map(crate::Secret::into_exposed))
        });
        #[cfg(spelter_function)]
        self
    }

    /// Read the wrapping passphrase from the environment or selected .env file.
    pub fn state_passphrase_env(self, name: impl Into<String>) -> Self {
        #[cfg(not(spelter_function))]
        {
            let name = name.into();
            self.key_source_with(move || {
                crate::LocalKey::passphrase(move || {
                    crate::lookup_secret(&name).map(crate::Secret::into_exposed)
                })
            })
        }
        #[cfg(spelter_function)]
        {
            let _ = name;
            self
        }
    }

    /// Destination for the explicit `state rewrap` command only.
    #[cfg(not(spelter_function))]
    pub fn next_key_source(mut self, source: impl crate::KeySource) -> Self {
        self.next = Some(Arc::new(source));
        self
    }

    #[cfg(spelter_function)]
    pub fn next_key_source<T>(self, _: T) -> Self {
        self
    }

    /// Keep state in this store instead of on the local disk.
    pub fn state(mut self, store: impl StateStore) -> Self {
        #[cfg(not(spelter_function))]
        {
            self.state = Some(Arc::new(store));
        }
        #[cfg(spelter_function)]
        {
            let _ = (&mut self, store);
        }
        self
    }

    /// The program: an async function that declares resources on the scope
    /// it is given and returns the stack's outputs.
    ///
    /// A normal plan or deployment evaluates this function. Lambda also
    /// evaluates it to find a handler. Applying a saved plan uses its closed
    /// document instead. Keep side effects out of the declaration.
    pub fn program<F, Fut, O>(self, program: F) -> App
    where
        F: Fn(Scope) -> Fut + 'static,
        Fut: Future<Output = Result<O>> + 'static,
        O: Into<Outputs> + 'static,
    {
        let program: Program = Box::new(move |scope| {
            let future = program(scope);
            Box::pin(async move { future.await.map(Into::into) })
        });
        App {
            name: self.name,
            program,
            #[cfg(not(spelter_function))]
            deploy: deploy::Deploy::new(
                self.provide,
                self.state,
                self.key,
                self.next,
                self.conversion,
            ),
            #[cfg(not(spelter_function))]
            build: None,
        }
    }
}

/// How to run an operation on a stack.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Select paths, unique IDs or globs together with their dependencies.
    pub include: Vec<String>,
    /// Block these paths, IDs or globs even when required as dependencies.
    pub exclude: Vec<String>,
    /// The stage to target. Defaults to `$SPELTER_STAGE`, then `live_$USER`.
    pub stage: Option<String>,
    /// Default to registered local providers. An explicit `.remote()` still wins.
    pub local: bool,
    /// Take over resources that exist but were not created by this stack.
    pub adopt: bool,
    /// Check live objects for drift and rerun unchanged actions.
    pub force: bool,
}

impl Options {
    /// Add a root to a partial deployment. Multiple includes form a union.
    pub fn include(mut self, pattern: impl Into<String>) -> Self {
        self.include.push(pattern.into());
        self
    }

    /// Exclude matching resources. Planning fails if a selected resource needs one.
    pub fn exclude(mut self, pattern: impl Into<String>) -> Self {
        self.exclude.push(pattern.into());
        self
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn filtered(&self) -> bool {
        !self.include.is_empty() || !self.exclude.is_empty()
    }

    #[cfg(not(spelter_function))]
    fn require_full(&self, operation: &str) -> Result<()> {
        if self.filtered() {
            return Err(Error::invalid(format!(
                "{operation} cannot use --include or --exclude"
            )));
        }
        Ok(())
    }

    /// Options targeting this stage.
    pub fn stage(stage: impl Into<String>) -> Self {
        Options {
            stage: Some(stage.into()),
            ..Self::default()
        }
    }
}

/// A stack with its program: everything needed to plan, deploy and destroy.
pub struct App {
    name: String,
    program: Program,
    #[cfg(not(spelter_function))]
    deploy: deploy::Deploy,
    #[cfg(not(spelter_function))]
    build: Option<Build>,
}

fn default_stage(variable: &str, kind: &str) -> String {
    if let Some(stage) = crate::secret::configured(variable).filter(|s| !s.is_empty()) {
        return stage;
    }
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let safe = user
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let safe = safe.trim_matches('-');
    format!("{kind}_{}", if safe.is_empty() { "unknown" } else { safe })
}

impl App {
    /// Register a standalone build. It must not need provider credentials.
    #[cfg(not(spelter_function))]
    pub fn on_build(
        mut self,
        build: impl Fn(&str, Option<&std::path::Path>) -> Result<()> + 'static,
    ) -> Self {
        self.build = Some(Box::new(build));
        self
    }

    /// Produce artifacts without planning or touching state: the build the
    /// program registered with [`App::on_build`], or else what each linked
    /// provider builds, such as the module of the stack's Workers.
    #[cfg(not(spelter_function))]
    pub async fn build(&self, options: &Options, out: Option<&std::path::Path>) -> Result<()> {
        let stage = self.stage(options)?;
        if let Some(build) = &self.build {
            return build(&stage, out);
        }
        if crate::contributions::provider_builds(self, &stage, out).await? {
            return Ok(());
        }
        Err(Error::invalid(
            "this stack has nothing to build. `build` makes what a deploy uploads, such as the module of a stack's Workers, without credentials, and this stack declares nothing of the kind. To create its resources, use `plan` and `deploy`",
        ))
    }

    /// The name of the stack.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The stage an operation with these options targets.
    pub fn stage(&self, options: &Options) -> Result<String> {
        let stage = options.stage.clone().unwrap_or_else(|| {
            default_stage(STAGE_ENV, if options.local { "dev" } else { "live" })
        });
        // The same check the document gets, made early so that operations
        // that only read state report a bad name too.
        Document::empty(&self.name, &stage).check()?;
        Ok(stage)
    }

    /// Run as the deployed function `function`: find its code in the
    /// program and serve until the process ends.
    ///
    /// The function is found by the rule the deployer declared it by: the
    /// program runs, what it names but never adds is declared at the root,
    /// and the function is the resource, added or declared that way, whose
    /// ID is `function`.
    pub async fn serve(&self, function: &str) -> Result<()> {
        let stage = self.stage(&Options::default())?;
        self.serve_stage(&stage, function).await
    }

    /// Run as the function `function` of `stage`, for a host that hands
    /// the stage over itself rather than through the process environment,
    /// as a Worker's bindings do.
    pub async fn serve_stage(&self, stage: &str, function: &str) -> Result<()> {
        Document::empty(&self.name, stage).check()?;
        let scope = Scope::new(
            &self.name,
            stage,
            Phase::Runtime {
                function: function.to_string(),
            },
            false,
        );
        (self.program)(scope.clone()).await.map_err(|error| {
            error.context(format!(
                "the stack program failed while the function {function:?} was starting. The program also runs when a function starts, to find its handler, so its body should only declare: read files and call services inside handlers"
            ))
        })?;
        scope.settle();
        let Some(run) = scope.take_run() else {
            return Err(Error::msg(format!(
                "this program does not declare a function named {function:?}"
            )));
        };
        run().await
    }

    /// The program a WebAssembly module installed when it started, for the
    /// host's entry points to serve events with. A Worker's module runs
    /// `main` once at start; `main` returns the [`App`] and this keeps it.
    #[cfg(all(target_family = "wasm", spelter_function))]
    pub fn installed() -> Option<&'static App> {
        INSTALLED.with(std::cell::Cell::get)
    }

    /// The entry point of the binary. Inside a deployed function it serves
    /// that function. Anywhere else it is the command line: `deploy`,
    /// `plan`, `destroy`, `state`, `outputs`.
    ///
    /// In a WebAssembly module built to run as a function, such as a
    /// Worker, there is no process to serve from: the host calls the
    /// module for each event. `main` then keeps the program for
    /// `App::installed` and returns.
    pub fn main(self) -> ExitCode {
        #[cfg(all(target_family = "wasm", spelter_function))]
        {
            let app: &'static App = Box::leak(Box::new(self));
            INSTALLED.with(|installed| installed.set(Some(app)));
            ExitCode::SUCCESS
        }
        #[cfg(not(all(target_family = "wasm", spelter_function)))]
        self.run_main()
    }

    #[cfg(not(all(target_family = "wasm", spelter_function)))]
    fn run_main(self) -> ExitCode {
        // WebAssembly has one thread.
        #[cfg(not(target_family = "wasm"))]
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        #[cfg(target_family = "wasm")]
        let mut builder = tokio::runtime::Builder::new_current_thread();
        let runtime = match builder.enable_all().build() {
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
                _ => self.command_line().await,
            }
        })
    }

    #[cfg(not(spelter_function))]
    async fn command_line(mut self) -> ExitCode {
        crate::cli::run(&mut self).await
    }

    /// A program built to run as a function is only that.
    #[cfg(spelter_function)]
    async fn command_line(&self) -> ExitCode {
        eprintln!(
            "error: this binary was built to run as a function and has no command line; {FUNCTION_ENV} says which function it is"
        );
        ExitCode::FAILURE
    }
}

#[cfg(all(target_family = "wasm", spelter_function))]
std::thread_local! {
    static INSTALLED: std::cell::Cell<Option<&'static App>> = const { std::cell::Cell::new(None) };
}

impl std::process::Termination for App {
    fn report(self) -> ExitCode {
        self.main()
    }
}
