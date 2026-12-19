//! Where resources are declared.

use std::any::TypeId;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use spelter_core::invalid_id;

#[cfg(not(spelter_function))]
use crate::collect::{Collected, Declared};
#[cfg(not(spelter_function))]
use crate::registry::{Manages, Registry};
use crate::resource::{
    Declaration, Declare, Handle, RemovalPolicy, Resource, Run, StackInfo, Unsettled, former_id,
};
use crate::settle::{Outcome, Targets};
#[cfg(not(spelter_function))]
use crate::value::Pending;

/// Why Spelter is evaluating the program.
///
/// The same program runs when you deploy and again inside every function it
/// deployed. Declaring resources means "record what should exist" in the
/// first case and "nothing" in the second.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Deploying, planning or destroying: declarations are collected.
    Plan,
    /// Declaring an isolated local session with a local-only engine.
    Dev,
    /// Running inside the deployed function with this ID.
    Runtime {
        /// The function this process is.
        function: String,
    },
}

struct Shared {
    // Handles belong to one evaluation of a stack, even when two stacks
    // use identical logical IDs.
    owner: Arc<()>,
    info: StackInfo,
    phase: Phase,
    default_local: bool,
    /// The code of the function this process is, once the program has
    /// declared it.
    run: Mutex<Option<Run>>,
    #[cfg(not(spelter_function))]
    declared: Mutex<Declared>,
    /// What the program added and named, to settle once it has finished.
    targets: Mutex<Targets>,
    /// Resources claimed for one holder alone, checked once they settle.
    #[cfg(not(spelter_function))]
    alone: Mutex<Vec<Alone>>,
    /// What capabilities require of the resources they settle on.
    #[cfg(not(spelter_function))]
    required: Mutex<Vec<Requirement>>,
    /// Work left for the settle step, in the order it was asked for.
    settling: Mutex<Vec<Settling>>,
    /// The first mistake that work found while running as a function.
    failed: Mutex<Option<crate::Error>>,
    #[cfg(not(spelter_function))]
    registry: Mutex<Registry>,
}

/// Work a provider runs once the program has finished, with where it was
/// asked for. See [`Scope::on_settle`].
type Settling = (
    Box<dyn FnOnce() -> crate::Result<()> + Send>,
    &'static std::panic::Location<'static>,
);

/// How many rounds of work the settle step runs before it stops.
/// Real work asks once or twice: a workload completes and declares what
/// goes with it. Work that asks for itself again never ends.
const SETTLE_ROUNDS: usize = 64;

/// The stack a program is declaring resources on.
///
/// Cloning a scope is cheap and yields the same stack.
#[derive(Clone)]
pub struct Scope {
    shared: Arc<Shared>,
    path: Arc<Vec<String>>,
    bindings: Arc<BTreeMap<TypeId, String>>,
    providers: Arc<BTreeMap<TypeId, String>>,
    #[cfg(not(spelter_function))]
    origin: Option<&'static std::panic::Location<'static>>,
    removal: Option<RemovalPolicy>,
    local: bool,
    adopt: Option<bool>,
    /// Set while a resource declares its companions: what they follow.
    parent: Option<Arc<Parent>>,
}

/// What a resource's companions follow: the resource as it was declared,
/// once its scope's policies were applied to it.
struct Parent {
    /// Its ID in the stack.
    id: String,
    /// The IDs it had before, from the root of the stack.
    former: Vec<String>,
    removal: Option<RemovalPolicy>,
    destroys: bool,
    retains: bool,
    adopt: Option<bool>,
    local: bool,
    /// Its kind of provider and the configuration it selected, which a
    /// companion managed by the same kind of provider selects too.
    #[cfg(not(spelter_function))]
    provider: (TypeId, Option<String>),
}

impl Parent {
    // A program built to run as a function has no provider to name.
    #[cfg_attr(spelter_function, allow(clippy::extra_unused_type_parameters))]
    fn of<R: Resource>(id: &str, declaration: &Declaration) -> Self {
        Parent {
            id: id.to_owned(),
            former: declaration
                .former
                .iter()
                .map(|old| former_id(id, old))
                .collect(),
            removal: declaration.removal,
            destroys: declaration.destroys,
            retains: declaration.retains,
            adopt: declaration.adopt,
            local: declaration.local.unwrap_or_default(),
            #[cfg(not(spelter_function))]
            provider: (TypeId::of::<R::Provider>(), declaration.provider.clone()),
        }
    }

