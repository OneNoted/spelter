//! The engine: compare what a document declares with what state records,
//! say what will change, then make the cloud match.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures::future::{BoxFuture, LocalBoxFuture, join_all};
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use spelter_core::{
    Apply, Data, Delete, Document, Effect, Error, ErrorKind, Generation, Identity, Inputs, Observe,
    Observed, Opaque, Partial, PlanRequest, Prior, Program, Provider, Resource, Result, ResultExt,
    Retired, Row, Sealed, StateStore, Status, Step, Transition, Tree, step,
};

use crate::graph::{Graph, Reservation, Reservations};
use crate::plan::{Action, Change, Decided, Diff, Plan, Work, diff};
use crate::provider::Providers;
use crate::resolve::{Attrs, Resolver, agree, complete_inputs, secret_key, secrets_of};
use crate::runtime::Runtime;
use crate::seal::{Veil, known, seal, seal_inputs, settled, settled_inputs};

/// Something that happened to one resource during a deploy.
#[derive(Clone, Debug)]
pub enum Event<'a> {
    /// A provider call is about to start.
    Started {
        /// The resource's ID.
        id: &'a str,
        /// Its type.
        kind: &'a str,
        /// What is being done.
        action: Action,
    },
    /// The resource reached its desired state.
    Finished {
        /// The resource's ID.
        id: &'a str,
        /// Its type.
        kind: &'a str,
        /// What was done.
        action: Action,
        /// How long it took.
        elapsed: Duration,
    },
    /// The provider is not ready yet. The engine waits and tries again.
    Waiting {
        /// The resource's ID.
        id: &'a str,
        /// What the provider said.
        reason: &'a str,
    },
    /// The provider failed. State keeps what was in progress, so the next
    /// deploy picks it up.
    Failed {
        /// The resource's ID.
        id: &'a str,
        /// Its type.
        kind: &'a str,
        /// Why it failed.
        error: &'a str,
    },
    /// Nothing was attempted, because something this depends on failed.
    Skipped {
        /// The resource's ID.
        id: &'a str,
        /// Its type.
        kind: &'a str,
        /// The resource whose failure caused the skip.
        because: &'a str,
    },
}

/// Receives progress while a deploy runs.
pub trait Reporter: Send + Sync {
    /// Called once per event, in the order they happen.
    fn event(&self, event: Event<'_>);
}

/// A reporter that ignores everything.
pub struct Silent;

impl Reporter for Silent {
    fn event(&self, _: Event<'_>) {}
}

/// A resource that turned out to need more than the plan showed.
#[derive(Clone, Copy, Debug)]
pub struct Amendment<'a> {
    /// What the plan showed.
    pub planned: &'a Change,
    /// What it needs now that every value is known.
    pub now: &'a Change,
}

/// Decides whether a deploy may go ahead.
pub trait Approver: Send + Sync {
    /// Approve the plan before anything is changed.
    fn plan<'a>(&'a self, plan: &'a Plan) -> BoxFuture<'a, bool>;

    /// Approve a resource that needs more than the plan showed. The deploy
    /// has stopped before that resource.
    fn amendment<'a>(&'a self, amendment: Amendment<'a>) -> BoxFuture<'a, bool>;
}

/// Approves everything without asking.
pub struct ApproveAll;

impl Approver for ApproveAll {
    fn plan<'a>(&'a self, _: &'a Plan) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }

    fn amendment<'a>(&'a self, _: Amendment<'a>) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }
}

/// Approves the plan as shown and nothing beyond it.
pub struct ApprovePlanned;

impl Approver for ApprovePlanned {
    fn plan<'a>(&'a self, _: &'a Plan) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }

    fn amendment<'a>(&'a self, _: Amendment<'a>) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

/// How a deploy behaves.
#[derive(Clone, Debug)]
pub struct Options {
    /// Reject remote declarations and remote generations in saved state.
    pub local_only: bool,
    /// Take over resources that exist but were not created by this stack.
    pub adopt: bool,
    /// Run even actions with unchanged input.
    pub force: bool,
    /// How many provider calls may run at the same time.
    pub concurrency: usize,
    /// How long to keep retrying a provider that says it is not ready.
    pub patience: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            local_only: false,
            adopt: false,
            force: false,
            concurrency: 16,
            patience: Duration::from_secs(180),
        }
    }
}

/// What a deploy did.
#[derive(Clone, Debug)]
pub struct Deployment {
    /// The stage that was deployed.
    pub stage: String,
    /// The outputs the document names, resolved.
    pub outputs: Data,
    /// The resource types in the same deployment, by ID.
    pub resource_types: BTreeMap<String, String>,
    /// The attributes of every declared resource, by ID.
    pub resources: BTreeMap<String, Value>,
    /// What was done to each resource, in the order it finished.
    pub changes: Vec<(String, Action)>,
}

impl Deployment {
    /// What was done to one resource. `None` if it was not touched.
    pub fn action(&self, id: &str) -> Option<Action> {
        self.changes
            .iter()
            .find(|(name, _)| name == id)
            .map(|(_, action)| *action)
    }
}

/// Plans and applies stack documents.
pub struct Engine<'a> {
    /// The providers, by resource type.
    pub providers: &'a Providers,
    /// Where state is kept.
    pub state: &'a dyn StateStore,
    /// Answers for the document's functions and secrets.
    pub program: &'a dyn Program,
    /// Receives progress.
    pub reporter: &'a dyn Reporter,
    /// Time and randomness.
    pub runtime: &'a Runtime,
    /// How to behave.
    pub options: Options,
}

fn known_inputs(resource: &Resource, attrs: &Attrs, reserved: &Reservations) -> Attrs {
    resource
        .upstream()
        .into_iter()
        .filter_map(|id| {
            if let Some(reservation) = reserved.get(&resource.id)
                && reservation.peers.contains(&id)
            {
                let stable = plain(&reserved[&id].attrs);
                return Some((id, Rc::new(stable)));
            }
            attrs.get(&id).map(|value| (id, value.clone()))
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Visit {
    Done,
    Failed,
    Skipped,
}

/// Visit every node once everything it depends on is done, at most `limit`
/// at a time. A node whose visit fails is not followed: what depends on it
/// is skipped, and `skipped` is told which node was in the way.
async fn walk<'a>(
    graph: &Graph,
    limit: usize,
    mut visit: impl FnMut(usize) -> LocalBoxFuture<'a, bool>,
    mut skipped: impl FnMut(usize, usize),
) -> Vec<Visit> {
    let count = graph.upstream.len();
    let mut visits: Vec<Option<Visit>> = vec![None; count];
    let mut waiting: Vec<usize> = graph.upstream.iter().map(Vec::len).collect();
    let mut ready: VecDeque<usize> = (0..count).filter(|&i| waiting[i] == 0).collect();
    let mut running: FuturesUnordered<LocalBoxFuture<'a, (usize, bool)>> = FuturesUnordered::new();
    let limit = limit.max(1);
    loop {
        while running.len() < limit {
            let Some(i) = ready.pop_front() else {
                break;
            };
            let blocker = graph.upstream[i]
                .iter()
                .copied()
                .find(|&dependency| visits[dependency] != Some(Visit::Done));
            if let Some(blocker) = blocker {
                skipped(i, blocker);
                visits[i] = Some(Visit::Skipped);
                for &dependent in &graph.downstream[i] {
                    waiting[dependent] -= 1;
                    if waiting[dependent] == 0 {
                        ready.push_back(dependent);
                    }
                }
                continue;
            }
            // A checkpoint atomically replaces the whole stage. Drain in-flight
            // writes first, then hold new ones until the checkpoint finishes.
            let exclusive = graph.checkpoint(i).is_some();
            if exclusive && !running.is_empty() {
                ready.push_front(i);
                break;
            }
            let future = visit(i);
            running.push(Box::pin(async move { (i, future.await) }));
            if exclusive {
                break;
            }
        }
        let Some((i, succeeded)) = running.next().await else {
            break;
        };
        visits[i] = Some(if succeeded {
            Visit::Done
        } else {
            Visit::Failed
        });
        for &dependent in &graph.downstream[i] {
            waiting[dependent] -= 1;
            if waiting[dependent] == 0 {
                ready.push_back(dependent);
            }
        }
    }
    visits
        .into_iter()
        .map(|visit| visit.unwrap_or(Visit::Skipped))
        .collect()
}

/// What new inputs do to a resource that is deployed.
struct Settled {
    action: Action,
    conditional: bool,
    delete_first: bool,
    /// What its attributes will be, as far as that is certain.
    attrs: Partial,
    diff: Diff,
}

/// What planning one declared resource produced.
struct Planned {
    change: Change,
    decided: Decided,
    attrs: Partial,
}

/// The approved decisions that constrain a cycle when its external inputs arrive.
struct CyclePlan<'a> {
    document: &'a Document,
    changes: &'a [Change],
    decisions: &'a [Decided],
    reserved: &'a Reservations,
}

/// A physical object admitted for creation, recovery or replacement.
struct Target {
    instance: String,
    observed: Option<Observed>,
}

fn naming_id<'a>(row: Option<&'a Row>, instance: &str) -> Option<&'a str> {
    let row = row?;
    if row.current.instance == instance {
        return row.current.naming_id.as_deref();
    }
    row.retired
        .iter()
        .find(|g| g.instance == instance)?
        .naming_id
        .as_deref()
}

