//! Turning what a program declares into a stack document.
//!
//! This is the deploying half of a scope. A program built to run as a
//! function does not have it.

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::panic::Location;
use std::sync::Arc;

use serde_json::Value as Json;
use spelter_core::{
    BoxFuture, Call, Data, Document, Error, Expr, Hidden, Hole, Inputs, Program, Result, SecretRef,
    Tree,
};

use crate::binding::Given;
use crate::resource::{Declaration, Declare, RemovalPolicy};
use crate::scope::Scope;
use crate::value::{Function, Later, Pending, SecretReader, Shared};

type Check = dyn Fn(&Json) -> Result<bool> + Send + Sync;

enum Operation {
    Function(Arc<Function>),
    Shared(Arc<dyn Shared>),
}

impl Operation {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Function(a), Self::Function(b)) => Arc::ptr_eq(a, b),
            (Self::Shared(a), Self::Shared(b)) => a.same(&**b),
            _ => false,
        }
    }

    fn run(&self, args: Vec<Data>) -> BoxFuture<'_, Result<Data>> {
        match self {
            Self::Function(f) => f(args),
            Self::Shared(task) => task.evaluate(),
        }
    }
}

struct Callback {
    operation: Operation,
    // Zero-argument computations belong to this evaluation, even if the
    // caller constructed the Output once and reuses it across deploys.
    result: tokio::sync::OnceCell<Data>,
}

/// What the program keeps for the engine to ask about: its functions and
/// its secrets. The document refers to them by number.
#[derive(Default)]
pub(crate) struct Kept {
    closures: Vec<Callback>,
    actions: BTreeMap<String, Arc<Function>>,
    checks: BTreeMap<String, Box<Check>>,
    held: Vec<Arc<Hidden>>,
    readers: HashMap<&'static str, SecretReader>,
}

impl Kept {
    fn register(&mut self, reader: SecretReader, errors: &mut Vec<String>) {
        let known = self.readers.entry(reader.name).or_insert(reader);
        if known.source != reader.source {
            errors.push(format!(
                "different SecretSource types use the same name {:?}. Use one type per source",
                reader.name
            ));
        }
    }

    fn intern(&mut self, operation: Operation) -> u32 {
        if let Some(id) = self
            .closures
            .iter()
            .position(|k| k.operation.same(&operation))
        {
            return id as u32;
        }
        let id = self.closures.len();
        self.closures.push(Callback {
            operation,
            result: tokio::sync::OnceCell::new(),
        });
        id as u32
    }

    /// Turn a value as the program built it into the document's form,
    /// keeping what the document can only point at.
    fn lower(&mut self, pending: &Pending, errors: &mut Vec<String>) -> Expr {
        pending.map_leaves(&mut |later| match later {
            Later::External(reference) => Tree::Leaf(Hole::External(reference.clone())),
            Later::Ref(reference) => Tree::Leaf(Hole::Ref(reference.clone())),
            Later::Concat(parts) => Tree::Leaf(Hole::Concat(
                parts.iter().map(|part| self.lower(part, errors)).collect(),
            )),
            Later::Shared(task) => Tree::Leaf(Hole::Call(Call {
                closure: self.intern(Operation::Shared(task.clone())),
                args: Vec::new(),
            })),
            Later::Call(function, arguments) => Tree::Leaf(Hole::Call(Call {
                closure: self.intern(Operation::Function(function.clone())),
                args: arguments
                    .iter()
                    .map(|argument| self.lower(argument, errors))
                    .collect(),
            })),
            Later::Named(reader) => {
                self.register(*reader, errors);
                Tree::Leaf(Hole::Secret(SecretRef::Named(reader.name.to_string())))
            }
            Later::Held(value) => {
                let known = self.held.iter().position(|kept| Arc::ptr_eq(kept, value));
                let number = known.unwrap_or_else(|| {
                    self.held.push(value.clone());
                    self.held.len() - 1
                });
                Tree::Leaf(Hole::Secret(SecretRef::Held(number as u32)))
            }
            Later::Failed(message) => {
                errors.push(message.clone());
                Tree::Null
            }
        })
    }
}

