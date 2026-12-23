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

/// Why Spelter is evaluating the program. The same program runs at deploy and
/// again inside every function it deployed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Deploying, planning or destroying: declarations are collected.
    Plan,
    /// An isolated local session with a local-only engine.
    Dev,
    /// Running inside the deployed function with this ID.
    Runtime { function: String },
}

struct Shared {
    owner: Arc<()>,
    info: StackInfo,
    phase: Phase,
    default_local: bool,
    run: Mutex<Option<Run>>,
    #[cfg(not(spelter_function))]
    declared: Mutex<Declared>,
    targets: Mutex<Targets>,
    #[cfg(not(spelter_function))]
    alone: Mutex<Vec<Alone>>,
    #[cfg(not(spelter_function))]
    required: Mutex<Vec<Requirement>>,
    settling: Mutex<Vec<Settling>>,
    failed: Mutex<Option<crate::Error>>,
    #[cfg(not(spelter_function))]
    registry: Mutex<Registry>,
}

type Settling = (
    Box<dyn FnOnce() -> crate::Result<()> + Send>,
    &'static std::panic::Location<'static>,
);

const SETTLE_ROUNDS: usize = 64;

/// The stack a program is declaring resources on. Cloning is cheap and yields
/// the same stack.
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
    parent: Option<Arc<Parent>>,
}

struct Parent {
    id: String,
    former: Vec<String>,
    removal: Option<RemovalPolicy>,
    destroys: bool,
    retains: bool,
    adopt: Option<bool>,
    local: bool,
    #[cfg(not(spelter_function))]
    provider: (TypeId, Option<String>),
}

impl Parent {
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
            let removal = self.removal.unwrap_or_default();
            let stays = declaration.removal == Some(RemovalPolicy::Retain);
            let kept = stays && removal == RemovalPolicy::Destroy;
            if !stays && declaration.removal.is_some_and(|own| own != removal) {
                chosen.push("removal policy");
            }
            if !kept {
                declaration.removal = self.removal;
            }
            declaration.destroys = self.destroys && !kept;
            declaration.retains = self.retains || stays;
            if declaration.adopt.is_some() && declaration.adopt != self.adopt {
                chosen.push("adoption");
            }
            declaration.adopt = self.adopt;
        }
        let known = declaration.former.iter().map(|old| former_id(id, old));
        let mut known: Vec<String> = known.collect();
        let own = known
            .iter()
            .filter_map(|old| old.strip_prefix(self.id.as_str()));
        let own = own.map(str::to_owned);
        let suffixes: Vec<String> = std::iter::once(suffix.to_owned()).chain(own).collect();
        for old in &self.former {
            for suffix in &suffixes {
                let renamed = format!("{old}{suffix}");
                if renamed != id && !known.contains(&renamed) {
                    declaration.former.push(format!("/{renamed}"));
                    known.push(renamed);
                }
            }
        }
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

#[cfg(not(spelter_function))]
struct Alone {
    target: String,
    holder: String,
    refusal: fn(&str, &str, &str) -> String,
}

