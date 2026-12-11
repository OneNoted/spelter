//! Where resources are declared.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::error::{Error, Result};
use crate::output::Template;
use crate::provider::Providers;
use crate::resource::{Declaration, Handle, PlanHook, Resource, RuntimeHook, StackInfo};

/// Which of its two lives a spelter program is living.
///
/// The same program runs when you deploy and again inside every function it
/// deployed. Declaring resources means "record what should exist" in the
/// first case and "nothing" in the second.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Deploying, planning or destroying: declarations are collected.
    Plan,
    /// Running inside a deployed function with this fully qualified name.
    Runtime {
        /// The function this process is.
        function: String,
    },
}

/// One declared resource, as the engine sees it.
pub(crate) struct Declared {
    pub(crate) fqn: String,
    pub(crate) id: String,
    pub(crate) resource_type: &'static str,
    pub(crate) props: Template,
    pub(crate) bindings: Vec<Template>,
    pub(crate) retain: bool,
    pub(crate) immutable: &'static [&'static str],
}

impl Declared {
    /// The fully qualified names of the resources this one depends on.
    pub(crate) fn upstream(&self) -> BTreeSet<String> {
        let mut names = self.props.upstream();
        for binding in &self.bindings {
            names.extend(binding.upstream());
        }
        names.remove(&self.fqn);
        names
    }
}

#[derive(Default)]
struct Registry {
    nodes: Vec<Declared>,
    index: HashMap<String, usize>,
    providers: Providers,
    plan_hooks: VecDeque<(String, PlanHook)>,
    runtime_hook: Option<(String, RuntimeHook)>,
    errors: Vec<String>,
}

struct Shared {
    info: StackInfo,
    phase: Phase,
    registry: Mutex<Registry>,
}

/// The stack a program is declaring resources on.
///
/// `P` is the stack's providers. It decides what can be declared:
/// [`Scope::add`] only accepts a resource whose provider `P` holds.
/// Cloning a scope is cheap and yields the same stack.
pub struct Scope<P = ()> {
    shared: Arc<Shared>,
    path: Arc<Vec<String>>,
    providers: Arc<P>,
}

impl<P> Clone for Scope<P> {
    fn clone(&self) -> Self {
        Scope {
            shared: self.shared.clone(),
            path: self.path.clone(),
            providers: self.providers.clone(),
        }
    }
}

