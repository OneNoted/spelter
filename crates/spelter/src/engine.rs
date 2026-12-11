//! The engine: compare what a program declares with what state records,
//! then make the cloud match.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use futures::future::{LocalBoxFuture, join_all};
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;

use crate::error::{Error, Result, ResultExt};
use crate::naming::new_instance_id;
use crate::output::{Resolved, Template, holds_secret, seal};
use crate::plan::{Action, Change, Plan, binding_changes, prop_changes};
use crate::provider::{Context, Diff, ErasedProvider, Found, Providers};
use crate::scope::Declared;
use crate::state::{Generation, ResourceState, StateStore, Status};

/// Something that happened to one resource during an apply.
#[derive(Clone, Debug)]
pub enum Event<'a> {
    /// A provider call is about to start.
    Started {
        /// The fully qualified name of the resource.
        fqn: &'a str,
        /// Its type.
        resource_type: &'a str,
        /// What is being done.
        action: Action,
    },
    /// The resource reached its desired state.
    Finished {
        /// The fully qualified name of the resource.
        fqn: &'a str,
        /// Its type.
        resource_type: &'a str,
        /// What was done.
        action: Action,
        /// How long it took.
        elapsed: Duration,
    },
    /// The provider failed. State keeps what was in progress, so the next
    /// deploy picks it up.
    Failed {
        /// The fully qualified name of the resource.
        fqn: &'a str,
        /// Its type.
        resource_type: &'a str,
        /// Why it failed.
        error: &'a str,
    },
    /// Nothing was attempted, because something this depends on failed.
    Skipped {
        /// The fully qualified name of the resource.
        fqn: &'a str,
        /// Its type.
        resource_type: &'a str,
        /// The resource whose failure caused the skip.
        because: &'a str,
    },
}

/// Receives progress while a plan is applied.
pub trait Reporter: Send + Sync {
    /// Called once per event, in the order they happen.
    fn event(&self, event: Event<'_>);
}

/// A reporter that ignores everything.
pub struct Silent;

impl Reporter for Silent {
    fn event(&self, _: Event<'_>) {}
}

/// What a program declared.
pub(crate) struct Desired {
    pub(crate) nodes: Vec<Declared>,
    pub(crate) outputs: Option<Template>,
}

impl Desired {
    /// Nothing declared: applying this destroys the stage.
    pub(crate) fn nothing() -> Self {
        Desired {
            nodes: Vec::new(),
            outputs: None,
        }
    }
}

/// What an apply did.
pub(crate) struct Applied {
    pub(crate) changes: Vec<(String, Action)>,
    pub(crate) attrs: BTreeMap<String, Value>,
    pub(crate) outputs: Value,
}

pub(crate) struct Engine<'a> {
    pub(crate) stack: &'a str,
    pub(crate) stage: &'a str,
    pub(crate) providers: &'a Providers,
    pub(crate) state: &'a dyn StateStore,
    pub(crate) reporter: &'a dyn Reporter,
    pub(crate) adopt: bool,
}

/// The declared resources as a dependency graph.
struct Graph {
    upstream: Vec<Vec<usize>>,
    downstream: Vec<Vec<usize>>,
    /// Indices with every resource after the ones it depends on.
    order: Vec<usize>,
}

impl Graph {
    fn new(nodes: &[Declared]) -> Result<Graph> {
        let index: HashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, node)| (node.fqn.as_str(), i))
            .collect();
        let mut upstream = vec![Vec::new(); nodes.len()];
        let mut downstream = vec![Vec::new(); nodes.len()];
        for (i, node) in nodes.iter().enumerate() {
            for name in node.upstream() {
                let Some(&dependency) = index.get(name.as_str()) else {
                    return Err(Error::msg(format!(
                        "{} depends on {name}, which is not declared in this stack",
                        node.fqn
                    )));
                };
                upstream[i].push(dependency);
                downstream[dependency].push(i);
            }
        }
        let mut waiting: Vec<usize> = upstream.iter().map(Vec::len).collect();
        let mut ready: Vec<usize> = (0..nodes.len()).filter(|&i| waiting[i] == 0).collect();
        let mut order = Vec::with_capacity(nodes.len());
        while let Some(i) = ready.pop() {
            order.push(i);
            for &dependent in &downstream[i] {
                waiting[dependent] -= 1;
                if waiting[dependent] == 0 {
                    ready.push(dependent);
                }
            }
        }
        if order.len() < nodes.len() {
            let cycle: Vec<&str> = (0..nodes.len())
                .filter(|&i| waiting[i] > 0)
                .map(|i| nodes[i].fqn.as_str())
                .collect();
            return Err(Error::msg(format!(
                "these resources depend on each other in a cycle through their props: {}",
                cycle.join(", ")
            )));
        }
        Ok(Graph {
            upstream,
            downstream,
            order,
        })
    }
}