impl Program for Kept {
    fn action_valid(&self, id: &str, result: &Json) -> Result<bool> {
        self.checks.get(id).map_or(Ok(true), |check| check(result))
    }

    fn action<'a>(&'a self, id: &'a str, input: Data) -> BoxFuture<'a, Result<Data>> {
        match self.actions.get(id) {
            Some(action) => action(vec![input]),
            None => Box::pin(async move { Err(Error::invalid(format!("missing action {id}"))) }),
        }
    }

    fn call<'a>(&'a self, closure: u32, args: Vec<Data>) -> BoxFuture<'a, Result<Data>> {
        match self.closures.get(closure as usize) {
            Some(call) if args.is_empty() => Box::pin(async move {
                call.result
                    .get_or_try_init(|| call.operation.run(args))
                    .await
                    .cloned()
            }),
            Some(call) => call.operation.run(args),
            None => Box::pin(async move {
                Err(Error::msg(format!(
                    "spelter bug: the document calls function {closure}, which the program does not hold"
                )))
            }),
        }
    }

    fn secret_help(&self, name: &str) -> Option<String> {
        Some(
            self.readers
                .get(name)
                .and_then(|r| r.help)
                .map(str::to_owned)
                .unwrap_or_else(crate::secret::help),
        )
    }

    fn secret<'a>(&'a self, secret: &'a SecretRef) -> BoxFuture<'a, Result<Hidden>> {
        Box::pin(async move {
            match secret {
                SecretRef::Named(name) => Hidden::try_from(match self.readers.get(name.as_str()) {
                    Some(reader) => (reader.read)()?,
                    None => crate::secret::lookup(name)?,
                }),
                SecretRef::Held(number) => self
                    .held
                    .get(*number as usize)
                    .map(|value| (**value).clone())
                    .ok_or_else(|| {
                        Error::msg(format!(
                            "spelter bug: the document uses secret {number}, which the program does not hold"
                        ))
                    }),
            }
        })
    }
}

/// Which resource a capability that names a declared type uses.
///
/// A type lives where it is added: the scope that adds it and every scope
/// below use that one. Nothing is decided while the program runs, so the
/// order of its calls does not matter. A capability gets a placeholder,
/// and the document is rewritten once the program has finished.
#[derive(Default)]
pub(crate) struct Targets {
    /// The IDs each scope gave each declared type.
    added: HashMap<(TypeId, Vec<String>), BTreeSet<String>>,
    /// What was asked for, in order. The index is the placeholder.
    wanted: Vec<Wanted>,
    asked: HashMap<(TypeId, Vec<String>), usize>,
}

struct Wanted {
    declared_as: TypeId,
    name: &'static str,
    path: Vec<String>,
    declare: fn(&Scope) -> String,
    origins: Vec<&'static Location<'static>>,
}

/// What a placeholder stands for, once the program has finished.
pub(crate) enum Settled {
    /// The ID of what a scope added.
    Added(String),
    /// Nothing on the way to the root adds the type. Declare it there.
    Declare {
        declare: fn(&Scope) -> String,
        origins: Vec<&'static Location<'static>>,
    },
}

fn declare_at_root<D: Declare + Default + 'static>(root: &Scope) -> String {
    root.add(D::default()).id().to_owned()
}

impl Targets {
    /// The ID a capability is handed until the program has finished. No
    /// declared ID can look like it.
    pub(crate) fn placeholder(index: usize) -> String {
        format!("?{index}")
    }

    /// Remember that the scope at `path` added `D` as `id`.
    pub(crate) fn added(&mut self, declared_as: TypeId, path: &[String], id: &str) {
        self.added
            .entry((declared_as, path.to_vec()))
            .or_default()
            .insert(id.to_owned());
    }