impl<P> Scope<P> {
    pub(crate) fn new(stack: &str, stage: &str, phase: Phase, providers: Arc<P>) -> Self {
        Scope {
            shared: Arc::new(Shared {
                info: StackInfo {
                    name: stack.to_string(),
                    stage: stage.to_string(),
                },
                phase,
                registry: Mutex::new(Registry::default()),
            }),
            path: Arc::new(Vec::new()),
            providers,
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

    /// The stack's providers.
    pub fn providers(&self) -> &P {
        &self.providers
    }

    /// A nested namespace. Resources declared on it get `name/` in front of
    /// their fully qualified name, so two components can each have a
    /// resource called `Bucket`.
    pub fn scope(&self, name: &str) -> Scope<P> {
        let mut path = (*self.path).clone();
        path.push(name.to_string());
        Scope {
            shared: self.shared.clone(),
            path: Arc::new(path),
            providers: self.providers.clone(),
        }
    }

    /// The root of this scope's stack, whatever namespace `self` is in.
    pub fn root(&self) -> Scope<P> {
        Scope {
            shared: self.shared.clone(),
            path: Arc::new(Vec::new()),
            providers: self.providers.clone(),
        }
    }

    /// Declare that a resource should exist and get a typed handle to it.
    ///
    /// Nothing is created here. The engine compares everything declared with
    /// the last deploy and applies the difference. Declaring the same
    /// resource twice is the same as declaring it once.
    ///
    /// It only compiles if the stack holds the provider of everything the
    /// declaration needs.
    pub fn add<D: Declaration<P>>(&self, declaration: D) -> Handle<D::Resource> {
        // Runs before the registry is locked: a declaration may declare
        // other resources while it turns itself into one.
        let declaration = declaration.into_resource(self);
        let id = declaration.meta().id.clone();
        let mut segments = (*self.path).clone();
        segments.push(id.clone());
        let fqn = segments.join("/");
        let handle = Handle::new(&fqn);
        let resource_type = <D::Resource as Resource>::TYPE;

        let mut registry = self.registry();
        if let Err(reason) = validate_id(&id) {
            registry
                .errors
                .push(format!("{resource_type} {fqn:?}: {reason}"));
            return handle;
        }

        match &self.shared.phase {
            Phase::Runtime { function } => {
                if *function == fqn
                    && registry.runtime_hook.is_none()
                    && let Some(hook) = declaration.hooks().runtime
                {
                    registry.runtime_hook = Some((fqn, hook));
                }
            }
            Phase::Plan => {
                let props = match Template::capture(&declaration) {
                    Ok(props) => props,
                    Err(error) => {
                        registry.errors.push(format!(
                            "{resource_type} {fqn:?}: props cannot be serialized: {error}"
                        ));
                        return handle;
                    }
                };
                if let Some(&existing) = registry.index.get(&fqn) {
                    let existing = &registry.nodes[existing];
                    if existing.resource_type != resource_type {
                        let message = format!(
                            "{fqn:?} is declared twice, as {} and as {resource_type}",
                            existing.resource_type
                        );
                        registry.errors.push(message);
                    } else if existing.props.json != props.json {
                        let message = format!(
                            "{resource_type} {fqn:?} is declared twice with different props"
                        );
                        registry.errors.push(message);
                    }
                    return handle;
                }
                if !registry.providers.contains(resource_type) {
                    registry
                        .providers
                        .insert::<D::Resource>(D::provider(&self.providers));
                }
                let index = registry.nodes.len();
                registry.index.insert(fqn.clone(), index);
                registry.nodes.push(Declared {
                    fqn: fqn.clone(),
                    id,
                    resource_type,
                    props,
                    bindings: Vec::new(),
                    retain: declaration.meta().retain,
                    immutable: <D::Resource as Resource>::immutable_props(),
                });
                if let Some(hook) = declaration.hooks().plan {
                    registry.plan_hooks.push_back((fqn, hook));
                }
            }
        }
        handle
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.shared
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Run the plan hook of every function declared so far, and of any
    /// they declare in turn, recording the bindings each one makes.
    pub(crate) async fn run_plan_hooks(&self) -> Result<()> {
        loop {
            let next = self.registry().plan_hooks.pop_front();
            let Some((fqn, hook)) = next else {
                return Ok(());
            };
            let bindings = hook()
                .await
                .map_err(|error| error.context(format!("preparing {fqn}")))?;
            let mut registry = self.registry();
            if let Some(&index) = registry.index.get(&fqn) {
                registry.nodes[index].bindings = bindings.into_iter().map(|b| b.0).collect();
            }
        }
    }

    /// Everything declared, in declaration order, and the providers the
    /// declarations brought with them.
    pub(crate) fn take_declared(&self) -> Result<(Vec<Declared>, Providers)> {
        let mut registry = self.registry();
        if !registry.errors.is_empty() {
            return Err(Error::msg(registry.errors.join("\n")));
        }
        registry.index.clear();
        Ok((
            std::mem::take(&mut registry.nodes),
            std::mem::take(&mut registry.providers),
        ))
    }

    /// The code of the function this process is, if the program declared it.
    pub(crate) fn take_runtime_hook(&self) -> Option<(String, RuntimeHook)> {
        self.registry().runtime_hook.take()
    }
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("the logical ID is empty".to_string());
    }
    let valid = id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        return Err(format!(
            "the logical ID {id:?} may only contain letters, digits, '-', '_' and '.'"
        ));
    }
    if id.contains("__") {
        return Err(format!("the logical ID {id:?} may not contain \"__\""));
    }
    Ok(())
}

/// The key under which a resource's bindings name it, for example in
/// environment variables: `Uploads` becomes `UPLOADS`, `Api/Jobs` becomes
/// `API_JOBS`. It depends only on the fully qualified name, so the plan
/// phase and the runtime phase agree on it without sharing any state.
pub fn binding_key(fqn: &str) -> String {
    let mut key = String::with_capacity(fqn.len());
    let mut previous_lower = false;
    for c in fqn.chars() {
        if c.is_ascii_alphanumeric() {
            if c.is_ascii_uppercase() && previous_lower {
                key.push('_');
            }
            key.push(c.to_ascii_uppercase());
            previous_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        } else {
            if !key.ends_with('_') {
                key.push('_');
            }
            previous_lower = false;
        }
    }
    key
}