/// A node's props and bindings with every output replaced by its value.
struct Inputs {
    /// What the provider is given.
    props: Value,
    bindings: Vec<Value>,
    /// What state is given: the same, with every secret value replaced by
    /// a fingerprint.
    sealed_props: Value,
    sealed_bindings: Vec<Value>,
}

/// Resolve a node's props and bindings, and seal a copy for state against
/// the record of the last deploy. `None` while something upstream has no
/// known attributes; the partially resolved props, sealed, are returned
/// for display either way.
fn resolve(
    node: &Declared,
    known: &HashMap<String, Value>,
    prior: Option<&ResourceState>,
) -> Result<(Option<Inputs>, Value)> {
    let lookup = |fqn: &str| known.get(fqn).cloned();
    let failed = |error: Error| error.context(format!("resolving the inputs of {}", node.fqn));
    let (props, mut complete) = match node.props.resolve(&lookup).map_err(failed)? {
        Resolved::Complete(props) => (props, true),
        Resolved::Partial(props) => (props, false),
    };
    let mut bindings = Vec::with_capacity(node.bindings.len());
    for binding in &node.bindings {
        match binding.resolve(&lookup).map_err(failed)? {
            Resolved::Complete(binding) => bindings.push(binding),
            Resolved::Partial(_) => complete = false,
        }
    }
    let sealed_props = seal(&props, prior.map(|prior| &prior.props))?;
    if !complete {
        return Ok((None, sealed_props));
    }
    let prior_bindings = prior.map(|prior| Value::Array(prior.bindings.clone()));
    let sealed_bindings = match seal(&Value::Array(bindings.clone()), prior_bindings.as_ref())? {
        Value::Array(sealed) => sealed,
        _ => Vec::new(),
    };
    let display = sealed_props.clone();
    Ok((
        Some(Inputs {
            props,
            bindings,
            sealed_props,
            sealed_bindings,
        }),
        display,
    ))
}

/// State never holds a secret value, and a secret a provider generated
/// cannot be recovered from a fingerprint. Refuse it rather than lose it
/// or write it down.
fn refuse_secret_attrs(node: &Declared, attrs: &Value) -> Result<()> {
    if holds_secret(attrs) {
        return Err(Error::msg(format!(
            "{} returned a secret among its attributes. spelter does not write secret values to state, and keeping a generated secret needs encrypted state, which does not exist yet",
            node.resource_type
        )));
    }
    Ok(())
}

/// Replace if a prop marked immutable changed, otherwise update in place.
fn default_diff(immutable: &[&str], olds: &Value, news: &Value) -> Diff {
    let changed = immutable
        .iter()
        .any(|name| olds.get(name) != news.get(name));
    if changed {
        Diff::replace()
    } else {
        Diff::Update
    }
}

enum Step {
    Done,
    Failed,
    Skipped,
}

struct Outcome {
    action: Action,
    attrs: Value,
}

/// A cloud object that must go: a resource that is no longer declared, or
/// a generation that has been replaced.
struct Doomed {
    row: ResourceState,
    /// True for a whole undeclared resource, false for the replaced
    /// generations of a resource that is still declared.
    orphan: bool,
    upstream: BTreeSet<String>,
}

impl<'a> Engine<'a> {
    fn context<'b>(&'b self, fqn: &'b str, id: &'b str, instance_id: &'b str) -> Context<'b> {
        Context {
            stack: self.stack,
            stage: self.stage,
            id,
            fqn,
            instance_id,
        }
    }

    async fn rows(&self) -> Result<BTreeMap<String, ResourceState>> {
        let rows = self
            .state
            .list(self.stack, self.stage)
            .await
            .context("reading state")?;
        Ok(rows.into_iter().map(|row| (row.fqn.clone(), row)).collect())
    }