    /// A capability in the scope at `path` names `D`.
    pub(crate) fn want<D: Declare + Default + 'static>(
        &mut self,
        path: &[String],
        origin: Option<&'static Location<'static>>,
    ) -> String {
        let key = (TypeId::of::<D>(), path.to_vec());
        let index = *self.asked.entry(key).or_insert_with(|| {
            self.wanted.push(Wanted {
                declared_as: TypeId::of::<D>(),
                name: std::any::type_name::<D>(),
                path: path.to_vec(),
                declare: declare_at_root::<D>,
                origins: Vec::new(),
            });
            self.wanted.len() - 1
        });
        let wanted = &mut self.wanted[index];
        if let Some(origin) = origin
            && !wanted.origins.contains(&origin)
        {
            wanted.origins.push(origin);
        }
        Self::placeholder(index)
    }

    /// Settle the placeholder `index`: the nearest scope at or above the
    /// one that asked that adds the type, or the root. `None` once every
    /// placeholder is settled.
    pub(crate) fn settle(&mut self, index: usize) -> Option<std::result::Result<Settled, String>> {
        let wanted = self.wanted.get_mut(index)?;
        let found = (0..=wanted.path.len()).rev().find_map(|depth| {
            self.added
                .get(&(wanted.declared_as, wanted.path[..depth].to_vec()))
                .map(|ids| (depth, ids))
        });
        Some(match found {
            Some((_, ids)) if ids.len() == 1 => Ok(Settled::Added(
                ids.iter().next().cloned().unwrap_or_default(),
            )),
            Some((depth, ids)) => Err(format!(
                "{} is added more than once in {}, as {}. A capability that names the type cannot choose. Add it once, or bind one with Scope::bind",
                wanted.name,
                match depth {
                    0 => "the root of the stack".to_string(),
                    _ => format!("scope {:?}", wanted.path[..depth].join("/")),
                },
                ids.iter()
                    .map(|id| format!("{id:?}"))
                    .collect::<Vec<_>>()
                    .join(" and "),
            )),
            None => Ok(Settled::Declare {
                declare: wanted.declare,
                origins: std::mem::take(&mut wanted.origins),
            }),
        })
    }
}

/// Point every reference to a placeholder at what it stands for.
fn rename(expr: &mut Expr, settled: &HashMap<String, String>) {
    match expr {
        Tree::Map(map) => map.values_mut().for_each(|value| rename(value, settled)),
        Tree::List(values) => values.iter_mut().for_each(|value| rename(value, settled)),
        Tree::Leaf(Hole::Ref(reference)) => {
            if let Some(id) = settled.get(&reference.resource) {
                reference.resource.clone_from(id);
            }
        }
        Tree::Leaf(Hole::Concat(parts)) => parts.iter_mut().for_each(|part| rename(part, settled)),
        Tree::Leaf(Hole::Call(call)) => call.args.iter_mut().for_each(|arg| rename(arg, settled)),
        _ => (),
    }
}

fn mentions(expr: &Expr, id: &str) -> bool {
    match expr {
        Tree::Map(map) => map.values().any(|value| mentions(value, id)),
        Tree::List(values) => values.iter().any(|value| mentions(value, id)),
        Tree::Leaf(Hole::Ref(reference)) => reference.resource == id,
        Tree::Leaf(Hole::Concat(parts)) => parts.iter().any(|part| mentions(part, id)),
        Tree::Leaf(Hole::Call(call)) => call.args.iter().any(|arg| mentions(arg, id)),
        _ => false,
    }
}

fn uses(resource: &spelter_core::Resource, id: &str) -> bool {
    resource.id != id
        && (mentions(&resource.inputs.props, id)
            || resource.inputs.given.values().any(|grant| {
                grant.on.iter().any(|on| on == id)
                    || mentions(&grant.allow, id)
                    || mentions(&grant.wiring, id)
            }))
}

/// Everything a program has declared so far.
#[derive(Default)]
pub(crate) struct Declared {
    pub(crate) sources: crate::Sources,
    resources: Vec<spelter_core::Resource>,
    index: HashMap<String, usize>,
    kept: Kept,
    pub(crate) errors: Vec<String>,
    pub(crate) references: Vec<(String, &'static str)>,
    /// Declared at the root because a capability named their type.
    pub(crate) implicit: Vec<String>,
}

/// Everything a program declared, once it is done.
pub(crate) struct Collected {
    pub(crate) selection: Option<spelter_engine::Selection>,
    pub(crate) sources: crate::Sources,
    pub(crate) document: Document,
    pub(crate) kept: Kept,
    pub(crate) providers: spelter_engine::Providers,
}

impl Collected {
    pub(crate) fn select(&mut self, options: &crate::Options) -> Result<()> {
        self.selection = spelter_engine::Selection::project(
            &mut self.document,
            &options.include,
            &options.exclude,
        )?;
        if self.selection.is_some() {
            let ids: std::collections::BTreeSet<_> = self
                .document
                .resources
                .iter()
                .map(|r| r.id.as_str())
                .collect();
            self.sources.retain(|id, _| ids.contains(id.as_str()));
        }
        Ok(())
    }