fn interrupted(row: &Row) -> bool {
    matches!(
        row.status,
        Status::Pending(Step::Create | Step::Replace | Step::Delete)
    )
}

fn protected(action: &str) -> Error {
    Error::conflict(format!(
        "cannot {action} a protected resource. Deploy it without .protect() first"
    ))
}

fn already_exists() -> Error {
    Error::conflict(
        "it already exists and was not created by this stack; deploy with --adopt to take it over",
    )
}

// A unit action returns JSON null. Wrap results so the serialized row
// distinguishes success with no value from an unconfirmed attempt.
fn action_result(row: &Row) -> Result<&Value> {
    row.current
        .attrs
        .as_ref()
        .and_then(|v| v.get("result"))
        .ok_or_else(|| Error::invalid("missing action result"))
}

fn plain(attrs: &Value) -> Partial {
    Tree::from(attrs.clone())
}

/// Observations, lookups and action results must be safe to persist in public.
pub(crate) fn plain_attrs(kind: &str, attrs: Data) -> Result<Value> {
    attrs.as_plain().ok_or_else(|| {
        Error::invalid(format!(
            "{kind} returned a secret among its attributes. this operation only supports public results"
        ))
    })
}

/// An action as a noun phrase: `an update`, `a replacement`.
pub fn wording(action: Action) -> &'static str {
    match action {
        Action::Run => "an action",
        Action::Read => "a lookup",
        Action::Noop => "no change",
        Action::Update => "an update",
        Action::Replace => "a replacement",
        Action::Create => "a create",
        Action::Adopt => "an adoption",
        Action::Delete => "a delete",
        Action::Forget => "nothing but forgetting it",
    }
}

/// A rename can free a logical ID while its physical object still belongs
/// to the moved generation. Ownership tags alone cannot distinguish this
/// case. Keep claims for retired objects until cleanup has finished too.
#[derive(Default, PartialEq, Eq)]
pub(crate) struct Claims {
    owners: BTreeMap<(String, bool, String), String>,
    current: BTreeMap<String, String>,
    planned: BTreeMap<String, String>,
}

impl Claims {
    fn claim(&mut self, kind: &str, local: bool, key: String, id: &str) -> Result<()> {
        let owner = self
            .owners
            .entry((kind.to_owned(), local, key))
            .or_insert_with(|| id.to_owned());
        if owner != id {
            return Err(Error::conflict(format!(
                "{owner} and {id} claim the same physical object of type {kind}"
            )));
        }
        Ok(())
    }

    fn collect(
        engine: &Engine<'_>,
        doc: &Document,
        rows: &BTreeMap<String, Row>,
        decisions: &[Decided],
    ) -> Result<Self> {
        let mut claims = Self::default();
        for row in rows.values() {
            let cur = &row.current;
            let generations =
                std::iter::once((cur.local, &cur.instance, &cur.naming_id, &cur.inputs.props))
                    .chain(
                        row.retired
                            .iter()
                            .map(|old| (old.local, &old.instance, &old.naming_id, &old.props)),
                    );
            for (local, instance, original, props) in generations {
                let Some(provider) = engine.providers.select(&row.kind, local) else {
                    continue;
                };
                let identity = Identity {
                    stack: &doc.stack,
                    stage: &doc.stage,
                    id: &row.id,
                    instance,
                    naming_id: original.as_deref(),
                };
                let key = provider.physical_key(identity, props)?;
                if instance == &cur.instance && &key != instance {
                    claims.current.insert(row.id.clone(), key.clone());
                }
                claims.claim(&row.kind, local, key, &row.id)?;
            }
        }
        for (resource, decision) in doc.resources.iter().zip(decisions) {
            if resource.lookup || resource.kind == spelter_core::ACTION {
                continue;
            }
            let Some(inputs) = &decision.expect else {
                continue;
            };
            let identity = Identity {
                stack: &doc.stack,
                stage: &doc.stage,
                id: &resource.id,
                instance: &decision.instance,
                naming_id: naming_id(rows.get(&resource.id), &decision.instance),
            };
            let provider = engine.provider(&resource.kind, resource.local)?;
            let key = provider.physical_key(identity, &inputs.props)?;
            if key != identity.instance {
                claims.planned.insert(resource.id.clone(), key.clone());
            }
            claims.claim(&resource.kind, resource.local, key, &resource.id)?;
        }
        Ok(claims)
    }
}

/// The rows of a stage while a deploy works on them.
struct Rows<'a> {
    engine: &'a Engine<'a>,
    stack: &'a str,
    stage: &'a str,
    rows: RefCell<BTreeMap<String, Row>>,
    claims: RefCell<Claims>,
    links: BTreeMap<String, Vec<spelter_core::InputLink>>,
}

impl Rows<'_> {
    fn get(&self, id: &str) -> Option<Row> {
        self.rows.borrow().get(id).cloned()
    }

    /// Take one step in a resource's lifecycle and save the result. The
    /// caller does what the step stands for only after this returns.
    async fn record(&self, id: &str, transition: Transition) -> Result<Option<Row>> {
        let confirmed = matches!(
            transition,
            Transition::Record { .. } | Transition::Confirm { .. }
        );
        let mut next = step(self.rows.borrow().get(id), transition)?;
        if confirmed && let Some(row) = &mut next {
            row.links = self.links[id].clone();
        }
        if let Some(row) = &mut next
            && !row.current.local
            && self.engine.providers.contains(&row.kind)
        {
            row.default_provider = self.engine.providers.is_default(&row.kind);
        }
        match &next {
            Some(row) => self
                .engine
                .state
                .put(self.stack, self.stage, row)
                .await
                .with_context(|| format!("saving the state of {id}"))?,
            None => self
                .engine
                .state
                .remove(self.stack, self.stage, id)
                .await
                .with_context(|| format!("removing {id} from state"))?,
        }
        let mut rows = self.rows.borrow_mut();
        match &next {
            Some(row) => {
                rows.insert(id.to_string(), row.clone());
            }
            None => {
                rows.remove(id);
            }
        }
        Ok(next)
    }
}

/// A resource that must leave the cloud: one that is no longer declared,
/// or the replaced generations of one that is.
struct Doomed {
    row: Row,
    /// True for a resource that is no longer declared.
    orphan: bool,
    upstream: BTreeSet<String>,
}