    async fn save(&self, row: &ResourceState) -> Result<()> {
        self.state
            .put(self.stack, self.stage, row)
            .await
            .with_context(|| format!("saving the state of {}", row.fqn))
    }

    /// How to bring a deployed resource to new, fully resolved inputs.
    async fn decide(
        &self,
        node: &Declared,
        prior: &ResourceState,
        inputs: &Inputs,
    ) -> Result<Diff> {
        let interrupted = prior.status == Status::Updating;
        let unchanged =
            prior.props == inputs.sealed_props && prior.bindings == inputs.sealed_bindings;
        let Some(attrs) = &prior.attrs else {
            return Ok(Diff::Update);
        };
        if unchanged && !interrupted {
            return Ok(Diff::Noop);
        }
        let provider = self.providers.get(node.resource_type)?;
        let cx = self.context(&node.fqn, &node.id, &prior.instance_id);
        let diff = provider
            .diff(cx, &inputs.props, &prior.props, attrs, &inputs.bindings)
            .await?
            .unwrap_or_else(|| default_diff(node.immutable, &prior.props, &inputs.sealed_props));
        // An update that was interrupted left the cloud in an unknown
        // state, so it has to run again even if the props now match.
        Ok(if diff == Diff::Noop && interrupted {
            Diff::Update
        } else {
            diff
        })
    }

    /// Work out what a deploy would do, without doing it.
    ///
    /// The plan is a preview. A resource whose inputs depend on something
    /// that is about to be created cannot be compared yet and is shown as
    /// an update; the apply decides again once the real values are known.
    pub(crate) async fn plan(&self, desired: &Desired) -> Result<Plan> {
        let graph = Graph::new(&desired.nodes)?;
        let rows = self.rows().await?;
        let mut known: HashMap<String, Value> = HashMap::new();
        let mut changes: Vec<Option<Change>> = desired.nodes.iter().map(|_| None).collect();

        for &i in &graph.order {
            let node = &desired.nodes[i];
            self.providers.get(node.resource_type)?;
            let prior = rows.get(&node.fqn);
            let (inputs, display) = resolve(node, &known, prior)?;
            let mut props = Vec::new();
            let action = match prior {
                None => Action::Create,
                Some(prior) if prior.resource_type != node.resource_type => {
                    return Err(Error::msg(format!(
                        "{} was deployed as {} and is now declared as {}; give the new resource a different ID",
                        node.fqn, prior.resource_type, node.resource_type
                    )));
                }
                Some(prior) => match prior.status {
                    Status::Creating | Status::Deleting => Action::Create,
                    Status::Replacing => Action::Replace,
                    Status::Created | Status::Updating => {
                        let diff = match &inputs {
                            Some(inputs) => self.decide(node, prior, inputs).await?,
                            None => Diff::Update,
                        };
                        if diff != Diff::Noop {
                            props = prop_changes(&prior.props, &display);
                            if let Some(inputs) = &inputs {
                                props.extend(binding_changes(
                                    &prior.bindings,
                                    &inputs.sealed_bindings,
                                ));
                            }
                        }
                        match diff {
                            Diff::Noop => Action::Noop,
                            Diff::Update => Action::Update,
                            Diff::Replace { .. } => Action::Replace,
                        }
                    }
                },
            };
            // Attributes usually survive an update, so dependents are
            // previewed against the current ones.
            if matches!(action, Action::Noop | Action::Update)
                && let Some(attrs) = prior.and_then(|prior| prior.attrs.clone())
            {
                known.insert(node.fqn.clone(), attrs);
            }
            changes[i] = Some(Change {
                fqn: node.fqn.clone(),
                resource_type: node.resource_type.to_string(),
                action,
                props,
            });
        }

        let declared: BTreeSet<&str> = desired.nodes.iter().map(|node| node.fqn.as_str()).collect();
        let mut changes: Vec<Change> = changes.into_iter().flatten().collect();
        for (fqn, row) in &rows {
            if declared.contains(fqn.as_str()) {
                continue;
            }
            if !row.retain {
                self.providers.get(&row.resource_type)?;
            }
            changes.push(Change {
                fqn: fqn.clone(),
                resource_type: row.resource_type.clone(),
                action: if row.retain {
                    Action::Forget
                } else {
                    Action::Delete
                },
                props: Vec::new(),
            });
        }
        Ok(Plan {
            stack: self.stack.to_string(),
            stage: self.stage.to_string(),
            changes,
        })
    }

