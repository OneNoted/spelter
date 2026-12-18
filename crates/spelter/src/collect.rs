//! Turning what a program declares into a stack document.
//!
//! This is the deploying half of a scope. A program built to run as a
//! function does not have it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use serde_json::Value as Json;
use spelter_core::{
    BoxFuture, Call, Data, Document, Error, Expr, Hidden, Hole, Inputs, Program, Result, SecretRef,
    Tree,
};

use crate::binding::Given;
use crate::resource::{Declaration, RemovalPolicy};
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
    /// Work at the settle step failed.
    pub(crate) settle_failed: bool,
    /// A dev session's declarations, which go with the session whatever
    /// they hold.
    pub(crate) disposable: bool,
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
        self.selection = spelter_engine::Selection::project_with(
            &mut self.document,
            &options.include,
            &options.exclude,
            crate::advice::rust,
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
    /// Nothing declared yet. A dev session's declarations are disposable.
    pub(crate) fn new(disposable: bool) -> Self {
        Declared {
            disposable,
            ..Declared::default()
        }
    }

    /// The prop `name` of the resource `id` as the program declared it,
    /// when it is plain data.
    pub(crate) fn prop(&self, id: &str, name: &str) -> Option<serde_json::Value> {
        let resource = &self.resources[*self.index.get(id)?];
        match &resource.inputs.props {
            Tree::Map(props) => props.get(name)?.as_plain(),
            _ => None,
        }
    }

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

    /// Where the resource `id` was declared, for a mistake that involves
    /// each place: `, at src/lib.rs:4:5 and src/lib.rs:9:5`.
    fn places(&self, id: &str) -> String {
        let places = self
            .sources
            .get(id)
            .into_iter()
            .flatten()
            .filter(|place| place.binding.is_none())
            .map(|place| format!("{}:{}:{}", place.file, place.line, place.column))
            .collect::<Vec<_>>();
        if places.is_empty() {
            return String::new();
        }
        format!(", at {}", places.join(" and "))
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

    /// Add a former ID to a resource already recorded.
    pub(crate) fn rename(
        &mut self,
        id: &str,
        kind: &str,
        previous: &str,
        caller: &std::panic::Location<'_>,
    ) {
        let former = crate::resource::former_id(id, previous);
        match self.index.get(id).map(|&at| &mut self.resources[at]) {
            Some(resource) if resource.kind == kind => {
                if !resource.former.contains(&former) {
                    resource.former.push(former);
                }
            }
            _ => self.errors.push(format!(
                "{kind} {id:?}: renamed_from names a resource the program has not added, at {caller}"
            )),
        }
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
            .map(|old| crate::resource::former_id(&id, old))
            .collect::<Vec<_>>();
        let (on_removal, protect) =
            if self.disposable && !declaration.lookup && kind != spelter_core::ACTION {
                // A dev session is disposable by definition: everything it
                // declares goes with it, with whatever it holds, on every
                // host, but what the program said to keep on the resource
                // itself, such as an object it adopts and must leave. This
                // is the one place that decides it.
                if declaration.retains {
                    (spelter_core::OnRemoval::Retain, false)
                } else {
                    (spelter_core::OnRemoval::Destroy, false)
                }
            } else {
                let on_removal = match declaration.removal {
                    Some(RemovalPolicy::Retain) => spelter_core::OnRemoval::Retain,
                    _ if declaration.destroys => spelter_core::OnRemoval::Destroy,
                    _ => spelter_core::OnRemoval::Delete,
                };
                (
                    on_removal,
                    declaration.removal == Some(RemovalPolicy::Protect),
                )
            };
        if let Some(&existing) = self.index.get(&id) {
            let existing = &self.resources[existing];
            let problem = if existing.kind != kind {
                format!(
                    "{id:?} is declared twice, as {} and as {kind}",
                    existing.kind
                )
            } else if existing.provider.local != declaration.local.unwrap_or_default() {
                format!("{id:?} has conflicting provider modes")
            } else if existing.provider.name != declaration.provider {
                format!("{id:?} has conflicting provider configurations")
            } else if existing.lookup != declaration.lookup {
                format!("{id:?} cannot be both managed and read-only")
            } else if existing.former != former {
                format!("{kind} {id:?} has conflicting rename histories")
            } else if existing.on_removal != on_removal {
                format!("{kind} {id:?} is declared twice with different removal policies")
            } else if existing.protect != protect {
                format!("{kind} {id:?} is declared twice with different protect policies")
            } else if existing.adopt != declaration.adopt {
                format!("{kind} {id:?} is declared twice with different adoption policies")
            } else if !self.kept.same_inputs(&existing.inputs, &inputs) {
                format!("{kind} {id:?} is declared twice with different props")
            } else {
                return;
            };
            let places = self.places(&id);
            self.errors.push(format!("{problem}{places}"));
            return;
        }
        self.index.insert(id.clone(), self.resources.len());
        self.resources.push(spelter_core::Resource {
            id,
            kind: kind.to_string(),
            on_removal,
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
        // Work at the settle step that failed may be what would have
        // declared a resource that something refers to, and its own error
        // says why. A reference left without its resource is reported
        // otherwise, beside any other mistake.
        let references = std::mem::take(&mut self.references);
        let report = !self.settle_failed;
        for (id, kind) in references.into_iter().filter(|_| report) {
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