impl<'e> Engine<'e> {
    fn provider(&self, kind: &str, local: bool) -> Result<&'e dyn Provider> {
        self.providers.select(kind, local).ok_or_else(|| {
            if local {
                Error::invalid(format!(
                    "no local provider for {kind}. Register it with Stack::provide_local"
                ))
            } else {
                Error::invalid(format!("this program has no provider for {kind}"))
            }
        })
    }

    /// The provider of a resource that is only in state.
    pub(crate) fn provider_of(&self, row: &Row, local: bool) -> Result<&'e dyn Provider> {
        self.providers.select(&row.kind, local).ok_or_else(|| {
            if local {
                return Error::invalid(format!(
                    "{} requires the local provider for {}", row.id, row.kind
                ));
            }
            let add = match &row.origin {
                Some(origin) => format!("depend on `{origin}` again"),
                None => "add its provider back".to_string(),
            };
            Error::invalid(format!(
                "state holds {}, a {}, and this program no longer has a provider for that type; {add} to change or delete it",
                row.id, row.kind
            ))
        })
    }

    fn check_targets(&self, document: &Document) -> Result<()> {
        if self.options.local_only
            && let Some(r) = document
                .resources
                .iter()
                .find(|r| !r.local && r.kind != spelter_core::ACTION)
        {
            return Err(Error::invalid(format!(
                "{} explicitly targets a remote provider in a dev session",
                r.id
            )));
        }
        Ok(())
    }

    pub(crate) async fn rows(&self, stack: &str, stage: &str) -> Result<BTreeMap<String, Row>> {
        let rows = self
            .state
            .list(stack, stage)
            .await
            .context("reading state")?;
        if self.options.local_only
            && rows.iter().any(|r| {
                r.kind != spelter_core::ACTION
                    && (!r.current.local || r.retired.iter().any(|g| !g.local))
            })
        {
            return Err(Error::invalid(
                "dev requires a separate stage without remote resources",
            ));
        }
        Row::index(rows)
    }

    /// Call a provider, trying again for as long as it says it is not
    /// ready and patience lasts.
    pub(crate) async fn patiently<T, Fut>(
        &self,
        id: &str,
        mut call: impl FnMut() -> Fut,
    ) -> Result<T>
    where
        Fut: Future<Output = Result<T>>,
    {
        let mut delay = Duration::from_millis(250);
        let mut waited = Duration::ZERO;
        loop {
            match call().await {
                Err(error)
                    if error.kind() == ErrorKind::NotReady && waited < self.options.patience =>
                {
                    self.reporter.event(Event::Waiting {
                        id,
                        reason: &error.to_string(),
                    });
                    self.runtime.sleep(delay).await;
                    waited += delay;
                    delay = (delay * 2).min(Duration::from_secs(8));
                }
                other => return other,
            }
        }
    }

    /// Read every secret the document names. All that are missing are
    /// reported together, before anything else happens.
    async fn secrets(&self, document: &Document) -> Result<BTreeMap<String, Value>> {
        let mut values = BTreeMap::new();
        let mut missing = Vec::new();
        for secret in secrets_of(document) {
            match self.program.secret(&secret).await {
                Ok(value) => {
                    values.insert(secret_key(&secret), value);
                }
                Err(error) => missing.push(error.to_string()),
            }
        }
        if missing.is_empty() {
            Ok(values)
        } else {
            Err(Error::invalid(missing.join("\n")))
        }
    }

    /// What new inputs do to a resource that is live or half updated.
    async fn settle(
        &self,
        identity: Identity<'_>,
        provider: &dyn Provider,
        row: &Row,
        inputs: &Inputs<Opaque>,
        veiled: &Inputs<Veil>,
        protected: bool,
    ) -> Result<Settled> {
        let diff = diff(&row.current.inputs, veiled);
        let interrupted = row.status == Status::Pending(Step::Update);
        let Some(attrs) = &row.current.attrs else {
            // Never confirmed, so there is nothing to compare with.
            return Ok(Settled {
                action: Action::Update,
                conditional: false,
                delete_first: false,
                attrs: Tree::Leaf(Opaque::Unknown),
                diff,
            });
        };
        if provider.generates_secrets() && row.current.encrypted_attrs.is_none() {
            return Err(Error::invalid(format!(
                "{} is missing its encrypted attributes",
                row.id
            )));
        }
        let before = known(&self.runtime.restore(identity, &row.current)?);
        if diff.is_empty() && !interrupted {
            return Ok(Settled {
                action: Action::Noop,
                conditional: false,
                delete_first: false,
                attrs: before,
                diff,
            });
        }
        let planned = self
            .patiently(identity.id, || {
                provider.plan(PlanRequest {
                    identity,
                    protected: protected || row.protect,
                    prior: Some(Prior {
                        inputs: &row.current.inputs,
                        attrs,
                    }),
                    inputs,
                    differences: &diff.differences,
                })
            })
            .await?;
        Ok(if !diff.certain() && !interrupted {
            // Nothing is known to differ. Whether anything does depends on
            // values that exist only after other resources are deployed.
            match planned.effect {
                Effect::None => Settled {
                    action: Action::Noop,
                    conditional: false,
                    delete_first: false,
                    attrs: before,
                    diff,
                },
                _ => Settled {
                    action: Action::Update,
                    conditional: true,
                    delete_first: false,
                    attrs: agree(&before, &planned.attrs),
                    diff,
                },
            }
        } else {
            match planned.effect {
                // An update that was interrupted left the cloud in an
                // unknown state, so it has to run again even if the
                // inputs now match.
                Effect::None if interrupted => Settled {
                    action: Action::Update,
                    conditional: false,
                    delete_first: false,
                    attrs: planned.attrs,
                    diff,
                },
                Effect::None => Settled {
                    action: Action::Noop,
                    conditional: false,
                    delete_first: false,
                    attrs: before,
                    diff,
                },
                Effect::Update => Settled {
                    action: Action::Update,
                    conditional: false,
                    delete_first: false,
                    attrs: planned.attrs,
                    diff,
                },
                Effect::Replace { delete_first } => Settled {
                    action: Action::Replace,
                    conditional: false,
                    delete_first,
                    attrs: Tree::Leaf(Opaque::Unknown),
                    diff,
                },
            }
        })
    }

    /// What a provider foresees for an instance that does not exist yet.
    async fn foresee(
        &self,
        identity: Identity<'_>,
        provider: &dyn Provider,
        inputs: &Inputs<Opaque>,
    ) -> Result<Partial> {
        let planned = self
            .patiently(identity.id, || {
                provider.plan(PlanRequest {
                    identity,
                    protected: false,
                    prior: None,
                    inputs,
                    differences: &[],
                })
            })
            .await?;
        Ok(planned.attrs)
    }

    /// Select the physical generation *before* recording intent or deleting
    /// anything. The requested address can belong to a retired generation
    /// when a previous replacement failed, even after its create succeeded.
    async fn target(
        &self,
        provider: &dyn Provider,
        candidate: Identity<'_>,
        resource: &Resource,
        props: &Sealed,
        row: Option<&Row>,
        delete_first: bool,
    ) -> Result<Target> {
        let mut identity = candidate;
        let mut deleting_first = delete_first;
        let mut attrs = None;
        if let Some(row) = row {
            let current = Identity {
                instance: &row.current.instance,
                naming_id: row.current.naming_id.as_deref(),
                ..candidate
            };
            let same_mode = row.current.local == resource.local;
            let current_key = if same_mode {
                provider.physical_key(current, &row.current.inputs.props)?
            } else {
                String::new()
            };
            if same_mode
                && interrupted(row)
                && provider.physical_key(current, props)? == current_key
            {
                identity = current;
                attrs = row.current.attrs.as_ref();
                for old in row
                    .retired
                    .iter()
                    .filter(|old| old.delete_first && old.local == resource.local)
                {
                    deleting_first = true;
                    let previous = Identity {
                        instance: &old.instance,
                        naming_id: old.naming_id.as_deref(),
                        ..candidate
                    };
                    if provider.physical_key(previous, &old.props)? == current_key {
                        attrs = old.attrs.as_ref();
                    }
                }
            } else {
                if row.protect || resource.protect {
                    return Err(protected("replace"));
                }
                let key = provider.physical_key(candidate, props)?;
                if same_mode && key == current_key {
                    if !delete_first || row.retain || resource.retain {
                        return Err(Error::conflict(
                            "the replacement would overwrite its current physical object; choose a different name",
                        ));
                    }
                    attrs = row.current.attrs.as_ref();
                }
                for old in row.retired.iter().filter(|old| old.local == resource.local) {
                    let previous = Identity {
                        instance: &old.instance,
                        naming_id: old.naming_id.as_deref(),
                        ..candidate
                    };
                    if provider.physical_key(previous, &old.props)? == key {
                        identity = previous;
                        attrs = old.attrs.as_ref();
                        break;
                    }
                }
            }
        }
        let observed = self
            .patiently(identity.id, || {
                provider.observe(Observe {
                    identity,
                    props,
                    attrs,
                })
            })
            .await?;
        if observed.as_ref().is_some_and(|found| !found.owned) {
            match resource.adopt {
                Some(false) => {
                    return Err(Error::conflict(
                        "it already exists and adoption is disabled on this resource",
                    ));
                }
                None if !self.options.adopt => return Err(already_exists()),
                _ => {}
            }
        }
        Ok(Target {
            instance: identity.instance.to_owned(),
            // A delete-first probe establishes ownership only. Its result
            // may already be stale by the time the new object is created.
            observed: observed.filter(|_| !deleting_first),
        })
    }

    async fn lookup(
        &self,
        provider: &dyn Provider,
        identity: Identity<'_>,
        props: &Sealed,
    ) -> Result<Value> {
        let found = self
            .patiently(identity.id, || {
                provider.observe(Observe {
                    identity,
                    props,
                    attrs: None,
                })
            })
            .await?;
        found
            .map(|observed| observed.attrs)
            .ok_or_else(|| Error::not_found("the external object does not exist"))
    }

    async fn plan_resource(
        &self,
        document: &Document,
        resource: &Resource,
        row: Option<&Row>,
        resolver: &Resolver<'_>,
        attrs: &Attrs,
        reservation: Option<&Reservation>,
    ) -> Result<Planned> {
        if let Some(row) = row
            && row.kind != resource.kind
        {
            return Err(Error::invalid(format!(
                "it was deployed as {} and is now declared as {}; give the new resource a different ID",
                row.kind, resource.kind
            )));
        }
        let inputs = resolver.inputs(&resource.inputs, attrs).await?;
        let veiled = seal_inputs(&inputs, row.map(|row| &row.current.inputs), self.runtime)?;
        let expect = settled_inputs(&veiled);
        let identity = |instance| Identity {
            stack: &document.stack,
            stage: &document.stage,
            id: &resource.id,
            instance,
            naming_id: naming_id(row, instance),
        };
        let change = |action, conditional, diff: Diff, leftovers| Change {
            id: resource.id.clone(),
            kind: resource.kind.clone(),
            target: None,
            renamed_from: None,
            action,
            conditional,
            props: diff.props,
            grants: diff.grants,
            leftovers,
        };
        let fresh = |action| {
            let initial = if action == Action::Run {
                Diff::default()
            } else {
                diff(&Inputs::default(), &veiled)
            };
            change(action, false, initial, 0)
        };

        if resource.kind == spelter_core::ACTION {
            let instance = match row {
                Some(row) => row.current.instance.clone(),
                None => self.runtime.random_hex(16)?,
            };
            let mut change = fresh(Action::Run);
            let mut attrs = Tree::Leaf(Opaque::Unknown);
            if let Some(row) = row.filter(|r| r.status == Status::Live) {
                let difference = diff(&row.current.inputs, &veiled);
                if !self.options.force
                    && self
                        .program
                        .action_valid(&resource.id, action_result(row)?)?
                {
                    if difference.is_empty() {
                        change.action = Action::Noop;
                        attrs = plain(action_result(row)?);
                    } else {
                        change.conditional = !difference.certain();
                    }
                }
                change.props = difference.props;
            }
            return Ok(Planned {
                change,
                decided: Decided {
                    instance,
                    delete_first: false,
                    expect,
                },
                attrs,
            });
        }
        let provider = self.provider(&resource.kind, resource.local)?;
        if provider.generates_secrets() {
            if resource.lookup {
                return Err(Error::invalid(
                    "cannot look up generated private attributes",
                ));
            }
            self.runtime.require_key()?;
        }
        if resource.lookup {
            if row.is_some() {
                return Err(Error::invalid(
                    "this ID is still managed by the stack. Retain it and remove the declaration before using a lookup",
                ));
            }
            let attrs = match settled(&veiled.props) {
                Some(props) => plain(&self.lookup(provider, identity("lookup"), &props).await?),
                None => Tree::Leaf(Opaque::Unknown),
            };
            return Ok(Planned {
                change: fresh(Action::Read),
                decided: Decided {
                    instance: "lookup".into(),
                    delete_first: false,
                    expect,
                },
                attrs,
            });
        }
        let mut delete_first = false;
        let mut change = match row {
            None => fresh(Action::Create),
            Some(row) if row.current.local != resource.local => {
                if row.protect || resource.protect {
                    return Err(protected("replace"));
                }
                if !resource.retain {
                    self.provider_of(row, row.current.local)?;
                }
                fresh(Action::Replace)
            }
            Some(row) if interrupted(row) => {
                fresh(if row.status == Status::Pending(Step::Replace) {
                    Action::Replace
                } else {
                    Action::Create
                })
            }
            Some(row) => {
                let current = identity(&row.current.instance);
                let result = self
                    .settle(current, provider, row, &inputs, &veiled, resource.protect)
                    .await?;
                if result.action != Action::Replace {
                    return Ok(Planned {
                        change: change(
                            result.action,
                            result.conditional,
                            result.diff,
                            row.retired.len(),
                        ),
                        decided: Decided {
                            instance: row.current.instance.clone(),
                            delete_first: false,
                            expect,
                        },
                        attrs: result.attrs,
                    });
                }
                if row.protect || resource.protect {
                    return Err(protected("replace"));
                }
                delete_first = result.delete_first;
                change(Action::Replace, result.conditional, result.diff, 0)
            }
        };

        // The first pass of a cycle starts with the live identities. Once
        // a member needs replacement, reuse its new identity on every pass.
        let mut instance = match reservation {
            Some(r)
                if !row.is_some_and(|row| {
                    row.current.instance == r.instance
                        && (!interrupted(row) || row.current.local != resource.local)
                }) =>
            {
                r.instance.clone()
            }
            _ => self.runtime.random_hex(16)?,
        };
        let candidate = identity(&instance);
        let attrs = if let Some(props) = settled(&veiled.props) {
            let target = self
                .target(provider, candidate, resource, &props, row, delete_first)
                .await?;
            if row.is_none() && target.observed.is_some() {
                change.action = Action::Adopt;
            }
            let forecast = self
                .foresee(identity(&target.instance), provider, &inputs)
                .await?;
            if reservation.is_some() {
                instance = target.instance;
            }
            forecast
        } else if row.is_some_and(|row| interrupted(row) || !row.retired.is_empty()) {
            // The address will decide which saved generation to resume.
            Tree::Leaf(Opaque::Unknown)
        } else {
            self.foresee(candidate, provider, &inputs).await?
        };
        Ok(Planned {
            change,
            decided: Decided {
                instance,
                delete_first,
                expect,
            },
            attrs,
        })
    }

    /// Replan a binding component until every peer sees the generation
    /// that will actually be created. A change to a peer's wiring can itself
    /// require replacement. Ordinary resources take just one pass.
    async fn plan_group(
        &self,
        document: &Document,
        group: &[usize],
        rows: &BTreeMap<String, Row>,
        resolver: &Resolver<'_>,
        attrs: &RefCell<Attrs>,
        reserved: &mut Reservations,
    ) -> Result<Vec<Planned>> {
        for _ in 0..=group.len() {
            let mut plans = Vec::with_capacity(group.len());
            let mut changed = false;
            for &i in group {
                let resource = &document.resources[i];
                let row = rows.get(&resource.id);
                let known = known_inputs(resource, &attrs.borrow(), reserved);
                let plan = self
                    .plan_resource(
                        document,
                        resource,
                        row,
                        resolver,
                        &known,
                        reserved.get(&resource.id),
                    )
                    .await
                    .with_context(|| resource.id.clone())?;
                if let Some(slot) = reserved.get_mut(&resource.id) {
                    if resource.lookup {
                        return Err(Error::invalid(format!(
                            "{}: binding cycles require managed resources",
                            resource.id
                        )));
                    }
                    if slot.instance != plan.decided.instance {
                        let identity = Identity {
                            stack: &document.stack,
                            stage: &document.stage,
                            id: &resource.id,
                            instance: &plan.decided.instance,
                            naming_id: naming_id(row, &plan.decided.instance),
                        };
                        slot.attrs = crate::graph::stable(
                            self.providers,
                            &resource.kind,
                            resource.local,
                            identity,
                        )?;
                        slot.instance.clone_from(&plan.decided.instance);
                        changed = true;
                    }
                }
                plans.push(plan);
            }
            if !changed {
                return Ok(plans);
            }
        }
        Err(Error::conflict(
            "the identities required by this binding cycle did not stabilize",
        ))
    }

    /// Work out what a deploy of `document` will do, without doing it.
    pub async fn plan(&self, document: &Document) -> Result<Plan> {
        document.check()?;
        self.check_targets(document)?;
        let graph = Graph::new(document)?;
        let saved = self.rows(&document.stack, &document.stage).await?;
        let migration = crate::rename::resolve(document, &saved, self.providers)?;
        let rows = migration.as_ref().map_or(&saved, |m| &m.rows);
        let secrets = self.secrets(document).await?;
        let imports = crate::imports::read(document, self.state).await?;
        let reserved = RefCell::new(graph.reserve(document, rows, self)?);
        let resolver = Resolver {
            program: self.program,
            imports: &imports,
            secrets: &secrets,
        };

        let count = document.resources.len();
        let attrs: RefCell<Attrs> = RefCell::new(Attrs::new());
        let planned: RefCell<Vec<Option<(Change, Decided)>>> =
            RefCell::new((0..count).map(|_| None).collect());
        let problems: RefCell<Vec<String>> = RefCell::new(Vec::new());

        let visit = |i: usize| -> LocalBoxFuture<'_, bool> {
            // Every downstream node already waits for every member, so
            // only the first member needs to plan the whole component.
            let group = graph.group(i);
            let (resolver, attrs, planned, problems, reserved) =
                (&resolver, &attrs, &planned, &problems, &reserved);
            Box::pin(async move {
                if group[0] != i {
                    return true;
                }
                let mut slots = Reservations::new();
                if group.len() > 1 {
                    for &index in group {
                        let id = &document.resources[index].id;
                        slots.insert(id.clone(), reserved.borrow_mut().remove(id).unwrap());
                    }
                }
                match self
                    .plan_group(document, group, rows, resolver, attrs, &mut slots)
                    .await
                {
                    Ok(results) => {
                        reserved.borrow_mut().extend(slots);
                        for (&index, result) in group.iter().zip(results) {
                            let id = &document.resources[index].id;
                            attrs.borrow_mut().insert(id.clone(), Rc::new(result.attrs));
                            planned.borrow_mut()[index] = Some((result.change, result.decided));
                        }
                        true
                    }
                    Err(error) => {
                        problems.borrow_mut().push(error.to_string());
                        false
                    }
                }
            })
        };
        walk(&graph, self.options.concurrency, visit, |_, _| {}).await;

        let declared: BTreeSet<&str> = document
            .resources
            .iter()
            .map(|resource| resource.id.as_str())
            .collect();
        let mut problems = problems.into_inner();
        let mut changes = Vec::with_capacity(count);
        let mut decided = Vec::with_capacity(count);
        for mut entry in planned.into_inner().into_iter().flatten() {
            entry.0.renamed_from = migration
                .as_ref()
                .and_then(|m| m.sources.get(&entry.0.id).cloned());
            changes.push(entry.0);
            decided.push(entry.1);
        }
        for (id, row) in rows {
            if !row.retain {
                for old in &row.retired {
                    if let Err(error) = self.provider_of(row, old.local) {
                        problems.push(error.to_string());
                    }
                }
            }
            if declared.contains(id.as_str()) {
                continue;
            }
            if row.protect {
                problems.push(format!("{id}: {}", protected("delete")));
                continue;
            }
            if !row.retain
                && let Err(error) = self.provider_of(row, row.current.local)
            {
                problems.push(error.to_string());
            }
            changes.push(Change {
                id: id.clone(),
                kind: row.kind.clone(),
                target: None,
                renamed_from: None,
                action: if row.retain {
                    Action::Forget
                } else {
                    Action::Delete
                },
                conditional: false,
                props: Vec::new(),
                grants: Vec::new(),
                leftovers: 0,
            });
        }
        if !problems.is_empty() {
            return Err(Error::invalid(problems.join("\n")));
        }
        let claims = Claims::collect(self, document, rows, &decided)?;
        for change in &mut changes {
            let targets = match change.action {
                Action::Delete | Action::Forget => &claims.current,
                _ => &claims.planned,
            };
            change.target = targets.get(&change.id).cloned();
        }
        Ok(Plan {
            stack: document.stack.clone(),
            stage: document.stage.clone(),
            changes,
            work: Work {
                claims,
                document: document.clone(),
                rows: saved,
                migration,
                imports,
                reserved: reserved.into_inner(),
                decided,
                secrets,
            },
        })
    }

    /// Plan `document`, ask `approver`, then do what the plan shows. The
    /// stage is held for the whole of it, so no other deploy can run in
    /// between.
    pub async fn deploy(&self, document: &Document, approver: &dyn Approver) -> Result<Deployment> {
        let lock = self.state.lock(&document.stack, &document.stage).await?;
        lock.run(async {
            let plan = self.plan(document).await?;
            if !approver.plan(&plan).await {
                return Err(Error::conflict(
                    "the plan was not approved; nothing was changed",
                ));
            }
            self.execute(plan, approver).await
        })
        .await
    }

    /// Do what `plan` shows. Fails without changing anything if state or a
    /// known physical target has changed since the plan was made.
    pub async fn apply(&self, plan: Plan, approver: &dyn Approver) -> Result<Deployment> {
        let lock = self.state.lock(&plan.stack, &plan.stage).await?;
        lock.run(async {
            self.check_targets(&plan.work.document)?;
            if self.rows(&plan.stack, &plan.stage).await? != plan.work.rows
                || crate::imports::read(&plan.work.document, self.state).await? != plan.work.imports
            {
                return Err(Error::conflict(
                    "state has changed since this plan was made; plan again",
                ));
            }
            self.execute(plan, approver).await
        })
        .await
    }

    /// Delete everything a stage holds. Resources marked `retain` are
    /// forgotten and left in the cloud.
    pub async fn destroy(
        &self,
        stack: &str,
        stage: &str,
        approver: &dyn Approver,
    ) -> Result<Deployment> {
        self.deploy(&Document::empty(stack, stage), approver).await
    }

    /// Probe a peer before any member changes its wiring or deletes a generation.
    /// The caller checkpoints the entire group together before the first write.
    async fn reserve_peer(
        &self,
        document: &Document,
        resource: &Resource,
        decision: &Decided,
        action: Action,
        prior: Option<&Row>,
    ) -> Result<Option<Row>> {
        if !matches!(action, Action::Create | Action::Adopt | Action::Replace) {
            return Ok(None);
        }
        let identity = Identity {
            stack: &document.stack,
            stage: &document.stage,
            id: &resource.id,
            instance: &decision.instance,
            naming_id: naming_id(prior, &decision.instance),
        };
        let inputs = decision
            .expect
            .as_ref()
            .ok_or_else(|| Error::invalid("unknown inputs in binding cycle"))?;
        let provider = self.provider(&resource.kind, resource.local)?;
        // Probe every target before even one peer can change its wiring
        // or delete an old generation. Keep the per-write check as well.
        let target = self
            .target(
                provider,
                identity,
                resource,
                &inputs.props,
                prior,
                decision.delete_first,
            )
            .await?;
        if target.instance != decision.instance {
            return Err(Error::conflict(
                "a reserved identity changed after planning",
            ));
        }
        if prior.is_some_and(|row| row.current.instance == decision.instance) {
            return Ok(None);
        }
        let generation = Generation {
            encrypted_attrs: None,
            instance: decision.instance.clone(),
            naming_id: identity.naming_id.map(str::to_owned),
            local: resource.local,
            version: provider.version(),
            inputs: inputs.clone(),
            attrs: None,
            upstream: resource.upstream().into_iter().collect(),
        };
        let retain = resource.retain;
        let protect = resource.protect;
        let intent = match prior {
            None => Transition::Create {
                id: resource.id.clone(),
                kind: resource.kind.clone(),
                origin: self.providers.origin(&resource.kind).map(str::to_owned),
                retain,
                protect,
                generation,
            },
            Some(row) if interrupted(row) => Transition::Resume {
                generation,
                retain,
                protect,
            },
            Some(_) => Transition::Replace {
                generation,
                delete_first: decision.delete_first,
                retain,
            },
        };
        let mut row = step(prior, intent)?.unwrap();
        row.default_provider = self.providers.is_default(&resource.kind);
        Ok(Some(row))
    }

    /// Re-evaluate only decisions that depended on late outputs. A change of
    /// identity would invalidate the other peers' plans, so stop the whole
    /// group before recording even one intent in that case.
    async fn checkpoint_cycle(
        &self,
        group: &[usize],
        plan: &CyclePlan<'_>,
        rows: &Rows<'_>,
        resolver: &Resolver<'_>,
        attrs: &RefCell<Attrs>,
    ) -> Result<BTreeMap<usize, Planned>> {
        let mut snapshot = rows.rows.borrow().clone();
        let mut resolved = BTreeMap::new();
        let mut changed = false;
        for &i in group {
            let resource = &plan.document.resources[i];
            let prior = snapshot.get(&resource.id);
            let decision = &plan.decisions[i];
            let action = plan.changes[i].action;
            let (decision, action) = if decision.expect.is_some() {
                (decision, action)
            } else {
                let known = known_inputs(resource, &attrs.borrow(), plan.reserved);
                let result = self
                    .plan_resource(
                        plan.document,
                        resource,
                        prior,
                        resolver,
                        &known,
                        plan.reserved.get(&resource.id),
                    )
                    .await
                    .with_context(|| resource.id.clone())?;
                if result.decided.instance != decision.instance
                    || result.decided.delete_first != decision.delete_first
                    || !(action == result.change.action || result.change.action == Action::Noop)
                    || result.decided.expect.is_none()
                {
                    return Err(Error::conflict(format!(
                        "{}: resolved inputs changed the binding cycle. Plan again",
                        resource.id
                    )));
                }
                let settled = resolved.entry(i).or_insert(result);
                (&settled.decided, settled.change.action)
            };
            if let Some(row) = self
                .reserve_peer(plan.document, resource, decision, action, prior)
                .await?
            {
                snapshot.insert(resource.id.clone(), row);
                changed = true;
            }
        }
        if changed {
            self.state
                .replace_rows(rows.stack, rows.stage, &snapshot)
                .await?;
            rows.rows.replace(snapshot);
        }
        Ok(resolved)
    }

    async fn execute(&self, plan: Plan, approver: &dyn Approver) -> Result<Deployment> {
        let Plan {
            stack,
            stage,
            changes: planned,
            work,
        } = plan;
        let document = &work.document;
        let mut graph = Graph::new(document)?;
        let resolver = Resolver {
            program: self.program,
            imports: &work.imports,
            secrets: &work.secrets,
        };
        let mut checkpoint = work.migration.is_some();
        let mut initial = work.migration.map_or(work.rows, |m| m.rows);
        // A provider can resolve identical props differently, for example
        // after changing directories. Check before even a migration writes.
        if Claims::collect(self, document, &initial, &work.decided)? != work.claims {
            return Err(Error::conflict(
                "physical targets changed since planning. Plan again before applying",
            ));
        }
        let mut deferred = BTreeSet::new();
        for (i, decision) in work.decided.iter().enumerate() {
            if decision.expect.is_none() && graph.group(i).len() > 1 {
                deferred.insert(graph.group(i)[0]);
            }
        }
        for &leader in &deferred {
            graph.defer_cycle(leader);
        }
        for (i, resource) in document.resources.iter().enumerate() {
            if !work.reserved.contains_key(&resource.id) || deferred.contains(&graph.group(i)[0]) {
                continue;
            }
            if let Some(row) = self
                .reserve_peer(
                    document,
                    resource,
                    &work.decided[i],
                    planned[i].action,
                    initial.get(&resource.id),
                )
                .await?
            {
                initial.insert(resource.id.clone(), row);
                checkpoint = true;
            }
        }
        if checkpoint {
            self.state.replace_rows(&stack, &stage, &initial).await?;
        }
        let rows = Rows {
            engine: self,
            stack: &stack,
            stage: &stage,
            rows: RefCell::new(initial),
            claims: RefCell::new(work.claims),
            links: document
                .resources
                .iter()
                .map(|r| (r.id.clone(), super::drift::links(r)))
                .collect(),
        };
        let attrs: RefCell<Attrs> = RefCell::new(Attrs::new());
        let reported: RefCell<BTreeMap<String, Value>> = RefCell::new(BTreeMap::new());
        let done: RefCell<Vec<(String, Action)>> = RefCell::new(Vec::new());
        let failures: RefCell<Vec<String>> = RefCell::new(Vec::new());

        let cycles = CyclePlan {
            document,
            changes: &planned,
            decisions: &work.decided,
            reserved: &work.reserved,
        };
        let resolved = RefCell::new(BTreeMap::<usize, Planned>::new());
        let visit = |i: usize| -> LocalBoxFuture<'_, bool> {
            if let Some(group) = graph.checkpoint(i) {
                let prepare = self.checkpoint_cycle(group, &cycles, &rows, &resolver, &attrs);
                let (resolved, failures) = (&resolved, &failures);
                return Box::pin(async move {
                    match prepare.await {
                        Ok(results) => {
                            resolved.borrow_mut().extend(results);
                            true
                        }
                        Err(error) => {
                            failures.borrow_mut().push(error.to_string());
                            false
                        }
                    }
                });
            }
            let resource = &document.resources[i];
            let settled = resolved.borrow_mut().remove(&i);
            let reserved = &work.reserved;
            let (rows, resolver, attrs, reported, done, failures, planned, decided) = (
                &rows,
                &resolver,
                &attrs,
                &reported,
                &done,
                &failures,
                &planned[i],
                &work.decided[i],
            );
            Box::pin(async move {
                let known = known_inputs(resource, &attrs.borrow(), reserved);
                let reservation = reserved.get(&resource.id);
                let (planned, decided) = settled
                    .as_ref()
                    .map_or((planned, decided), |p| (&p.change, &p.decided));
                let outcome = self
                    .apply_resource(
                        document,
                        resource,
                        rows,
                        resolver,
                        &known,
                        planned,
                        decided,
                        approver,
                        reservation,
                    )
                    .await;
                match outcome {
                    Ok((action, value)) => {
                        attrs
                            .borrow_mut()
                            .insert(resource.id.clone(), Rc::new(crate::seal::known(&value)));
                        reported
                            .borrow_mut()
                            .insert(resource.id.clone(), value.redacted());
                        done.borrow_mut().push((resource.id.clone(), action));
                        true
                    }
                    Err(error) => {
                        let message = error.to_string();
                        self.reporter.event(Event::Failed {
                            id: &resource.id,
                            kind: &resource.kind,
                            error: &message,
                        });
                        failures
                            .borrow_mut()
                            .push(format!("{}: {message}", resource.id));
                        false
                    }
                }
            })
        };
        let skipped = |i: usize, because: usize| {
            if graph.checkpoint(i).is_some() {
                return;
            }
            let blocker = if graph.checkpoint(because).is_some() {
                "unresolved cycle"
            } else {
                &document.resources[because].id
            };
            self.reporter.event(Event::Skipped {
                id: &document.resources[i].id,
                kind: &document.resources[i].kind,
                because: blocker,
            });
        };
        walk(&graph, self.options.concurrency, visit, skipped).await;

        let declared: BTreeSet<&str> = document
            .resources
            .iter()
            .map(|resource| resource.id.as_str())
            .collect();
        let mut failures = failures.into_inner();
        let mut done = done.into_inner();
        // Deletes come last, and only once everything declared is in
        // place: until then something may still point at what is doomed.
        if failures.is_empty() {
            let mut doomed = Vec::new();
            for (id, row) in rows.rows.borrow().iter() {
                let orphan = !declared.contains(id.as_str());
                if !orphan && row.retired.is_empty() {
                    continue;
                }
                let mut upstream: BTreeSet<String> = row
                    .retired
                    .iter()
                    .flat_map(|old| old.upstream.iter().cloned())
                    .collect();
                if orphan {
                    upstream.extend(row.current.upstream.iter().cloned());
                }
                upstream.remove(id);
                doomed.push(Doomed {
                    row: row.clone(),
                    orphan,
                    upstream,
                });
            }
            self.delete_all(&rows, doomed, &mut done, &mut failures)
                .await;
        } else {
            let pending = rows
                .rows
                .borrow()
                .keys()
                .filter(|id| !declared.contains(id.as_str()))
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

        let attrs = attrs.into_inner();
        let mut outputs = BTreeMap::new();
        for (name, expr) in &document.outputs {
            let value = resolver
                .resolve(expr, &attrs)
                .await
                .with_context(|| format!("resolving the stack output {name:?}"))?;
            let value = crate::seal::complete(&value).ok_or_else(|| {
                Error::msg(format!(
                    "the stack output {name:?} is still unknown after everything was deployed"
                ))
            })?;
            outputs.insert(name.clone(), value);
        }
        let outputs: Data = Tree::Map(outputs);
        // An output may be a secret. The record of it is sealed like
        // everything else in state; the caller still gets the value.
        let recorded: Option<Sealed> = settled(&seal(&known(&outputs), None, self.runtime)?);
        self.state
            .put_outputs(
                &stack,
                &stage,
                recorded
                    .as_ref()
                    .filter(|_| !document.resources.is_empty() || !document.outputs.is_empty()),
            )
            .await
            .context("saving the stack outputs")?;

        Ok(Deployment {
            stage,
            outputs,
            resource_types: document
                .resources
                .iter()
                .map(|r| (r.id.clone(), r.kind.clone()))
                .collect(),
            resources: reported.into_inner(),
            changes: done,
        })
    }

    fn started(&self, resource: &Resource, action: Action) -> Instant {
        self.reporter.event(Event::Started {
            id: &resource.id,
            kind: &resource.kind,
            action,
        });
        Instant::now()
    }

    fn finished(&self, resource: &Resource, action: Action, since: Instant) {
        self.reporter.event(Event::Finished {
            id: &resource.id,
            kind: &resource.kind,
            action,
            elapsed: since.elapsed(),
        });
    }

    /// Bring one declared resource to its desired state and record it.
    #[allow(clippy::too_many_arguments)]
    async fn apply_resource(
        &self,
        document: &Document,
        resource: &Resource,
        rows: &Rows<'_>,
        resolver: &Resolver<'_>,
        attrs: &Attrs,
        planned: &Change,
        decided: &Decided,
        approver: &dyn Approver,
        reservation: Option<&Reservation>,
    ) -> Result<(Action, Data)> {
        let partial = resolver.inputs(&resource.inputs, attrs).await?;
        let inputs = complete_inputs(&partial).ok_or_else(|| {
            Error::msg(format!(
                "the inputs of {} depend on a value that is still unknown after everything it depends on was deployed",
                resource.id
            ))
        })?;
        let row = rows.get(&resource.id);
        // Seal against what the plan expected first, so that the same
        // values give the same fingerprints the plan compared.
        let reference = decided
            .expect
            .as_ref()
            .or(row.as_ref().map(|row| &row.current.inputs));
        let veiled = seal_inputs(&partial, reference, self.runtime)?;
        let sealed = settled_inputs(&veiled).ok_or_else(|| {
            Error::msg("spelter bug: resolved inputs still hold an unknown value")
        })?;
        let upstream: Vec<String> = resource.upstream().into_iter().collect();
        let identity = |instance| Identity {
            stack: &document.stack,
            stage: &document.stage,
            id: &resource.id,
            instance,
            naming_id: naming_id(row.as_ref(), instance),
        };
        if reservation.is_some() && decided.expect.as_ref() != Some(&sealed) {
            return Err(Error::conflict(
                "the inputs of a binding cycle changed after planning. Plan again",
            ));
        }
        if resource.kind == spelter_core::ACTION {
            let cached = row
                .as_ref()
                .filter(|row| row.status == Status::Live && row.current.inputs == sealed);
            if let Some(row) = cached
                && (planned.action == Action::Noop || planned.conditional)
                && self
                    .program
                    .action_valid(&resource.id, action_result(row)?)?
            {
                if row.current.upstream != upstream {
                    rows.record(
                        &resource.id,
                        Transition::Record {
                            inputs: sealed,
                            upstream,
                            retain: true,
                            protect: false,
                        },
                    )
                    .await?;
                }
                return Ok((Action::Noop, Data::from(action_result(row)?.clone())));
            }
            if planned.action == Action::Noop {
                let now = Change {
                    action: Action::Run,
                    ..planned.clone()
                };
                if !approver.amendment(Amendment { planned, now: &now }).await {
                    return Err(Error::conflict(
                        "the action's input changed since planning. Plan again",
                    ));
                }
            }
            let since = self.started(resource, Action::Run);
            let generation = Generation {
                encrypted_attrs: None,
                instance: decided.instance.clone(),
                naming_id: None,
                local: resource.local,
                version: self
                    .providers
                    .select(&resource.kind, resource.local)
                    .map_or(0, Provider::version),
                inputs: sealed.clone(),
                attrs: None,
                upstream: upstream.clone(),
            };
            let intent = match row {
                None => Transition::Create {
                    id: resource.id.clone(),
                    kind: resource.kind.clone(),
                    origin: None,
                    retain: true,
                    protect: false,
                    generation,
                },
                Some(ref old) if interrupted(old) => Transition::Resume {
                    generation,
                    retain: true,
                    protect: false,
                },
                Some(_) => Transition::Update {
                    upstream: upstream.clone(),
                    protect: false,
                },
            };
            rows.record(&resource.id, intent).await?;
            let input = inputs
                .props
                .get("input")
                .ok_or_else(|| Error::invalid("missing action input"))?
                .clone();
            let result = plain_attrs(
                &resource.kind,
                self.program.action(&resource.id, input).await?,
            )?;
            rows.record(
                &resource.id,
                Transition::Confirm {
                    inputs: sealed,
                    encrypted_attrs: None,
                    attrs: serde_json::json!({"result":result}),
                    upstream,
                    retain: true,
                    protect: false,
                },
            )
            .await?;
            self.finished(resource, Action::Run, since);
            return Ok((Action::Run, Data::from(result)));
        }
        let provider = self.provider(&resource.kind, resource.local)?;
        if provider.generates_secrets() {
            if resource.lookup {
                return Err(Error::invalid(
                    "cannot look up generated private attributes",
                ));
            }
            self.runtime.require_key()?;
        }
        if resource.lookup {
            let attrs = self
                .lookup(provider, identity(&decided.instance), &sealed.props)
                .await?;
            return Ok((Action::Read, Data::from(attrs)));
        }
        let confirm = |attrs: &Data, encrypted_attrs| Transition::Confirm {
            encrypted_attrs,
            inputs: sealed.clone(),
            attrs: attrs.redacted(),
            upstream: upstream.clone(),
            retain: resource.retain,
            protect: resource.protect,
        };

        // An unknown input can resolve to a replacement. Decide that before
        // checking the target, including when the plan expected an update.
        let (action, delete_first, instance) = if let Some(row) = &row
            && !interrupted(row)
            && row.current.local == resource.local
            && decided.expect.as_ref() != Some(&sealed)
        {
            let current = identity(&row.current.instance);
            let settled = self
                .settle(current, provider, row, &partial, &veiled, resource.protect)
                .await?;
            if settled.action == Action::Replace && (row.protect || resource.protect) {
                return Err(protected("replace"));
            }
            if settled.action.weight() > planned.action.weight() {
                let now = Change {
                    id: resource.id.clone(),
                    kind: resource.kind.clone(),
                    target: None,
                    renamed_from: planned.renamed_from.clone(),
                    action: settled.action,
                    conditional: false,
                    props: settled.diff.props,
                    grants: settled.diff.grants,
                    leftovers: 0,
                };
                let amendment = Amendment { planned, now: &now };
                if !approver.amendment(amendment).await {
                    return Err(Error::conflict(format!(
                        "stopped before changing it: it needs {}, and the plan showed {}. Deploy again to see the new plan",
                        wording(settled.action),
                        wording(planned.action)
                    )));
                }
            }
            let instance = match (settled.action, planned.action) {
                (Action::Replace, Action::Replace) => decided.instance.clone(),
                (Action::Replace, _) => self.runtime.random_hex(16)?,
                _ => row.current.instance.clone(),
            };
            (settled.action, settled.delete_first, instance)
        } else {
            (
                planned.action,
                decided.delete_first,
                decided.instance.clone(),
            )
        };

        if matches!(action, Action::Create | Action::Adopt | Action::Replace) {
            // A name can resolve late, or be taken after plan approval.
            // Recheck before writing the row or running a delete-first step.
            let target = self
                .target(
                    provider,
                    identity(&instance),
                    resource,
                    &sealed.props,
                    row.as_ref(),
                    delete_first,
                )
                .await?;
            let key = provider.physical_key(identity(&target.instance), &sealed.props)?;
            rows.claims
                .borrow_mut()
                .claim(&resource.kind, resource.local, key, &resource.id)?;
            let action = match (&row, &target.observed) {
                (None, Some(_)) => Action::Adopt,
                (None, None) => Action::Create,
                _ => action,
            };
            let since = self.started(resource, action);
            let generation = Generation {
                encrypted_attrs: None,
                instance: target.instance.clone(),
                naming_id: naming_id(row.as_ref(), &target.instance).map(str::to_owned),
                local: resource.local,
                version: provider.version(),
                inputs: sealed.clone(),
                // An explicit adoption can fail before the provider has taken
                // ownership. Do not treat that observation as a confirmed object.
                attrs: target
                    .observed
                    .as_ref()
                    .filter(|found| found.owned)
                    .map(|found| found.attrs.clone()),
                upstream: upstream.clone(),
            };
            let retain = resource.retain;
            let transition = match &row {
                None => Transition::Create {
                    id: resource.id.clone(),
                    kind: resource.kind.clone(),
                    origin: self.providers.origin(&resource.kind).map(str::to_string),
                    retain,
                    protect: resource.protect,
                    generation,
                },
                Some(row) if interrupted(row) => Transition::Resume {
                    generation,
                    retain,
                    protect: resource.protect,
                },
                Some(_) => Transition::Replace {
                    generation,
                    delete_first,
                    retain,
                },
            };
            rows.record(&resource.id, transition).await?;
            self.delete_first(rows, &resource.id).await?;
            let reported = self
                .patiently(&resource.id, || {
                    provider.apply(Apply {
                        protected: resource.protect,
                        previous: None,
                        identity: identity(&target.instance),
                        inputs: &inputs,
                        prior: None,
                        attrs: target.observed.as_ref().map(|found| &found.attrs),
                    })
                })
                .await?;
            if let Some(reserved) = reservation {
                reserved.check(&resource.id, &reported.redacted())?;
            }
            let encrypted = self.runtime.encrypt(
                identity(&target.instance),
                &reported,
                provider.generates_secrets(),
            )?;
            rows.record(&resource.id, confirm(&reported, encrypted))
                .await?;
            self.finished(resource, action, since);
            return Ok((action, reported));
        }

        let row = row
            .as_ref()
            .ok_or_else(|| Error::msg("spelter bug: missing row for an existing resource"))?;
        match action {
            Action::Update => {
                let since = self.started(resource, Action::Update);
                // The row keeps the last confirmed inputs and attributes
                // until the update is confirmed, so a failure is compared
                // against them next time.
                rows.record(
                    &resource.id,
                    Transition::Update {
                        protect: resource.protect,
                        upstream: upstream.clone(),
                    },
                )
                .await?;
                let previous = row
                    .current
                    .encrypted_attrs
                    .as_ref()
                    .map(|_| {
                        self.runtime
                            .restore(identity(&row.current.instance), &row.current)
                    })
                    .transpose()?;
                let prior = row.current.attrs.as_ref().map(|attrs| Prior {
                    inputs: &row.current.inputs,
                    attrs,
                });
                let reported = self
                    .patiently(&resource.id, || {
                        provider.apply(Apply {
                            protected: row.protect || resource.protect,
                            previous: previous.as_ref(),
                            identity: identity(&row.current.instance),
                            inputs: &inputs,
                            prior,
                            attrs: row.current.attrs.as_ref(),
                        })
                    })
                    .await?;
                if let Some(reserved) = reservation {
                    reserved.check(&resource.id, &reported.redacted())?;
                }
                let encrypted = self.runtime.encrypt(
                    identity(&row.current.instance),
                    &reported,
                    provider.generates_secrets(),
                )?;
                rows.record(&resource.id, confirm(&reported, encrypted))
                    .await?;
                self.finished(resource, Action::Update, since);
                Ok((Action::Update, reported))
            }
            _ => {
                let reported = self
                    .runtime
                    .restore(identity(&row.current.instance), &row.current)?;
                let recorded = row.current.inputs == sealed
                    && row.current.upstream == upstream
                    && row.retain == resource.retain
                    && row.protect == resource.protect
                    && row.links == rows.links[&resource.id];
                if !recorded {
                    rows.record(
                        &resource.id,
                        Transition::Record {
                            inputs: sealed,
                            upstream,
                            retain: resource.retain,
                            protect: resource.protect,
                        },
                    )
                    .await?;
                }
                Ok((Action::Noop, reported))
            }
        }
    }

    /// Delete the replaced generations that cannot exist beside their
    /// replacement, before the replacement is created.
    async fn delete_first(&self, rows: &Rows<'_>, id: &str) -> Result<()> {
        loop {
            let Some(row) = rows.get(id) else {
                return Ok(());
            };
            let Some(old) = row.retired.iter().find(|old| old.delete_first).cloned() else {
                return Ok(());
            };
            if !row.retain {
                self.delete_retired(rows, &row, &old).await?;
            }
            rows.record(
                id,
                Transition::Drop {
                    instance: old.instance,
                },
            )
            .await?;
        }
    }

    /// Delete one generation of a resource from the cloud. It is found
    /// from its identity and props; attributes are only a hint.
    async fn delete_retired(&self, rows: &Rows<'_>, row: &Row, old: &Retired) -> Result<()> {
        let provider = self.provider_of(row, old.local)?;
        let request = Delete {
            identity: Identity {
                stack: rows.stack,
                stage: rows.stage,
                id: &row.id,
                instance: &old.instance,
                naming_id: old.naming_id.as_deref(),
            },
            props: &old.props,
            attrs: old.attrs.as_ref(),
        };
        if old.attrs.is_none() {
            // A failed attempt reserves a name in state, but it may never
            // have created the object now at that address. An absent object
            // can still have partial side effects for the provider to clean up.
            let observed = self
                .patiently(&row.id, || {
                    provider.observe(Observe {
                        identity: request.identity,
                        props: request.props,
                        attrs: None,
                    })
                })
                .await?;
            if observed.is_some_and(|found| !found.owned) {
                return Ok(());
            }
        }
        match self.patiently(&row.id, || provider.delete(request)).await {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    /// Delete everything in `doomed`, dependents before what they depend
    /// on, independent ones at the same time.
    async fn delete_all(
        &self,
        rows: &Rows<'_>,
        mut doomed: Vec<Doomed>,
        done: &mut Vec<(String, Action)>,
        failures: &mut Vec<String>,
    ) {
        while !doomed.is_empty() {
            let names: BTreeSet<String> = doomed.iter().map(|item| item.row.id.clone()).collect();
            let needed: BTreeSet<String> = doomed
                .iter()
                .flat_map(|item| item.upstream.iter())
                .filter(|name| names.contains(*name))
                .cloned()
                .collect();
            let (mut wave, rest): (Vec<Doomed>, Vec<Doomed>) = doomed
                .into_iter()
                .partition(|item| !needed.contains(&item.row.id));
            doomed = rest;
            if wave.is_empty() {
                // State records a dependency cycle. Order no longer helps.
                wave = std::mem::take(&mut doomed);
            }
            let mut failed = false;
            for batch in wave.chunks(self.options.concurrency.max(1)) {
                let results = join_all(batch.iter().map(|item| self.delete_one(rows, item))).await;
                for (item, result) in batch.iter().zip(results) {
                    match result {
                        Ok(Some(action)) => done.push((item.row.id.clone(), action)),
                        Ok(None) => {}
                        Err(error) => {
                            let message = error.to_string();
                            self.reporter.event(Event::Failed {
                                id: &item.row.id,
                                kind: &item.row.kind,
                                error: &message,
                            });
                            failures.push(format!("{}: {message}", item.row.id));
                            failed = true;
                        }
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
    async fn delete_one(&self, rows: &Rows<'_>, item: &Doomed) -> Result<Option<Action>> {
        let row = &item.row;
        let since = Instant::now();
        if item.orphan && !row.retain {
            self.reporter.event(Event::Started {
                id: &row.id,
                kind: &row.kind,
                action: Action::Delete,
            });
            rows.record(&row.id, Transition::Delete).await?;
        }
        for old in &row.retired {
            // Retained objects stay in the cloud; only the record goes.
            if !row.retain {
                self.delete_retired(rows, row, old).await?;
            }
            rows.record(
                &row.id,
                Transition::Drop {
                    instance: old.instance.clone(),
                },
            )
            .await?;
        }
        if !item.orphan {
            return Ok(None);
        }
        let action = if row.retain {
            Action::Forget
        } else {
            let current = Retired {
                instance: row.current.instance.clone(),
                naming_id: row.current.naming_id.clone(),
                local: row.current.local,
                props: row.current.inputs.props.clone(),
                attrs: row.current.attrs.clone(),
                upstream: Vec::new(),
                delete_first: false,
            };
            self.delete_retired(rows, row, &current).await?;
            Action::Delete
        };
        rows.record(&row.id, Transition::Forget).await?;
        self.reporter.event(Event::Finished {
            id: &row.id,
            kind: &row.kind,
            action,
            elapsed: since.elapsed(),
        });
        Ok(Some(action))
    }
}