    /// Make the cloud match what was declared.
    ///
    /// Resources are reconciled as soon as everything they depend on is
    /// done, independent ones at the same time. Deletes come last, in
    /// reverse dependency order, and only if every reconcile succeeded.
    pub(crate) async fn apply(&self, desired: &Desired) -> Result<Applied> {
        let nodes = &desired.nodes;
        let graph = Graph::new(nodes)?;
        for node in nodes {
            self.providers.get(node.resource_type)?;
        }
        let mut rows = self.rows().await?;
        let mut known: HashMap<String, Value> = HashMap::new();
        let mut steps: Vec<Option<Step>> = nodes.iter().map(|_| None).collect();
        let mut changes: Vec<(String, Action)> = Vec::new();
        let mut failures: Vec<String> = Vec::new();

        let mut waiting: Vec<usize> = graph.upstream.iter().map(Vec::len).collect();
        let mut ready: Vec<usize> = (0..nodes.len()).filter(|&i| waiting[i] == 0).collect();
        let mut running: FuturesUnordered<LocalBoxFuture<'_, (usize, Result<Outcome>)>> =
            FuturesUnordered::new();

        loop {
            while let Some(i) = ready.pop() {
                let node = &nodes[i];
                let blocker = graph.upstream[i]
                    .iter()
                    .find(|&&dependency| !matches!(steps[dependency], Some(Step::Done)));
                if let Some(&blocker) = blocker {
                    self.reporter.event(Event::Skipped {
                        fqn: &node.fqn,
                        resource_type: node.resource_type,
                        because: &nodes[blocker].fqn,
                    });
                    steps[i] = Some(Step::Skipped);
                    for &dependent in &graph.downstream[i] {
                        waiting[dependent] -= 1;
                        if waiting[dependent] == 0 {
                            ready.push(dependent);
                        }
                    }
                    continue;
                }
                let prior = rows.remove(&node.fqn);
                let inputs = match resolve(node, &known, prior.as_ref()) {
                    Ok((Some(inputs), _)) => Ok(inputs),
                    Ok((None, _)) => Err(Error::msg(format!(
                        "the inputs of {} depend on a value that is still unknown after everything it depends on was deployed",
                        node.fqn
                    ))),
                    Err(error) => Err(error),
                };
                running.push(Box::pin(async move {
                    let outcome = match inputs {
                        Ok(inputs) => self.reconcile(node, prior, inputs).await,
                        Err(error) => Err(error),
                    };
                    (i, outcome)
                }));
            }
            let Some((i, outcome)) = running.next().await else {
                break;
            };
            let node = &nodes[i];
            match outcome {
                Ok(outcome) => {
                    known.insert(node.fqn.clone(), outcome.attrs.clone());
                    changes.push((node.fqn.clone(), outcome.action));
                    steps[i] = Some(Step::Done);
                }
                Err(error) => {
                    let message = error.to_string();
                    self.reporter.event(Event::Failed {
                        fqn: &node.fqn,
                        resource_type: node.resource_type,
                        error: &message,
                    });
                    failures.push(format!("{}: {message}", node.fqn));
                    steps[i] = Some(Step::Failed);
                }
            }
            for &dependent in &graph.downstream[i] {
                waiting[dependent] -= 1;
                if waiting[dependent] == 0 {
                    ready.push(dependent);
                }
            }
        }
        drop(running);

        let declared: BTreeSet<&str> = nodes.iter().map(|node| node.fqn.as_str()).collect();
        if failures.is_empty() {
            let fresh = self.rows().await?;
            let mut doomed = Vec::new();
            for (fqn, row) in fresh {
                let orphan = !declared.contains(fqn.as_str());
                if !orphan && row.old.is_empty() {
                    continue;
                }
                let mut upstream: BTreeSet<String> = row
                    .old
                    .iter()
                    .flat_map(|old| old.upstream.iter().cloned())
                    .collect();
                if orphan {
                    upstream.extend(row.upstream.iter().cloned());
                }
                upstream.remove(&fqn);
                doomed.push(Doomed {
                    row,
                    orphan,
                    upstream,
                });
            }
            self.delete_all(doomed, &mut changes, &mut failures).await;
        } else {
            let pending = rows
                .keys()
                .filter(|fqn| !declared.contains(fqn.as_str()))
                .count();
            if pending > 0 {
                failures.push(format!(
                    "{pending} resource(s) that are no longer declared were left in place because the deploy did not finish"
                ));
            }
        }

        if !failures.is_empty() {
            return Err(Error::msg(failures.join("\n")));
        }

        let lookup = |fqn: &str| known.get(fqn).cloned();
        let outputs = match &desired.outputs {
            None => Value::Null,
            Some(template) => match template
                .resolve(&lookup)
                .context("resolving the stack outputs")?
            {
                Resolved::Complete(outputs) => outputs,
                Resolved::Partial(_) => {
                    return Err(Error::msg(
                        "the stack outputs use a resource that is not declared in this stack",
                    ));
                }
            },
        };
        // An output may be a secret. The record of it is sealed like
        // everything else in state; the caller still gets the value.
        let recorded = seal(&outputs, None)?;
        self.state
            .put_outputs(
                self.stack,
                self.stage,
                (!nodes.is_empty()).then_some(&recorded),
            )
            .await
            .context("saving the stack outputs")?;

        Ok(Applied {
            changes,
            attrs: known.into_iter().collect(),
            outputs,
        })
    }