    /// Declare a companion the way its parent is declared. See
    /// [`Resource::companions`] for the rules.
    // A program built to run as a function has no provider to name.
    #[cfg_attr(spelter_function, allow(clippy::extra_unused_type_parameters))]
    fn lend<R: Resource>(
        &self,
        id: &str,
        declaration: &mut Declaration,
        scope: &Scope,
    ) -> std::result::Result<(), String> {
        let Some(suffix) = id.strip_prefix(self.id.as_str()).filter(|s| !s.is_empty()) else {
            return Err(format!(
                "a companion's ID begins with the ID of the resource it goes with, {:?}, so that renaming that resource renames it too",
                self.id
            ));
        };
        let mut chosen = Vec::new();
        if declaration.local.is_some_and(|local| local != self.local) {
            chosen.push("local mode");
        }
        declaration.local = Some(self.local);
        #[cfg(not(spelter_function))]
        {
            let (provider, name) = &self.provider;
            if *provider == TypeId::of::<R::Provider>() {
                if declaration
                    .provider
                    .as_ref()
                    .is_some_and(|own| Some(own) != name.as_ref())
                {
                    chosen.push("provider");
                }
                declaration.provider.clone_from(name);
            } else if declaration.provider.is_none() {
                declaration.provider = scope.providers.get(&TypeId::of::<R::Provider>()).cloned();
            }
        }
        #[cfg(spelter_function)]
        let _ = scope;
        if !declaration.lookup {
            if declaration
                .removal
                .is_some_and(|removal| removal != self.removal.unwrap_or_default())
            {
                chosen.push("removal policy");
            }
            declaration.removal = self.removal;
            declaration.destroys = self.destroys;
            declaration.retains = self.retains;
            if declaration.adopt.is_some() && declaration.adopt != self.adopt {
                chosen.push("adoption");
            }
            declaration.adopt = self.adopt;
        }
        // A rename of the parent is a rename of the companion.
        declaration
            .former
            .extend(self.former.iter().map(|old| format!("/{old}{suffix}")));
        if chosen.is_empty() {
            return Ok(());
        }
        Err(format!(
            "a companion follows {:?}, the resource it goes with, and cannot choose its own {}",
            self.id,
            chosen.join(" or ")
        ))
    }
}

/// A resource that `holder` claims for itself alone; see
/// [`Scope::claim_alone`].
#[cfg(not(spelter_function))]
struct Alone {
    target: String,
    holder: String,
    refusal: fn(&str, &str, &str) -> String,
}

/// A check of the prop a capability requires of the resource it settles
/// on, given that resource's ID: a refusal, or `None`.
#[cfg(not(spelter_function))]
type Check = Box<dyn Fn(&str, Option<&serde_json::Value>) -> Option<String> + Send>;

/// What a capability requires of the resource it settles on; see
/// [`Scope::require`].
#[cfg(not(spelter_function))]
struct Requirement {
    target: String,
    prop: &'static str,
    check: Check,
}