    /// An external document has not earned access to the host's environment.
    /// Check every request before reading the first one.
    pub(crate) fn require_registered_sources(&self) -> Result<()> {
        let inputs = self
            .document
            .resources
            .iter()
            .flat_map(|r| r.secret_inputs());
        let outputs = self.document.outputs.values().flat_map(Expr::named_secrets);
        for usage in inputs.chain(outputs) {
            if !self.kept.readers.contains_key(usage.name.as_str()) {
                return Err(Error::invalid(format!(
                    "unregistered secret {:?}. Register the source with Stack::provide_secret on the reviewing host",
                    usage.name
                )));
            }
        }
        Ok(())
    }

    /// Finish native build steps before handing a document to the engine.
    /// No state, secret, resource output or host credential is supplied to
    /// these functions. As with all native authoring, the program itself
    /// is trusted. Only the resulting public data crosses the boundary.
    pub(crate) async fn materialize(&mut self) -> Result<()> {
        for resource in &mut self.document.resources {
            let resolve = async {
                resource.inputs.props = self.kept.freeze(&resource.inputs.props).await?;
                for grant in resource.inputs.given.values_mut() {
                    grant.allow = self.kept.freeze(&grant.allow).await?;
                    grant.wiring = self.kept.freeze(&grant.wiring).await?;
                }
                Ok::<_, Error>(())
            };
            resolve.await.map_err(|e| e.context(&resource.id))?;
        }
        for (name, value) in &mut self.document.outputs {
            *value = self
                .kept
                .freeze(value)
                .await
                .map_err(|e| e.context(format!("output {name}")))?;
        }
        self.document.check_closed()
    }
}

impl Kept {
    fn freeze<'a>(&'a self, expr: &'a Expr) -> BoxFuture<'a, Result<Expr>> {
        Box::pin(async move {
            Ok(match expr {
                Tree::Map(map) => {
                    let mut out = BTreeMap::new();
                    for (key, value) in map {
                        out.insert(key.clone(), self.freeze(value).await?);
                    }
                    Tree::Map(out)
                }
                Tree::List(values) => Tree::List(self.freeze_all(values).await?),
                Tree::Leaf(Hole::Concat(values)) => {
                    Tree::Leaf(Hole::Concat(self.freeze_all(values).await?))
                }
                Tree::Leaf(Hole::Call(call)) => {
                    let mut args = Vec::new();
                    for input in &call.args {
                        let value = self.freeze(input).await?.as_plain().ok_or_else(|| {
                            Error::invalid(
                                "a saved plan cannot run a callback on a secret or resource output. Use a typed field or interpolate!",
                            )
                        })?;
                        args.push(Data::from(value));
                    }
                    let value =
                        self.call(call.closure, args)
                            .await?
                            .as_plain()
                            .ok_or_else(|| {
                                Error::invalid("a build result cannot contain private data")
                            })?;
                    Tree::from(value)
                }
                other => other.clone(),
            })
        })
    }

    async fn freeze_all(&self, values: &[Expr]) -> Result<Vec<Expr>> {
        let mut out = Vec::with_capacity(values.len());
        for value in values {
            out.push(self.freeze(value).await?);
        }
        Ok(out)
    }
}

impl Declared {
    pub(crate) fn provide_secret<S: crate::SecretSource>(&mut self) {
        self.kept
            .register(SecretReader::of::<S>(), &mut self.errors);
    }

    pub(crate) fn origin(
        &mut self,
        id: &str,
        binding: Option<String>,
        caller: &std::panic::Location<'_>,
    ) {
        self.sources
            .entry(id.to_owned())
            .or_default()
            .insert(crate::SourceLocation {
                binding,
                file: caller.file().into(),
                line: caller.line(),
                column: caller.column(),
            });
    }