    fn started(&self, node: &Declared, action: Action) -> Instant {
        self.reporter.event(Event::Started {
            fqn: &node.fqn,
            resource_type: node.resource_type,
            action,
        });
        Instant::now()
    }

    fn finished(&self, node: &Declared, action: Action, since: Instant) {
        self.reporter.event(Event::Finished {
            fqn: &node.fqn,
            resource_type: node.resource_type,
            action,
            elapsed: since.elapsed(),
        });
    }

    /// Bring one declared resource to its desired state and record it.
    async fn reconcile(
        &self,
        node: &Declared,
        prior: Option<ResourceState>,
        inputs: Inputs,
    ) -> Result<Outcome> {
        let provider = self.providers.get(node.resource_type)?;
        let upstream: Vec<String> = node.upstream().into_iter().collect();
        let row =
            |instance_id: String, status: Status, attrs: Option<Value>, old: Vec<Generation>| {
                ResourceState {
                    fqn: node.fqn.clone(),
                    id: node.id.clone(),
                    resource_type: node.resource_type.to_string(),
                    instance_id,
                    status,
                    props: inputs.sealed_props.clone(),
                    bindings: inputs.sealed_bindings.clone(),
                    attrs,
                    upstream: upstream.clone(),
                    retain: node.retain,
                    old,
                }
            };

        let Some(prior) = prior else {
            // No record of this resource. It may still exist: a previous
            // deploy can have created it and failed to save, or it predates
            // this stack. Ask the provider before creating a duplicate.
            let instance_id = new_instance_id()?;
            let cx = self.context(&node.fqn, &node.id, &instance_id);
            let existing = match provider.read(cx, &inputs.props, None).await? {
                None => None,
                Some(Found::Owned(attrs)) => Some(attrs),
                Some(Found::Unowned(attrs)) if self.adopt => Some(attrs),
                Some(Found::Unowned(_)) => {
                    return Err(Error::msg(
                        "it already exists and was not created by this stack; deploy with --adopt to take it over",
                    ));
                }
            };
            let since = self.started(node, Action::Create);
            let mut state = row(instance_id, Status::Creating, existing.clone(), Vec::new());
            self.save(&state).await?;
            let cx = self.context(&node.fqn, &node.id, &state.instance_id);
            let attrs = provider
                .reconcile(cx, &inputs.props, None, existing.as_ref(), &inputs.bindings)
                .await?;
            refuse_secret_attrs(node, &attrs)?;
            state.status = Status::Created;
            state.attrs = Some(attrs.clone());
            self.save(&state).await?;
            self.finished(node, Action::Create, since);
            return Ok(Outcome {
                action: Action::Create,
                attrs,
            });
        };

        if prior.resource_type != node.resource_type {
            return Err(Error::msg(format!(
                "it was deployed as {} and is now declared as {}; give the new resource a different ID",
                prior.resource_type, node.resource_type
            )));
        }

        match prior.status {
            // An earlier deploy was interrupted. Its instance ID gives the
            // same physical name, so reconcile finds whatever it made.
            Status::Creating | Status::Deleting | Status::Replacing => {
                let action = if prior.status == Status::Replacing {
                    Action::Replace
                } else {
                    Action::Create
                };
                let since = self.started(node, action);
                let status = if prior.status == Status::Replacing {
                    Status::Replacing
                } else {
                    Status::Creating
                };
                let mut state = row(
                    prior.instance_id.clone(),
                    status,
                    prior.attrs.clone(),
                    prior.old.clone(),
                );
                self.save(&state).await?;
                self.delete_first(provider, &mut state).await?;
                let cx = self.context(&node.fqn, &node.id, &state.instance_id);
                let attrs = provider
                    .reconcile(
                        cx,
                        &inputs.props,
                        None,
                        prior.attrs.as_ref(),
                        &inputs.bindings,
                    )
                    .await?;
                refuse_secret_attrs(node, &attrs)?;
                state.status = Status::Created;
                state.attrs = Some(attrs.clone());
                self.save(&state).await?;
                self.finished(node, action, since);
                Ok(Outcome { action, attrs })
            }
            Status::Created | Status::Updating => match self.decide(node, &prior, &inputs).await? {
                Diff::Noop => {
                    let attrs = prior.attrs.clone().unwrap_or(Value::Null);
                    let state = row(
                        prior.instance_id.clone(),
                        Status::Created,
                        prior.attrs.clone(),
                        prior.old.clone(),
                    );
                    let recorded = prior.props == state.props
                        && prior.bindings == state.bindings
                        && prior.upstream == state.upstream
                        && prior.retain == state.retain;
                    if !recorded {
                        self.save(&state).await?;
                    }
                    Ok(Outcome {
                        action: Action::Noop,
                        attrs,
                    })
                }
                Diff::Update => {
                    let since = self.started(node, Action::Update);
                    // Keep the last good props and attributes until the
                    // update is confirmed, so a failure is diffed against
                    // them next time.
                    let mut state = prior.clone();
                    state.status = Status::Updating;
                    self.save(&state).await?;
                    let cx = self.context(&node.fqn, &node.id, &prior.instance_id);
                    let attrs = provider
                        .reconcile(
                            cx,
                            &inputs.props,
                            Some(&prior.props),
                            prior.attrs.as_ref(),
                            &inputs.bindings,
                        )
                        .await?;
                    refuse_secret_attrs(node, &attrs)?;
                    let state = row(
                        prior.instance_id.clone(),
                        Status::Created,
                        Some(attrs.clone()),
                        prior.old.clone(),
                    );
                    self.save(&state).await?;
                    self.finished(node, Action::Update, since);
                    Ok(Outcome {
                        action: Action::Update,
                        attrs,
                    })
                }
                Diff::Replace { delete_first } => {
                    let since = self.started(node, Action::Replace);
                    let mut old = prior.old.clone();
                    old.push(Generation {
                        instance_id: prior.instance_id.clone(),
                        props: prior.props.clone(),
                        attrs: prior.attrs.clone(),
                        upstream: prior.upstream.clone(),
                        delete_first,
                    });
                    let mut state = row(new_instance_id()?, Status::Replacing, None, old);
                    self.save(&state).await?;
                    self.delete_first(provider, &mut state).await?;
                    let cx = self.context(&node.fqn, &node.id, &state.instance_id);
                    let attrs = provider
                        .reconcile(cx, &inputs.props, None, None, &inputs.bindings)
                        .await?;
                    refuse_secret_attrs(node, &attrs)?;
                    state.status = Status::Created;
                    state.attrs = Some(attrs.clone());
                    self.save(&state).await?;
                    self.finished(node, Action::Replace, since);
                    Ok(Outcome {
                        action: Action::Replace,
                        attrs,
                    })
                }
            },
        }
    }