#[cfg(not(spelter_function))]
type Requirement =
    Box<dyn Fn(&Scope, &std::collections::HashMap<String, String>) -> Option<String> + Send>;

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

    /// A scope that records nothing, for working out what a binding asks for
    /// outside a stack's program. Resources resolve to the IDs their
    /// declarations give them.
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

    /// Capture the source location for an async helper. Call it from a
    /// synchronous `#[track_caller]` wrapper before creating the future.
    #[cfg(not(spelter_function))]
    #[track_caller]
    pub fn at_caller(&self) -> Self {
        Self {
            origin: Some(self.origin.unwrap_or(std::panic::Location::caller())),
            ..self.clone()
        }
    }

    pub fn info(&self) -> &StackInfo {
        &self.shared.info
    }

    pub fn stack(&self) -> &str {
        &self.shared.info.name
    }

    /// For example `prod` or `dev_sam`.
    pub fn stage(&self) -> &str {
        &self.shared.info.stage
    }

    pub fn phase(&self) -> &Phase {
        &self.shared.phase
    }

    /// True inside a deployed function.
    pub fn is_runtime(&self) -> bool {
        matches!(self.shared.phase, Phase::Runtime { .. })
    }

    /// Resources declared on it get `name/` in front of their ID.
    pub fn scope(&self, name: &str) -> Scope {
        let mut path = (*self.path).clone();
        path.push(name.to_string());
        Scope {
            path: Arc::new(path),
            ..self.clone()
        }
    }

    /// Without local bindings or policy overrides.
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

    /// Select a named configuration for every resource of this provider,
    /// including ones bindings introduce in child scopes.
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

    /// Inherited by resources added to this scope.
    pub fn removal_policy(&self) -> RemovalPolicy {
        self.removal.unwrap_or_default()
    }

    /// The default for this scope and its children. A resource can choose its
    /// own.
    #[must_use]
    pub fn with_removal_policy(&self, policy: RemovalPolicy) -> Scope {
        Scope {
            removal: Some(policy),
            ..self.clone()
        }
    }

    /// The policy a resource gets when added here: its own choice, else
    /// whichever of the scope's and its type's
    /// [`default_removal`](Resource::default_removal) keeps more. Ask here to
    /// agree with [`Scope::add`].
    pub fn removal_of<R: Resource>(&self, resource: &R) -> RemovalPolicy {
        resource
            .declaration()
            .removal
            .or_else(|| stronger(self.removal, resource.default_removal()))
            .unwrap_or_default()
    }

    /// Override the deploy's adoption flag for this scope and its children. A
    /// resource's own choice wins.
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

    /// Capabilities naming `D` in the returned scope and its children use
    /// `target`. Sibling scopes are unchanged.
    ///
    /// For example, `cx.scope("api").bind::<Photos>(&shared).add(api())` lets
    /// that API use a bucket declared elsewhere.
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
    /// [`Scope::bind`] chooses one explicitly. Otherwise it is the `D` this
    /// scope or the nearest scope above adds, or else a `D` declared at the
    /// stack root. It is settled when the program finishes, the same way at
    /// deploy and inside a function, so call order does not matter.
    ///
    /// The handle is [`Unsettled`]: it has outputs and no ID.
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

    /// Refer to a resource declared elsewhere in this scope, even later. The
    /// document must contain a resource of this type. A leading slash starts at
    /// the stack root.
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

    /// Give a resource already added a former ID, as
    /// [`ResourceExt::renamed_from`](crate::ResourceExt::renamed_from) does
    /// before adding: relative to its scope, or from the root after a leading
    /// slash. For declarations that add and return a handle at once, such as
    /// `Namespace::apply` in `spelter-kubernetes`.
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

    /// Run an async operation on deploy and keep its output until its resolved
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

    /// Read an existing object through its provider. The stack never adopts or
    /// deletes it. Capabilities that name `D` in this scope and below use it.
    #[track_caller]
    pub fn lookup<D: Declare + 'static>(&self, declaration: D) -> Handle<D::Resource> {
        let mut resource = declaration.declare_in(&self.declaring());
        resource.declaration_mut().lookup = true;
        self.insert(TypeId::of::<D>(), resource)
    }

    /// Declare that a resource should exist. Nothing is created here: the
    /// engine applies the difference from the last deploy. Declaring the same
    /// resource twice is the same as once.
    ///
    /// Capabilities that name `D` in this scope and below use it. See
    /// [`Scope::resolve`].
    #[track_caller]
    pub fn add<D: Declare + 'static>(&self, declaration: D) -> Handle<D::Resource> {
        let resource = declaration.declare_in(&self.declaring());
        self.insert(TypeId::of::<D>(), resource)
    }

    #[track_caller]
    fn declaring(&self) -> Scope {
        Scope {
            #[cfg(not(spelter_function))]
            origin: Some(self.origin.unwrap_or(std::panic::Location::caller())),
            parent: None,
            ..self.clone()
        }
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
        let companions = Scope {
            parent: Some(Arc::new(Parent::of::<R>(&id, resource.declaration()))),
            ..at.clone()
        };
        locked(&self.shared.targets).added(declared_as, R::TYPE, &self.path, &id);
        match &self.shared.phase {
            Phase::Runtime { function } => {
                if !lookup {
                    let _ = resource.given(&at);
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

    #[cfg(spelter_function)]
    fn record<R: Resource>(&self, _: String, _: &str, _: &R) {
        let _ = invalid_id;
    }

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
            Err(error) => {
                declared.errors.push(format!("{kind} {id:?}: {error}"));
                declared.refused.insert(id);
            }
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
        locked(&self.shared.registry).for_state(rows)
    }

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
        Ok(Collected {
            selection: None,
            sources: locked(&self.shared.declared).sources.clone(),
            document,
            kept,
            providers: locked(&self.shared.registry).by_kind.clone(),
        })
    }

    /// Run `work` once the program has finished, before declared types are
    /// settled, for declarations that depend on everything else the program
    /// declares. `work` may declare resources on any scope.
    ///
    /// - Work runs in the order asked for. Work asked for while settling runs
    ///   after the work before it.
    /// - It runs in the deployer and again in every running artifact, and must
    ///   give the same result in both. It must do no I/O and use no clock or
    ///   randomness the result depends on.
    /// - Work that keeps asking for more work is stopped after a bounded number
    ///   of rounds, with an error naming where it was asked for.
    ///
    /// An error from `work` is reported with the program's other mistakes, and
    /// stops a running artifact.
    #[track_caller]
    pub fn on_settle(&self, work: impl FnOnce() -> crate::Result<()> + Send + 'static) {
        let at = std::panic::Location::caller();
        locked(&self.shared.settling).push((Box::new(work), at));
    }

    pub(crate) fn settle(&self) -> std::collections::HashMap<String, String> {
        let root = self.root();
        let mut settled = std::collections::HashMap::new();
        let mut next = 0;
        let mut rounds = 0;
        loop {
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

    /// Claim `target` for `holder` alone, for resources that can serve only one
    /// other, such as a queue that delivers to one Worker. When the program
    /// finishes, a second holder of the settled resource fails the program with
    /// `refusal(first holder, second holder, target)`, before anything is
    /// planned or built. Claiming again for the same holder changes nothing.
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

    /// When the program finishes, hand `check` the ID `target` settled on and
    /// its prop `prop` as declared, when that is plain data. A refusal from
    /// `check` fails the program before anything is planned or built.
    ///
    /// Use it for what a type cannot say, such as a service binding that needs
    /// a Worker with an HTTP handler.
    ///
    /// It checks the program, so it runs in `plan`, `deploy`, `save_plan` and
    /// `dev`. A deploy from a closed document, such as `deploy_dev_document`,
    /// runs no program and is not checked. Rules every document must follow
    /// belong in the provider.
    #[cfg_attr(spelter_function, allow(unused_variables))]
    pub fn require<R: Resource, S>(
        &self,
        target: &Handle<R, S>,
        prop: &'static str,
        check: impl Fn(&str, Option<&serde_json::Value>) -> Option<String> + Send + 'static,
    ) {
        #[cfg(not(spelter_function))]
        {
            let target = target.key().to_owned();
            self.require_settled(move |scope, settled| {
                let target = settled.get(&target).unwrap_or(&target);
                let prop = locked(&scope.shared.declared).prop(target, prop);
                check(target, prop.as_ref())
            });
        }
    }

    /// When the program finishes, refuse it unless the prop `prop` of `target`
    /// is an output of `source`. `refuse` is handed the IDs both settled on.
    ///
    /// Use it where a capability names two resources that have to belong
    /// together, and a scope could pick each from another place.
    #[cfg_attr(spelter_function, allow(unused_variables))]
    pub fn require_from<R: Resource, S, T: Resource, U>(
        &self,
        target: &Handle<R, S>,
        prop: &'static str,
        source: &Handle<T, U>,
        refuse: impl Fn(&str, &str) -> String + Send + 'static,
    ) {
        #[cfg(not(spelter_function))]
        {
            let (target, source) = (target.key().to_owned(), source.key().to_owned());
            self.require_settled(move |scope, settled| {
                let at = |key: &String| settled.get(key).unwrap_or(key).clone();
                let (target, source) = (at(&target), at(&source));
                let from = locked(&scope.shared.declared).source(&target, prop);
                (from.as_ref().map(at) != Some(source.clone())).then(|| refuse(&target, &source))
            });
        }
    }

    #[cfg(not(spelter_function))]
    fn require_settled(
        &self,
        check: impl Fn(&Scope, &std::collections::HashMap<String, String>) -> Option<String>
        + Send
        + 'static,
    ) {
        locked(&self.shared.required).push(Box::new(check));
    }

    #[cfg(not(spelter_function))]
    fn check_required(&self, settled: &std::collections::HashMap<String, String>) {
        let required = std::mem::take(&mut *locked(&self.shared.required));
        let mut refused = std::collections::BTreeSet::new();
        for check in required {
            if let Some(refusal) = check(self, settled)
                && refused.insert(refusal.clone())
            {
                self.refuse(refusal);
            }
        }
    }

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

    fn refuse(&self, error: String) {
        #[cfg(not(spelter_function))]
        locked(&self.shared.declared).errors.push(error);
        #[cfg(spelter_function)]
        let _ = error;
    }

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

    pub(crate) fn take_run(&self) -> Option<Run> {
        if let Some(error) = locked(&self.shared.failed).take() {
            return Some(Box::new(move || Box::pin(async move { Err(error) })));
        }
        locked(&self.shared.run).take()
    }
}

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