    pub(crate) fn check(&mut self, id: String, valid: Box<Check>) {
        self.kept.checks.insert(id, valid);
    }

    pub(crate) fn action(&mut self, id: String, input: Pending, run: Arc<Function>) {
        if self.index.contains_key(&id) {
            self.errors.push(format!("action {id:?} is declared twice"));
            return;
        }
        let mut declaration = Declaration::new(&id);
        declaration.removal = Some(RemovalPolicy::Retain);
        declaration.props.insert("input".into(), input);
        self.kept.actions.insert(id.clone(), run);
        self.record(id, spelter_core::ACTION, &declaration, &Given::default());
    }

    /// Record one resource. Declaring the same one twice is the same as
    /// declaring it once; declaring it differently is a mistake.
    pub(crate) fn record(
        &mut self,
        id: String,
        kind: &'static str,
        declaration: &Declaration,
        given: &Given,
    ) {
        for (binding, caller) in &given.locations {
            self.origin(&id, Some(binding.clone()), caller);
        }
        let inputs = lower(declaration, given, self);
        let former = declaration
            .former
            .iter()
            .map(|old| {
                if let Some(absolute) = old.strip_prefix('/') {
                    absolute.to_string()
                } else if let Some((parent, _)) = id.rsplit_once('/') {
                    format!("{parent}/{old}")
                } else {
                    old.clone()
                }
            })
            .collect::<Vec<_>>();
        let retain = declaration.removal == Some(RemovalPolicy::Retain);
        let protect = declaration.removal == Some(RemovalPolicy::Protect);
        if let Some(&existing) = self.index.get(&id) {
            let existing = &self.resources[existing];
            if existing.kind != kind {
                let message = format!(
                    "{id:?} is declared twice, as {} and as {kind}",
                    existing.kind
                );
                self.errors.push(message);
            } else if existing.provider.local != declaration.local.unwrap_or_default() {
                self.errors
                    .push(format!("{id:?} has conflicting provider modes"));
            } else if existing.provider.name != declaration.provider {
                self.errors
                    .push(format!("{id:?} has conflicting provider configurations"));
            } else if existing.lookup != declaration.lookup {
                self.errors
                    .push(format!("{id:?} cannot be both managed and read-only"));
            } else if existing.former != former {
                self.errors
                    .push(format!("{kind} {id:?} has conflicting rename histories"));
            } else if existing.retain != retain {
                self.errors.push(format!(
                    "{kind} {id:?} is declared twice with different retain policies"
                ));
            } else if existing.protect != protect {
                self.errors.push(format!(
                    "{kind} {id:?} is declared twice with different protect policies"
                ));
            } else if existing.adopt != declaration.adopt {
                self.errors.push(format!(
                    "{kind} {id:?} is declared twice with different adoption policies"
                ));
            } else if !self.kept.same_inputs(&existing.inputs, &inputs) {
                self.errors.push(format!(
                    "{kind} {id:?} is declared twice with different props"
                ));
            }
            return;
        }
        self.index.insert(id.clone(), self.resources.len());
        self.resources.push(spelter_core::Resource {
            id,
            kind: kind.to_string(),
            retain,
            protect,
            adopt: declaration.adopt,
            lookup: declaration.lookup,
            provider: spelter_core::ProviderConfig {
                local: declaration.local.unwrap_or_default(),
                name: declaration.provider.clone(),
            },
            former,
            inputs,
        });
    }