/// The removal policy a resource gets from its scope and its type's
/// default, whichever keeps more: protect over retain over destroy. A
/// resource's own choice comes before either.
fn stronger(scope: Option<RemovalPolicy>, default: RemovalPolicy) -> Option<RemovalPolicy> {
    use RemovalPolicy::{Destroy, Protect, Retain};
    match (scope, default) {
        (Some(Protect), _) | (_, Protect) => Some(Protect),
        (Some(Retain), _) | (_, Retain) => Some(Retain),
        (scope, Destroy) => scope,
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Scope {
    pub(crate) fn new(stack: &str, stage: &str, phase: Phase, default_local: bool) -> Self {
        Scope {
            shared: Arc::new(Shared {
                owner: Arc::new(()),
                info: StackInfo {
                    name: stack.to_string(),
                    stage: stage.to_string(),
                },
                default_local,
                run: Mutex::new(None),
                #[cfg(not(spelter_function))]
                declared: Mutex::new(Declared::new(phase == Phase::Dev)),
                targets: Mutex::new(Targets::default()),
                settling: Mutex::new(Vec::new()),
                failed: Mutex::new(None),
                #[cfg(not(spelter_function))]
                alone: Mutex::new(Vec::new()),
                #[cfg(not(spelter_function))]
                required: Mutex::new(Vec::new()),
                #[cfg(not(spelter_function))]
                registry: Mutex::new(Registry::default()),
                phase,
            }),
            path: Arc::new(Vec::new()),
            bindings: Arc::default(),
            providers: Arc::default(),
            #[cfg(not(spelter_function))]
            origin: None,
            removal: None,
            local: default_local,
            adopt: None,
            parent: None,
        }
    }

    /// A scope that records nothing, for working out what a binding asks
    /// for outside a run of a stack's program. Resources resolve to the
    /// IDs their declarations give them; nothing is declared.
    pub fn detached(stack: &str, stage: &str) -> Self {
        Scope::new(
            stack,
            stage,
            Phase::Runtime {
                function: String::new(),
            },
            false,
        )
    }

    /// Capture the source location for an asynchronous helper. Call this
    /// from a synchronous `#[track_caller]` wrapper before creating its future.
    #[cfg(not(spelter_function))]
    #[track_caller]
    pub fn at_caller(&self) -> Self {
        Self {
            origin: Some(self.origin.unwrap_or(std::panic::Location::caller())),
            ..self.clone()
        }
    }

    /// The stack and stage.
    pub fn info(&self) -> &StackInfo {
        &self.shared.info
    }

    /// The name of the stack.
    pub fn stack(&self) -> &str {
        &self.shared.info.name
    }

    /// The stage being deployed, for example `prod` or `dev_sam`.
    pub fn stage(&self) -> &str {
        &self.shared.info.stage
    }

    /// Whether the program is deploying or running inside a function.
    pub fn phase(&self) -> &Phase {
        &self.shared.phase
    }

    /// True inside a deployed function.
    pub fn is_runtime(&self) -> bool {
        matches!(self.shared.phase, Phase::Runtime { .. })
    }

    /// A nested namespace. Resources declared on it get `name/` in front of
    /// their ID, so two components can each have a resource called
    /// `Bucket`.
    pub fn scope(&self, name: &str) -> Scope {
        let mut path = (*self.path).clone();
        path.push(name.to_string());
        Scope {
            path: Arc::new(path),
            ..self.clone()
        }
    }

    /// The root of this stack, without local bindings or policy overrides.
    pub fn root(&self) -> Scope {
        Scope {
            shared: self.shared.clone(),
            path: Arc::new(Vec::new()),
            bindings: Arc::default(),
            providers: Arc::default(),
            #[cfg(not(spelter_function))]
            origin: None,
            removal: None,
            local: self.shared.default_local,
            adopt: None,
            parent: None,
        }
    }

    /// Select a named configuration for all resources from this provider,
    /// including resources introduced by bindings in child scopes.
    #[must_use]
    pub fn with_provider<P: 'static>(&self, name: impl Into<String>) -> Self {
        let mut scope = self.clone();
        Arc::make_mut(&mut scope.providers).insert(TypeId::of::<P>(), name.into());
        scope
    }

    /// Prefer local providers in this scope and its descendants.
    #[must_use]
    pub fn local(&self) -> Self {
        Self {
            local: true,
            ..self.clone()
        }
    }

    /// The removal policy inherited by resources added to this scope.
    pub fn removal_policy(&self) -> RemovalPolicy {
        self.removal.unwrap_or_default()
    }

    /// Set the default for this scope and its children. Each resource
    /// can select a more specific policy.
    #[must_use]
    pub fn with_removal_policy(&self, policy: RemovalPolicy) -> Scope {
        Scope {
            removal: Some(policy),
            ..self.clone()
        }
    }

    /// The removal policy a resource gets when it is added to this scope:
    /// its own choice, else whichever of the scope's and its type's
    /// [`default_removal`](Resource::default_removal) keeps more. A
    /// declaration that must know what will be kept asks here, so that it
    /// and [`Scope::add`] agree.
    pub fn removal_of<R: Resource>(&self, resource: &R) -> RemovalPolicy {
        resource
            .declaration()
            .removal
            .or_else(|| stronger(self.removal, resource.default_removal()))
            .unwrap_or_default()
    }

    /// Override the deploy's adoption flag for this scope and its children.
    /// Individual resource declarations take precedence.
    #[must_use]
    pub fn with_adoption(&self, adopt: bool) -> Scope {
        Scope {
            adopt: Some(adopt),
            ..self.clone()
        }
    }

    pub(crate) fn owner(&self) -> &Arc<()> {
        &self.shared.owner
    }

    /// Return a scope where capabilities naming `D` use this particular
    /// handle. Child scopes inherit the choice. Sibling scopes are unchanged.
    ///
    /// For example, `cx.scope("api").bind::<Photos>(&shared).add(api())`
    /// lets that API use a bucket declared elsewhere in this stack.
    #[must_use]
    pub fn bind<D: Declare + Default + 'static>(&self, target: &Handle<D::Resource>) -> Scope {
        #[cfg(not(spelter_function))]
        if !Arc::ptr_eq(&self.shared.owner, &target.owner) {
            locked(&self.shared.declared).errors.push(format!(
                "cannot bind {:?} from a different stack evaluation",
                target.key()
            ));
        }
        let mut scope = self.clone();
        Arc::make_mut(&mut scope.bindings).insert(TypeId::of::<D>(), target.key().to_owned());
        scope
    }

    /// The resource a capability naming `D` uses from this scope.
    ///
    /// [`Scope::bind`] selects one explicitly. Otherwise it is the `D` that
    /// this scope or the nearest scope above it adds. If no scope on the way
    /// to the root adds one, `D` is declared at the root of the stack. The
    /// answer is settled when the program has finished, so the order of the
    /// calls in the program does not matter. It is settled the same way
    /// when the program deploys and when it runs inside a function.
    ///
    /// The handle is [`Unsettled`]: it has the resource's outputs, which
    /// point at the right resource once that is decided, and no ID.
    pub fn resolve<D: Declare + Default + 'static>(&self) -> Handle<D::Resource, Unsettled> {
        let named = std::any::type_name::<D>();
        if let Some(id) = self.bindings.get(&TypeId::of::<D>()) {
            return Handle::named(id, named, &self.shared.owner);
        }
        #[cfg(not(spelter_function))]
        let origin = self.origin;
        #[cfg(spelter_function)]
        let origin = None;
        let settings = self.settings::<D::Resource>();
        let placeholder = locked(&self.shared.targets).want::<D>(&self.path, settings, origin);
        Handle::named(&placeholder, named, &self.shared.owner)
    }

    /// What this scope gives a resource of type `R` that it adds, and the
    /// root of the stack does not.
    // A program built to run as a function has no provider to name.
    #[cfg_attr(spelter_function, allow(clippy::extra_unused_type_parameters))]
    fn settings<R: Resource>(&self) -> Vec<String> {
        let mut settings = Vec::new();
        if let Some(policy) = self.removal.filter(|p| *p != RemovalPolicy::Destroy) {
            settings.push(format!("the removal policy {policy:?}"));
        }
        match self.adopt {
            Some(true) => settings.push("adoption".to_string()),
            Some(false) => settings.push("adoption turned off".to_string()),
            None => (),
        }
        if self.local != self.shared.default_local {
            settings.push("local mode".to_string());
        }
        #[cfg(not(spelter_function))]
        if let Some(name) = self.providers.get(&TypeId::of::<R::Provider>()) {
            settings.push(format!("the provider configuration {name:?}"));
        }
        settings
    }

    /// Refer to a resource declared elsewhere in this scope, even when
    /// that declaration comes later. The complete document must contain a
    /// resource of this type. A leading slash starts at the stack root.
    pub fn reference<R: Resource>(&self, name: &str) -> Handle<R> {
        let id = name
            .strip_prefix('/')
            .map(str::to_owned)
            .unwrap_or_else(|| self.qualify(name));
        #[cfg(not(spelter_function))]
        if !self.is_runtime() {
            locked(&self.shared.declared)
                .references
                .push((id.clone(), R::TYPE));
        }
        Handle::new(&id, &self.shared.owner)
    }

    /// Give a resource this program already added a former ID, as
    /// [`ResourceExt::renamed_from`](crate::ResourceExt::renamed_from) does
    /// before it is added: relative to the resource's scope, or from the
    /// root after a leading slash. For a declaration that adds what it
    /// builds at once and hands back the handle, such as `Namespace::apply`
    /// in `spelter-kubernetes`.
    #[track_caller]
    pub fn renamed_from<R: Resource>(&self, handle: &Handle<R>, previous: impl Into<String>) {
        let previous = previous.into();
        #[cfg(not(spelter_function))]
        if !self.is_runtime() {
            let caller = std::panic::Location::caller();
            let mut declared = locked(&self.shared.declared);
            if !Arc::ptr_eq(&handle.owner, self.owner()) {
                declared.errors.push(format!(
                    "{} {:?}: renamed_from names a resource of another program, at {caller}",
                    R::TYPE,
                    handle.id()
                ));
                return;
            }
            declared.rename(handle.id(), R::TYPE, &previous, caller);
        }
        #[cfg(spelter_function)]
        let _ = (handle, previous);
    }

    fn qualify(&self, name: &str) -> String {
        self.path
            .iter()
            .map(String::as_str)
            .chain([name])
            .collect::<Vec<_>>()
            .join("/")
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn check_action(
        &self,
        name: &str,
        check: impl Fn(&serde_json::Value) -> crate::Result<bool> + Send + Sync + 'static,
    ) {
        locked(&self.shared.declared).check(self.qualify(name), Box::new(check));
    }

    /// Run an async operation on deploy, saving its output until its resolved
    /// input changes. Include every dependency in the input. A crash can
    /// interrupt saving the result, so the operation must be safe to repeat.
    #[track_caller]
    pub fn action<I, O, F, Fut>(
        &self,
        name: &str,
        input: impl Into<crate::Input<I>>,
        run: F,
    ) -> crate::Output<O>
    where
        I: serde::de::DeserializeOwned + Send + 'static,
        O: serde::Serialize + 'static,
        F: Fn(I) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::Result<O>> + Send + 'static,
    {
        let id = self.qualify(name);
        #[cfg(not(spelter_function))]
        if !self.is_runtime() {
            let mut declared = locked(&self.shared.declared);
            if name.contains('/') || invalid_id(name).is_some() {
                declared.errors.push(format!("invalid action ID {name:?}"));
            }
            let run = Arc::new(run);
            declared.origin(
                &id,
                None,
                self.origin.unwrap_or(std::panic::Location::caller()),
            );
            declared.action(
                id.clone(),
                input.into().pending,
                Arc::new(move |mut args| {
                    let run = run.clone();
                    Box::pin(async move {
                        let argument = args
                            .pop()
                            .ok_or_else(|| crate::Error::invalid("missing action input"))?;
                        let output = run(argument.into_typed()?).await?;
                        Ok(spelter_core::Tree::from(serde_json::to_value(output)?))
                    })
                }),
            );
        }
        #[cfg(spelter_function)]
        let _ = (input, run);
        crate::Output::reference(&id)
    }

    /// Read an existing object through its provider. Its attributes and
    /// bindings work like any handle. The stack never adopts or deletes it.
    /// Capabilities that name `D` in this scope and below use it.
    #[track_caller]
    pub fn lookup<D: Declare + 'static>(&self, declaration: D) -> Handle<D::Resource> {
        let mut resource = declaration.declare(self.info());
        resource.declaration_mut().lookup = true;
        self.insert(TypeId::of::<D>(), resource)
    }

    /// Declare that a resource should exist and get a typed handle to it.
    ///
    /// Nothing is created here. The engine compares everything declared with
    /// the last deploy and applies the difference. Declaring the same
    /// resource twice is the same as declaring it once.
    ///
    /// Capabilities that name `D` in this scope and in the scopes below it
    /// use this resource. See [`Scope::resolve`].
    #[track_caller]
    pub fn add<D: Declare + 'static>(&self, declaration: D) -> Handle<D::Resource> {
        let resource = declaration.declare(self.info());
        self.insert(TypeId::of::<D>(), resource)
    }

    #[track_caller]
    fn insert<R: Resource>(&self, declared_as: TypeId, mut resource: R) -> Handle<R> {
        let local = resource.declaration().id.clone();
        let mut segments = (*self.path).clone();
        segments.push(local.clone());
        let id = segments.join("/");
        let default = resource.default_removal();
        let declaration = resource.declaration_mut();
        match &self.parent {
            Some(parent) => {
                if let Err(problem) = parent.lend::<R>(&id, declaration, self) {
                    self.refuse(format!("{} {id:?}: {problem}", R::TYPE));
                }
            }
            None => {
                declaration.local.get_or_insert(self.local);
                #[cfg(not(spelter_function))]
                if declaration.provider.is_none() {
                    declaration.provider =
                        self.providers.get(&TypeId::of::<R::Provider>()).cloned();
                }
                if !declaration.lookup {
                    declaration.destroys = declaration.removal == Some(RemovalPolicy::Destroy);
                    declaration.retains = declaration.removal == Some(RemovalPolicy::Retain);
                    declaration.removal = declaration.removal.or(stronger(self.removal, default));
                    declaration.adopt = declaration.adopt.or(self.adopt);
                }
            }
        }
        let handle = Handle::new(&id, &self.shared.owner);
        let lookup = resource.declaration().lookup;
        // Where the resource was added, for what its code is given.
        #[cfg(not(spelter_function))]
        let at = Scope {
            origin: Some(self.origin.unwrap_or(std::panic::Location::caller())),
            parent: None,
            ..self.clone()
        };
        #[cfg(spelter_function)]
        let at = Scope {
            parent: None,
            ..self.clone()
        };
        // What goes with the resource is declared as the resource was.
        let companions = Scope {
            parent: Some(Arc::new(Parent::of::<R>(&id, resource.declaration()))),
            ..at.clone()
        };
        locked(&self.shared.targets).added(declared_as, R::TYPE, &self.path, &id);
        match &self.shared.phase {
            Phase::Runtime { function } => {
                if !lookup {
                    // What the code is given names declared types. The
                    // deployer declares those that nothing adds when it
                    // settles them, so the function must name them too.
                    let _ = resource.given(&at);
                    // A companion can be code that runs too.
                    resource.companions(&companions, &handle);
                }
                let mut run = locked(&self.shared.run);
                if !lookup && *function == id && run.is_none() {
                    *run = resource.run();
                }
            }
            Phase::Plan | Phase::Dev => {
                self.record(id, &local, &resource);
                if !lookup {
                    resource.companions(&companions, &handle);
                }
            }
        }
        handle
    }

    /// A program built to run as a function has nothing to record.
    #[cfg(spelter_function)]
    fn record<R: Resource>(&self, _: String, _: &str, _: &R) {
        let _ = invalid_id;
    }

    /// Record a declaration for the document.
    #[cfg(not(spelter_function))]
    #[track_caller]
    fn record<R: Resource>(&self, id: String, local: &str, resource: &R) {
        let kind = R::TYPE;
        let problem = if local.contains('/') {
            Some("an ID may not contain '/'; use `Scope::scope` for a namespace".to_string())
        } else {
            invalid_id(local)
        };
        if let Some(problem) = problem {
            locked(&self.shared.declared)
                .errors
                .push(format!("{kind} {id:?}: {problem}"));
            return;
        }
        if let Some(prop) = plain_prop_with_secret(resource) {
            locked(&self.shared.declared).errors.push(format!(
                "{kind} {id:?}: the prop `{prop}` is built from a secret, and it holds plain text that plans show and state keeps. Give the secret to the code through a binding, such as `spelter::SecretValue`, or to a prop the resource declares as a secret"
            ));
            return;
        }
        // Asked before anything is locked: what a resource's code is given
        // may declare other resources. Those remember where it was declared.
        let caller = self.origin.unwrap_or(std::panic::Location::caller());
        let given = if resource.declaration().lookup {
            Ok(crate::Given::default())
        } else {
            let at = Scope {
                origin: Some(caller),
                parent: None,
                ..self.clone()
            };
            resource.given(&at).and_then(|given| {
                given.check_owner(self.owner())?;
                Ok(given)
            })
        };
        if resource.declaration().provider.is_none()
            && !resource.declaration().local.unwrap_or_default()
        {
            locked(&self.shared.registry).ensure::<R>();
        }
        let mut declared = locked(&self.shared.declared);
        declared.origin(&id, None, caller);
        match given {
            Ok(given) => declared.record(id, kind, resource.declaration(), &given),
            Err(error) => declared.errors.push(format!("{kind} {id:?}: {error}")),
        }
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn provide_secret<S: crate::SecretSource>(&self) {
        locked(&self.shared.declared).provide_secret::<S>();
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn configure<P: Manages>(&self, config: spelter_core::ProviderConfig, provider: P) {
        let result = locked(&self.shared.registry).configure(config, provider);
        if let Err(error) = result {
            locked(&self.shared.declared).errors.push(error.to_string());
        }
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn provide_local<P: Manages>(&self, provider: P) {
        self.configure(
            spelter_core::ProviderConfig {
                local: true,
                name: None,
            },
            provider,
        );
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn ensure_provider<R: Resource>(&self) {
        locked(&self.shared.registry).ensure::<R>();
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn ensure_kind(&self, kind: &str, local: bool) -> spelter_core::Result<()> {
        locked(&self.shared.registry).ensure_kind(kind, local)
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn recover_providers(&self, rows: &[spelter_core::Row]) -> spelter_core::Result<()> {
        locked(&self.shared.registry).for_state(rows, None)
    }

    /// Everything declared, as a document, with what the program keeps for
    /// the engine and the providers of what it declared.
    #[cfg(not(spelter_function))]
    pub(crate) fn collect(
        &self,
        outputs: Vec<(String, Pending)>,
    ) -> spelter_core::Result<Collected> {
        let targets = self.settle();
        self.check_alone(&targets);
        self.check_required(&targets);
        let (document, kept) = locked(&self.shared.declared).finish(
            &self.shared.info.name,
            &self.shared.info.stage,
            outputs,
            &targets,
        )?;
        let mut providers = locked(&self.shared.registry).by_kind.clone();
        providers.set_recover(crate::registry::recover_for_state);
        Ok(Collected {
            selection: None,
            sources: locked(&self.shared.declared).sources.clone(),
            document,
            kept,
            providers,
        })
    }

    /// Run `work` once the program has finished, at the step that settles
    /// what it declared.
    ///
    /// This is for a provider whose declarations depend on everything else
    /// the program declares, in any order, such as a workload that reads a
    /// configuration declared after it. `work` may declare resources on any
    /// scope.
    ///
    /// - Work runs in the order it was asked for, before the declared types
    ///   that capabilities name are settled, so what it declares counts as
    ///   added. Work asked for while settling runs after the work before it.
    /// - It runs in the deployer, before it writes the document, and again
    ///   in every running artifact, before it looks for its handler. It must
    ///   give the same result in both, and must do no I/O: no files, no
    ///   network, no clock or randomness that the result depends on.
    /// - Work that keeps asking for more work, such as work that asks for
    ///   itself again, is stopped after a bounded number of rounds, with an
    ///   error that names where it was asked for.
    ///
    /// An error from `work` is a mistake in the program. The deployer
    /// reports it with the program's other mistakes, and a running artifact
    /// stops with it.
    #[track_caller]
    pub fn on_settle(&self, work: impl FnOnce() -> crate::Result<()> + Send + 'static) {
        let at = std::panic::Location::caller();
        locked(&self.shared.settling).push((Box::new(work), at));
    }

    /// Decide which resource each capability named by type uses, now that
    /// the program has said everything it adds. A type that no scope on the
    /// way to the root adds is declared at the root, and what that declares
    /// is settled in turn. Work left with [`Scope::on_settle`] runs first.
    ///
    /// This is the one place the rule is applied. The deployer calls it
    /// before it writes the document, and the running artifact calls it
    /// before it looks for its handler, so a function that the program
    /// only names is declared by the one and found by the other.
    pub(crate) fn settle(&self) -> std::collections::HashMap<String, String> {
        let root = self.root();
        let mut settled = std::collections::HashMap::new();
        let mut next = 0;
        let mut rounds = 0;
        loop {
            // What a provider left for this step may add what capabilities
            // name, so it goes before them. Never hold a lock while it runs.
            let work = std::mem::take(&mut *locked(&self.shared.settling));
            if !work.is_empty() {
                rounds += 1;
                if rounds > SETTLE_ROUNDS {
                    let mut places = work
                        .iter()
                        .map(|(_, at)| at.to_string())
                        .collect::<Vec<_>>();
                    places.dedup();
                    self.fail(crate::Error::invalid(format!(
                        "work at the settle step asked for more work {SETTLE_ROUNDS} times and was stopped: the work asked for at {} keeps asking for more, as work that asks for itself again does",
                        places.join(" and ")
                    )));
                    continue;
                }
                for (work, _) in work {
                    if let Err(error) = work() {
                        self.fail(error);
                    }
                }
                continue;
            }
            // Never hold the lock while declaring: that asks for more.
            let Some(step) = locked(&self.shared.targets).settle(next, self.info()) else {
                break;
            };
            next += 1;
            let id = match step {
                Ok(Outcome::Added(id)) => id,
                Ok(Outcome::Declare {
                    declare,
                    origins,
                    problems,
                }) => {
                    // The root gets the type whatever is wrong, as it does
                    // inside a function, and the deployer says what is.
                    for problem in problems {
                        self.refuse(problem);
                    }
                    let mut origins = origins.into_iter();
                    #[cfg(not(spelter_function))]
                    let root = Scope {
                        origin: origins.next(),
                        ..root.clone()
                    };
                    let id = declare(&root);
                    #[cfg(not(spelter_function))]
                    {
                        let mut declared = locked(&self.shared.declared);
                        for origin in origins {
                            declared.origin(&id, None, origin);
                        }
                        if !declared.implicit.contains(&id) {
                            declared.implicit.push(id.clone());
                        }
                    }
                    #[cfg(spelter_function)]
                    let _ = origins.next();
                    id
                }
                Err(error) => {
                    self.refuse(error);
                    continue;
                }
            };
            settled.insert(Targets::placeholder(next - 1), id);
        }
        settled
    }

    /// Claim `target` for the resource `holder` alone. Some resources can
    /// serve only one other, such as a queue, which delivers to one
    /// Worker. When the program has finished and `target` has settled on a
    /// resource, a second holder of that resource makes the program fail
    /// with `refusal(first holder, second holder, target)`, given their
    /// IDs, before anything is planned or built. Claiming it again for the
    /// same holder changes nothing.
    // A program built to run as a function checks nothing.
    #[cfg_attr(spelter_function, allow(unused_variables))]
    pub fn claim_alone<R: Resource, S>(
        &self,
        target: &Handle<R, S>,
        holder: &str,
        refusal: fn(&str, &str, &str) -> String,
    ) {
        #[cfg(not(spelter_function))]
        locked(&self.shared.alone).push(Alone {
            target: target.key().to_owned(),
            holder: holder.to_owned(),
            refusal,
        });
    }

    /// Require something of the resource `target` settles on, from what the
    /// program declared: `check` is handed the ID it settled on and the
    /// prop `prop` as it was declared, when it is plain data. When the
    /// program has finished, a `check` that answers with a refusal makes
    /// the program fail with it, before anything is planned or built.
    ///
    /// A capability uses this for what its type cannot say, such as a
    /// service binding that needs a Worker with an HTTP handler, so that
    /// its grant can name the resource's attributes as they are.
    ///
    /// It is a check of the program, made when the program runs: by
    /// `plan`, `deploy` and `save_plan`, and by `dev` before it builds the
    /// document it hands its session. It is not a check of a document. A
    /// deploy from a closed document runs no program, so a document edited
    /// by hand and deployed with `deploy_dev_document`, for example, is not
    /// checked; a saved plan cannot be edited without its approval failing.
    /// What must hold for every document, whoever wrote it, the provider
    /// refuses while planning or applying.
    // A program built to run as a function checks nothing.
    #[cfg_attr(spelter_function, allow(unused_variables))]
    pub fn require<R: Resource, S>(
        &self,
        target: &Handle<R, S>,
        prop: &'static str,
        check: impl Fn(&str, Option<&serde_json::Value>) -> Option<String> + Send + 'static,
    ) {
        #[cfg(not(spelter_function))]
        locked(&self.shared.required).push(Requirement {
            target: target.key().to_owned(),
            prop,
            check: Box::new(check),
        });
    }

    /// Refuse the program for each requirement the resource it settled on
    /// does not meet.
    #[cfg(not(spelter_function))]
    fn check_required(&self, settled: &std::collections::HashMap<String, String>) {
        let required = std::mem::take(&mut *locked(&self.shared.required));
        let mut refused = std::collections::BTreeSet::new();
        for requirement in required {
            let target = settled
                .get(&requirement.target)
                .unwrap_or(&requirement.target);
            let prop = locked(&self.shared.declared).prop(target, requirement.prop);
            // A grant asked for twice asks the same of its target.
            if let Some(refusal) = (requirement.check)(target, prop.as_ref())
                && refused.insert(refusal.clone())
            {
                self.refuse(refusal);
            }
        }
    }

    /// Refuse a resource claimed alone by two holders, now that every
    /// target has settled.
    #[cfg(not(spelter_function))]
    fn check_alone(&self, settled: &std::collections::HashMap<String, String>) {
        let mut holders: BTreeMap<String, String> = BTreeMap::new();
        let claims = std::mem::take(&mut *locked(&self.shared.alone));
        for claim in claims {
            let target = settled.get(&claim.target).unwrap_or(&claim.target);
            match holders.get(target) {
                Some(first) if *first != claim.holder => {
                    self.refuse((claim.refusal)(first, &claim.holder, target));
                }
                Some(_) => {}
                None => {
                    holders.insert(target.clone(), claim.holder);
                }
            }
        }
    }

    /// Record a mistake in the program, for the deployer to report. A
    /// function only runs what a deploy accepted, so it reports none.
    fn refuse(&self, error: String) {
        #[cfg(not(spelter_function))]
        locked(&self.shared.declared).errors.push(error);
        #[cfg(spelter_function)]
        let _ = error;
    }

    /// A mistake that work at the settle step found. The deployer reports
    /// it with the others. A running function stops with it, since what it
    /// would run is not what was deployed.
    fn fail(&self, error: crate::Error) {
        if self.is_runtime() {
            locked(&self.shared.failed).get_or_insert(error);
        } else {
            #[cfg(not(spelter_function))]
            {
                locked(&self.shared.declared).settle_failed = true;
            }
            self.refuse(error.to_string());
        }
    }

    /// The code of the function this process is, if the program declared
    /// it. If settling failed, running it fails with the reason.
    pub(crate) fn take_run(&self) -> Option<Run> {
        if let Some(error) = locked(&self.shared.failed).take() {
            return Some(Box::new(move || Box::pin(async move { Err(error) })));
        }
        locked(&self.shared.run).take()
    }
}

/// The first prop built from a secret that the resource reads as plain
/// data. Types keep most of these out; this catches a secret exposed by
/// hand, for example inside `Output::map`.
#[cfg(not(spelter_function))]
fn plain_prop_with_secret<R: Resource>(resource: &R) -> Option<&str> {
    use spelter_core::{Data, Hidden, Marked, Tree};
    resource
        .declaration()
        .props
        .iter()
        .filter(|(_, value)| crate::value::holds_secret(value))
        .map(|(name, _)| name.as_str())
        .find(|name| {
            // Hand the props one secret and see whether they refuse it.
            let probe: Data = Tree::Map(
                [(
                    name.to_string(),
                    Tree::Leaf(Hidden::new(serde_json::Value::Null)),
                )]
                .into_iter()
                .collect(),
            );
            probe
                .into_typed::<R::Props>()
                .is_err_and(|error| error.to_string().contains(<Hidden as Marked>::MISPLACED))
        })
}
