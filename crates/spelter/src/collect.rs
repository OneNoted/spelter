//! Turning what a program declares into a stack document.
//!
//! This is the deploying half of a scope. A program built to run as a
//! function does not have it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::Value as Json;
use spelter_core::{
    BoxFuture, Call, Data, Document, Error, Expr, Hole, Inputs, Program, Result, SecretRef, Tree,
};

use crate::binding::Given;
use crate::resource::{Declaration, RemovalPolicy};
use crate::value::{Function, Later, Pending, SecretReader};

type Check = dyn Fn(&Json) -> Result<bool> + Send + Sync;

struct Callback {
    function: Arc<Function>,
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
    held: Vec<Arc<Json>>,
    readers: HashMap<&'static str, SecretReader>,
}

impl Kept {
    /// Turn a value as the program built it into the document's form,
    /// keeping what the document can only point at.
    fn lower(&mut self, pending: &Pending, errors: &mut Vec<String>) -> Expr {
        pending.map_leaves(&mut |later| match later {
            Later::External(reference) => Tree::Leaf(Hole::External(reference.clone())),
            Later::Ref(reference) => Tree::Leaf(Hole::Ref(reference.clone())),
            Later::Concat(parts) => Tree::Leaf(Hole::Concat(
                parts.iter().map(|part| self.lower(part, errors)).collect(),
            )),
            Later::Call(function, arguments) => {
                let known = self
                    .closures
                    .iter()
                    .position(|kept| Arc::ptr_eq(&kept.function, function));
                let closure = known.unwrap_or_else(|| {
                    self.closures.push(Callback {
                        function: function.clone(),
                        result: tokio::sync::OnceCell::new(),
                    });
                    self.closures.len() - 1
                });
                Tree::Leaf(Hole::Call(Call {
                    closure: closure as u32,
                    args: arguments
                        .iter()
                        .map(|argument| self.lower(argument, errors))
                        .collect(),
                }))
            }
            Later::Named(name, reader) => {
                self.readers.insert(name, *reader);
                Tree::Leaf(Hole::Secret(SecretRef::Named(name.to_string())))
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
                    .get_or_try_init(|| (call.function)(args))
                    .await
                    .cloned()
            }),
            Some(call) => (call.function)(args),
            None => Box::pin(async move {
                Err(Error::msg(format!(
                    "spelter bug: the document calls function {closure}, which the program does not hold"
                )))
            }),
        }
    }

    fn secret<'a>(&'a self, secret: &'a SecretRef) -> BoxFuture<'a, Result<Json>> {
        Box::pin(async move {
            match secret {
                SecretRef::Named(name) => match self.readers.get(name.as_str()) {
                    Some(read) => Ok(Json::String(read()?.into_exposed())),
                    None => Ok(Json::String(crate::secret::lookup(name)?.into_exposed())),
                },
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

/// Everything a program has declared so far.
#[derive(Default)]
pub(crate) struct Declared {
    resources: Vec<spelter_core::Resource>,
    index: HashMap<String, usize>,
    kept: Kept,
    pub(crate) errors: Vec<String>,
    pub(crate) references: Vec<(String, &'static str)>,
}

/// Everything a program declared, once it is done.
pub(crate) struct Collected {
    pub(crate) document: Document,
    pub(crate) kept: Kept,
    pub(crate) providers: spelter_engine::Providers,
}

impl Declared {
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
            } else if existing.local != declaration.local.unwrap_or_default() {
                self.errors
                    .push(format!("{id:?} has conflicting provider modes"));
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
            } else if !same_inputs(&existing.inputs, &inputs) {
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
            local: declaration.local.unwrap_or_default(),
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
    ) -> Result<(Document, Kept)> {
        let mut resolved = BTreeMap::new();
        for (name, value) in &outputs {
            resolved.insert(name.clone(), self.kept.lower(value, &mut self.errors));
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

/// True if two values say the same thing. Functions and held secrets are
/// compared by where they are, not by their number: declaring a resource
/// twice builds each of them twice.
fn same(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Tree::Leaf(Hole::Call(a)), Tree::Leaf(Hole::Call(b))) => {
            a.args.len() == b.args.len() && a.args.iter().zip(&b.args).all(|(a, b)| same(a, b))
        }
        (Tree::Leaf(Hole::Concat(a)), Tree::Leaf(Hole::Concat(b))) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (
            Tree::Leaf(Hole::Secret(SecretRef::Held(_))),
            Tree::Leaf(Hole::Secret(SecretRef::Held(_))),
        ) => true,
        (Tree::List(a), Tree::List(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Tree::Map(a), Tree::Map(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| same(value, other)))
        }
        (a, b) => a == b,
    }
}

fn same_inputs(a: &Inputs<Hole>, b: &Inputs<Hole>) -> bool {
    same(&a.props, &b.props)
        && a.given.len() == b.given.len()
        && a.given.iter().all(|(field, a)| {
            b.given.get(field).is_some_and(|b| {
                a.capability == b.capability
                    && a.on == b.on
                    && same(&a.allow, &b.allow)
                    && same(&a.wiring, &b.wiring)
            })
        })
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