    /// Delete the replaced generations that cannot exist beside their
    /// replacement, before the replacement is created.
    async fn delete_first(
        &self,
        provider: &dyn ErasedProvider,
        state: &mut ResourceState,
    ) -> Result<()> {
        while let Some(position) = state.old.iter().position(|old| old.delete_first) {
            let generation = state.old[position].clone();
            if !state.retain {
                self.delete_generation(provider, state, &generation).await?;
            }
            state.old.remove(position);
            self.save(state).await?;
        }
        Ok(())
    }

    /// Delete one generation of a resource from the cloud.
    async fn delete_generation(
        &self,
        provider: &dyn ErasedProvider,
        row: &ResourceState,
        generation: &Generation,
    ) -> Result<()> {
        let cx = self.context(&row.fqn, &row.id, &generation.instance_id);
        let attrs = match &generation.attrs {
            Some(attrs) => Some(attrs.clone()),
            // The create was never confirmed. It may have happened anyway.
            None => match provider.read(cx, &generation.props, None).await {
                Ok(Some(Found::Owned(attrs))) => Some(attrs),
                Ok(Some(Found::Unowned(_))) | Ok(None) => None,
                // Props written by an older provider version may not parse.
                Err(_) => None,
            },
        };
        match attrs {
            Some(attrs) => provider.delete(cx, Some(&generation.props), &attrs).await,
            None => Ok(()),
        }
    }