    /// Everything declared, as a document, with what the program keeps for
    /// the engine.
    pub(crate) fn finish(
        &mut self,
        stack: &str,
        stage: &str,
        outputs: Vec<(String, Pending)>,
        settled: &HashMap<String, String>,
    ) -> Result<(Document, Kept)> {
        let mut resolved = BTreeMap::new();
        for (name, value) in &outputs {
            let mut value = self.kept.lower(value, &mut self.errors);
            rename(&mut value, settled);
            resolved.insert(name.clone(), value);
        }
        for resource in &mut self.resources {
            rename(&mut resource.inputs.props, settled);
            for grant in resource.inputs.given.values_mut() {
                rename(&mut grant.allow, settled);
                rename(&mut grant.wiring, settled);
                for id in &mut grant.on {
                    if let Some(settled) = settled.get(id) {
                        id.clone_from(settled);
                    }
                }
                let mut seen = BTreeSet::new();
                grant.on.retain(|id| seen.insert(id.clone()));
            }
        }
        // A resource declared for a capability goes just before the first
        // resource that uses it, so a plan reads in the order of the deploy.
        for id in std::mem::take(&mut self.implicit) {
            let Some(at) = self.resources.iter().position(|r| r.id == id) else {
                continue;
            };
            if let Some(user) = self.resources[..at].iter().position(|r| uses(r, &id)) {
                let resource = self.resources.remove(at);
                self.resources.insert(user, resource);
            }
        }
        for (id, kind) in self.references.drain(..) {
            if self
                .index
                .get(&id)
                .is_none_or(|&i| self.resources[i].kind != kind)
            {
                self.errors
                    .push(format!("reference to {id:?} requires a declared {kind}"));
            }
        }
        if !self.errors.is_empty() {
            return Err(Error::invalid(self.errors.join("\n")));
        }
        let document = Document {
            stack: stack.to_string(),
            stage: stage.to_string(),
            resources: std::mem::take(&mut self.resources),
            outputs: resolved,
        };
        self.index.clear();
        document.check()?;
        Ok((document, std::mem::take(&mut self.kept)))
    }
}

impl Kept {
    /// Declaring a resource twice builds its closures and held secrets twice.
    /// Shared requests have meaningful equality, so their interned IDs must agree.
    fn same(&self, a: &Expr, b: &Expr) -> bool {
        match (a, b) {
            (Tree::Leaf(Hole::Call(a)), Tree::Leaf(Hole::Call(b))) => {
                let ordinary = |c: &Call| {
                    matches!(
                        self.closures[c.closure as usize].operation,
                        Operation::Function(_)
                    )
                };
                (a.closure == b.closure || (ordinary(a) && ordinary(b)))
                    && a.args.len() == b.args.len()
                    && a.args.iter().zip(&b.args).all(|(a, b)| self.same(a, b))
            }
            (Tree::Leaf(Hole::Concat(a)), Tree::Leaf(Hole::Concat(b))) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| self.same(a, b))
            }
            (
                Tree::Leaf(Hole::Secret(SecretRef::Held(_))),
                Tree::Leaf(Hole::Secret(SecretRef::Held(_))),
            ) => true,
            (Tree::List(a), Tree::List(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| self.same(a, b))
            }
            (Tree::Map(a), Tree::Map(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .all(|(key, value)| b.get(key).is_some_and(|other| self.same(value, other)))
            }
            (a, b) => a == b,
        }
    }

    fn same_inputs(&self, a: &Inputs<Hole>, b: &Inputs<Hole>) -> bool {
        self.same(&a.props, &b.props)
            && a.given.len() == b.given.len()
            && a.given.iter().all(|(field, a)| {
                b.given.get(field).is_some_and(|b| {
                    a.capability == b.capability
                        && a.on == b.on
                        && self.same(&a.allow, &b.allow)
                        && self.same(&a.wiring, &b.wiring)
                })
            })
    }
}

/// A declaration and what its code is given, in the document's form.
fn lower(declaration: &Declaration, given: &Given, declared: &mut Declared) -> Inputs<Hole> {
    let (kept, errors) = (&mut declared.kept, &mut declared.errors);
    let props = declaration
        .props
        .iter()
        .map(|(name, value)| (name.clone(), kept.lower(value, errors)))
        .collect();
    let given = given
        .by_field
        .iter()
        .map(|(field, granted)| {
            (
                field.clone(),
                spelter_core::Given {
                    capability: granted.capability.clone(),
                    may: granted.may.clone(),
                    on: granted.on.clone(),
                    allow: Tree::List(
                        granted
                            .allow
                            .iter()
                            .map(|allow| kept.lower(allow, errors))
                            .collect(),
                    ),
                    wiring: kept.lower(&granted.wiring, errors),
                },
            )
        })
        .collect();
    Inputs {
        props: Tree::Map(props),
        given,
    }
}