    /// Delete everything in `doomed`, dependents before what they depend
    /// on, independent ones at the same time.
    async fn delete_all(
        &self,
        mut doomed: Vec<Doomed>,
        changes: &mut Vec<(String, Action)>,
        failures: &mut Vec<String>,
    ) {
        while !doomed.is_empty() {
            let names: BTreeSet<String> = doomed.iter().map(|item| item.row.fqn.clone()).collect();
            let needed: BTreeSet<String> = doomed
                .iter()
                .flat_map(|item| item.upstream.iter())
                .filter(|name| names.contains(*name))
                .cloned()
                .collect();
            let (mut wave, rest): (Vec<Doomed>, Vec<Doomed>) = doomed
                .into_iter()
                .partition(|item| !needed.contains(&item.row.fqn));
            doomed = rest;
            if wave.is_empty() {
                // State records a dependency cycle. Order no longer helps.
                wave = std::mem::take(&mut doomed);
            }
            let results = join_all(wave.iter().map(|item| self.delete_one(item))).await;
            let mut failed = false;
            for (item, result) in wave.iter().zip(results) {
                match result {
                    Ok(Some(action)) => changes.push((item.row.fqn.clone(), action)),
                    Ok(None) => {}
                    Err(error) => {
                        let message = error.to_string();
                        self.reporter.event(Event::Failed {
                            fqn: &item.row.fqn,
                            resource_type: &item.row.resource_type,
                            error: &message,
                        });
                        failures.push(format!("{}: {message}", item.row.fqn));
                        failed = true;
                    }
                }
            }
            if failed {
                if !doomed.is_empty() {
                    failures.push(format!(
                        "{} more resource(s) were not deleted because a delete failed",
                        doomed.len()
                    ));
                }
                return;
            }
        }
    }

    /// Delete one doomed resource, or the replaced generations of a live
    /// one. Returns the action to report, if any.
    async fn delete_one(&self, item: &Doomed) -> Result<Option<Action>> {
        let mut row = item.row.clone();
        if row.retain {
            // Retained objects stay in the cloud; only the record goes.
            if item.orphan {
                self.state.remove(self.stack, self.stage, &row.fqn).await?;
                self.reporter.event(Event::Finished {
                    fqn: &row.fqn,
                    resource_type: &row.resource_type,
                    action: Action::Forget,
                    elapsed: Duration::ZERO,
                });
                return Ok(Some(Action::Forget));
            }
            row.old.clear();
            self.save(&row).await?;
            return Ok(None);
        }

        let provider = self.providers.get(&row.resource_type)?;
        let since = Instant::now();
        if item.orphan {
            self.reporter.event(Event::Started {
                fqn: &row.fqn,
                resource_type: &row.resource_type,
                action: Action::Delete,
            });
            row.status = Status::Deleting;
            self.save(&row).await?;
        }
        while let Some(generation) = row.old.first().cloned() {
            self.delete_generation(provider, &row, &generation).await?;
            row.old.remove(0);
            self.save(&row).await?;
        }
        if !item.orphan {
            return Ok(None);
        }
        let current = Generation {
            instance_id: row.instance_id.clone(),
            props: row.props.clone(),
            attrs: row.attrs.clone(),
            upstream: Vec::new(),
            delete_first: false,
        };
        self.delete_generation(provider, &row, &current).await?;
        self.state.remove(self.stack, self.stage, &row.fqn).await?;
        self.reporter.event(Event::Finished {
            fqn: &row.fqn,
            resource_type: &row.resource_type,
            action: Action::Delete,
            elapsed: since.elapsed(),
        });
        Ok(Some(Action::Delete))
    }
}
