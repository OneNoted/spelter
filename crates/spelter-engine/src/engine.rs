mod admit;
pub use admit::More;
pub(crate) mod approval;
mod claims;
mod contents;
mod execution;
mod planning;

use crate::graph::{Graph, Reservations};
use crate::plan::{Action, Change, Decided, Diff, Plan, diff};
use crate::provider::Providers;
use crate::resolve::{Attrs, agree, secret_key, secrets_of};
use crate::runtime::Runtime;
use crate::seal::{Veil, known};
use crate::{Advice, Drift};
pub(crate) use claims::Claims;
use futures_util::future::{BoxFuture, LocalBoxFuture};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use spelter_core::{
    Data, Document, Effect, Error, ErrorKind, Evidence, Hidden, Identity, Inputs, Judged, Observe,
    Observed, Opaque, Parent, Partial, PlanRequest, Prior, Program, Provider, Resource, Result,
    ResultExt, Row, Sealed, StateStore, Status, Step, Tree, Verdict, judge,
};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

/// Something that happened to one resource during a deploy.
#[derive(Clone, Debug)]
pub enum Event<'a> {
    /// A provider call is about to start.
    Started {
        id: &'a str,
        kind: &'a str,
        /// What is being done.
        action: Action,
    },
    /// The resource reached its desired state.
    Finished {
        id: &'a str,
        kind: &'a str,
        /// What was done.
        action: Action,
        /// How long it took.
        elapsed: Duration,
    },
    /// The provider is not ready yet. The engine waits and tries again.
    Waiting {
        id: &'a str,
        /// What the provider said.
        reason: &'a str,
    },
    /// The provider failed. State keeps what was in progress, so the next
    /// deploy picks it up.
    Failed {
        id: &'a str,
        kind: &'a str,
        /// Why it failed.
        error: &'a str,
    },
    /// Nothing was attempted, because something this depends on failed.
    Skipped {
        id: &'a str,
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
    pub more: More,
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
    /// Boundary returned by Selection::project alongside a partial document.
    pub selection: Option<crate::Selection>,
    /// Reject remote declarations and remote generations in saved state.
    pub local_only: bool,
    /// Take over resources that exist but were not created by this stack.
    pub adopt: bool,
    /// Refresh managed objects and rerun actions even with unchanged inputs.
    pub force: bool,
    /// How many provider calls may run at the same time.
    pub concurrency: usize,
    /// How long to keep retrying a provider that says it is not ready.
    pub patience: Duration,
    /// How a refusal says what to write, in the language of the program.
    /// The default says it in words alone ([`Advice::plain`]).
    pub advise: fn(&Advice) -> String,
    /// The plan destroys the stage, rather than deploy a program that
    /// declares nothing. Only what a refusal advises differs.
    pub destroying: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            selection: None,
            local_only: false,
            adopt: false,
            force: false,
            concurrency: 16,
            patience: Duration::from_secs(180),
            advise: Advice::plain,
            destroying: false,
        }
    }
}

/// What a deploy did.
#[derive(Clone, Debug)]
pub struct Deployment {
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
#[derive(Clone)]
pub struct Engine<'a> {
    /// The providers, by resource type.
    pub providers: &'a Providers,
    pub state: &'a dyn StateStore,
    /// Answers for the document's functions and secrets.
    pub program: &'a dyn Program,
    pub reporter: &'a dyn Reporter,
    pub runtime: &'a Runtime,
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

async fn walk<'a>(
    graph: &Graph,
    limit: usize,
    exclusive_write: impl Fn(usize) -> bool,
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
            let exclusive = graph.checkpoint(i).is_some() || exclusive_write(i);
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

struct Settled {
    action: Action,
    conditional: bool,
    delete_first: bool,
    attrs: Partial,
    diff: Diff,
}

struct Planned {
    change: Change,
    decided: Decided,
    attrs: Partial,
}

struct Target {
    delete_first: bool,
    instance: String,
    found: Option<Found>,
}

impl Target {
    fn observed(&self) -> Option<&Found> {
        self.found
            .as_ref()
            .filter(|found| found.verdict != Verdict::Made)
    }

    fn expected(&self) -> Option<&Evidence> {
        self.found.as_ref().map(|found| &found.evidence)
    }
}

#[derive(Clone)]
pub(crate) struct Found {
    pub(crate) attrs: Value,
    pub(crate) evidence: Evidence,
    pub(crate) verdict: Verdict,
    /// The object state recorded is gone, and this one stands in its place.
    pub(crate) replaced: bool,
}

impl Found {
    /// Someone other than the generation asked about holds it.
    pub(crate) fn elsewhere(&self) -> bool {
        !matches!(self.verdict, Verdict::Ours | Verdict::Made)
    }
}

/// What a recorded generation's address holds: the one place that turns
/// "replaced" into "gone".
pub(crate) enum Standing {
    /// The object state recorded, whoever holds it now.
    Recorded(Found),
    /// The object state recorded is gone. Nothing stands in its place, or
    /// another object does.
    Gone { occupant: Option<Found> },
}

/// Why the object found at a recorded generation's address is not taken.
const OCCUPIED: &str = "its recorded object is gone and another is in its place";

/// Said of a generation that never confirmed an object and finds one at its
/// address that nothing shows to be this stack's, which a removal forgets.
pub(crate) const NOT_CONFIRMED: &str = "No object was ever confirmed for it, and nothing shows that the one at its address is this stack's. That one stays.";

/// Said of a generation whose object was replaced, which a removal forgets.
pub(crate) const OCCUPANT_STAYS: &str =
    "Its recorded object is gone and another stands in its place. That one stays.";

fn naming_id<'a>(row: Option<&'a Row>, instance: &str) -> Option<&'a str> {
    let row = row?;
    if row.current().instance() == instance {
        return row.current().naming_id();
    }
    row.retired()
        .iter()
        .find(|g| g.instance() == instance)?
        .naming_id()
}

fn keeps_credentials(provider: &dyn Provider) -> bool {
    provider.generates_secrets() && provider.observation() != spelter_core::Observation::StateOnly
}

fn interrupted(row: &Row) -> bool {
    matches!(
        row.status(),
        Status::Pending(Step::Create | Step::Replace | Step::Delete)
    )
}

fn can_settle(row: &Row, resource: &Resource) -> bool {
    !interrupted(row) && row.current().provider() == &resource.provider
}

impl Engine<'_> {
    fn kept_replacement(&self, id: &str, notes: &[String]) -> Error {
        let advice = (self.options.advise)(&Advice::AllowReplacement { id: id.into() });
        let mut reason = format!(
            "Replacing {id} at the same address would delete it first. The program keeps it on removal, so it cannot be replaced."
        );
        for note in notes {
            reason.push(' ');
            reason.push_str(note.trim_end_matches('.'));
            reason.push('.');
        }
        Error::conflict(format!("{reason} {advice}"))
    }

    pub(crate) fn protected(&self, action: &str) -> Error {
        let advice = (self.options.advise)(&Advice::Unprotect);
        Error::conflict(format!("{}. {advice}", crate::plan::protected(action)))
    }

    /// Why a repair stops at an object in place of the recorded one.
    pub(crate) fn repair_takes_nothing(&self, occupant: Option<&Verdict>) -> Error {
        let kept = matches!(occupant, Some(Verdict::Generation(_)));
        let advice = (self.options.advise)(&Advice::Adopt { kept });
        Error::conflict(format!(
            "{OCCUPIED}, and a repair takes over nothing; {advice}"
        ))
    }

    fn already_exists(&self) -> Error {
        let advice = (self.options.advise)(&Advice::Adopt { kept: false });
        Error::conflict(format!(
            "it already exists and has no ownership record in this state; {advice}"
        ))
    }

    fn kept_earlier(&self) -> Error {
        let advice = (self.options.advise)(&Advice::Adopt { kept: true });
        Error::conflict(format!(
            "it already exists: it was kept by an earlier deploy or destroy of this stack and stage; {advice}"
        ))
    }

    /// The refusal for an object of a kind that cannot be made again,
    /// which is gone, with another in its place or without. A protected
    /// resource keeps its name, so only restoring it or forgetting it is
    /// open to it.
    pub(crate) fn missing(&self, id: &str, drift: Drift, protected: bool) -> Error {
        let occupied = drift == Drift::Replaced;
        let open = if protected {
            let id = id.to_owned();
            let forget = (self.options.advise)(&if occupied {
                Advice::Forget { id: id.clone() }
            } else {
                Advice::ForgetGone { id: id.clone() }
            });
            format!(
                "Restore the original object. While {id} is protected, a new name is not open to it. {forget}"
            )
        } else {
            "Restore the original object or rotate to a new name before deploying".to_owned()
        };
        let occupied = if occupied {
            ", and another object stands at its address"
        } else {
            ""
        };
        Error::conflict(format!("{id} disappeared{occupied}. {open}"))
    }

    pub(crate) fn lost(&self, row: &Row, removed: bool, verdict: Option<&Verdict>) -> Error {
        let id = row.id();
        let advice = self.lost_advice(row, removed);
        let held = held_by(verdict);
        Error::conflict(format!(
            "{id} no longer owns its object: something else holds it now, so it is not deleted. {held}{advice}"
        ))
    }

    fn lost_advice(&self, row: &Row, whole_resource: bool) -> String {
        let id = row.id();
        let whole = whole_resource
            && row.retired().is_empty()
            && row.status() == Status::Live
            && !row.protect();
        if whole {
            let forget = (self.options.advise)(&Advice::Forget { id: id.to_owned() });
            format!("Give it back to {id}, or leave it where it is. {forget}")
        } else {
            format!("Give it back to {id}")
        }
    }
}

impl crate::Providers {
    pub(crate) fn judged(
        &self,
        observed: Option<Observed>,
        request: Observe<'_>,
        generations: &Generations,
    ) -> Result<Option<Found>> {
        let Some(Observed { attrs, evidence }) = observed else {
            return Ok(None);
        };
        let parent = evidence.parent.as_ref();
        let parent_ours = parent
            .map(|parent| self.holds(parent, request.identity, generations))
            .transpose()?;
        let confirmed = request.attrs.is_some();
        let Judged { verdict, replaced } =
            judge(&evidence, request.identity, confirmed, parent_ours);
        Ok(Some(Found {
            attrs,
            evidence,
            verdict,
            replaced,
        }))
    }

    pub(crate) fn standing(
        &self,
        observed: Option<Observed>,
        request: Observe<'_>,
        generations: &Generations,
    ) -> Result<Standing> {
        Ok(match self.judged(observed, request, generations)? {
            Some(found) if found.replaced => Standing::Gone {
                occupant: Some(found),
            },
            Some(found) => Standing::Recorded(found),
            None => Standing::Gone { occupant: None },
        })
    }

    fn holds(&self, parent: &Parent, me: Identity<'_>, generations: &Generations) -> Result<bool> {
        let Some(instance) = parent.mark.instance.as_deref() else {
            return Ok(false);
        };
        let holding = generations.owners.get(instance);
        let Some(holding) = holding.filter(|holding| holding.kind == parent.kind) else {
            return Ok(false);
        };
        let Some(provider) = self.select(&holding.kind, &holding.config) else {
            return Err(Error::conflict(format!(
                "cannot check whether {} belongs to this stage: {} is recorded through {}, which is not linked",
                parent.address,
                holding.id,
                configuration(&holding.config)
            )));
        };
        let identity = Identity {
            id: &holding.id,
            instance,
            naming_id: holding.naming_id.as_deref(),
            ..me
        };
        Ok(provider.physical_key(identity, &holding.props)? == parent.address)
    }
}

pub(crate) struct Generations {
    owners: BTreeMap<String, Holding>,
    declared: std::collections::BTreeSet<String>,
}

struct Holding {
    id: String,
    kind: String,
    config: spelter_core::ProviderConfig,
    naming_id: Option<String>,
    props: Sealed,
}

/// Who holds an object, as a sentence, when its verdict names them.
pub(crate) fn held_by(verdict: Option<&Verdict>) -> String {
    match verdict {
        Some(Verdict::Claimed(by)) => format!("It is held by {by}. "),
        _ => String::new(),
    }
}

pub(crate) fn generations<'a>(
    rows: impl IntoIterator<Item = &'a Row>,
    document: Option<&Document>,
) -> Generations {
    let mut owners = BTreeMap::new();
    for row in rows {
        let current = row.current();
        let current = std::iter::once((
            current.instance(),
            current.provider(),
            current.naming_id(),
            &current.inputs().props,
        ));
        let retired = row
            .retired()
            .iter()
            .map(|old| (old.instance(), old.provider(), old.naming_id(), old.props()));
        for (instance, config, naming_id, props) in current.chain(retired) {
            let holding = Holding {
                id: row.id().to_owned(),
                kind: row.kind().to_owned(),
                config: config.clone(),
                naming_id: naming_id.map(str::to_owned),
                props: props.clone(),
            };
            owners.insert(instance.to_owned(), holding);
        }
    }
    let declared = document
        .into_iter()
        .flat_map(|document| &document.resources)
        .map(|resource| resource.id.clone())
        .collect();
    Generations { owners, declared }
}

fn action_result(row: &Row) -> Result<&Value> {
    row.current()
        .attrs()
        .and_then(|v| v.get("result"))
        .ok_or_else(|| Error::invalid("missing action result"))
}

fn plain(attrs: &Value) -> Partial {
    Tree::from(attrs.clone())
}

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

impl<'e> Engine<'e> {
    fn provider(
        &self,
        kind: &str,
        config: &spelter_core::ProviderConfig,
    ) -> Result<&'e dyn Provider> {
        self.providers.select(kind, config).ok_or_else(|| {
            if let Some(name) = &config.name {
                return Error::invalid(format!(
                    "missing {}provider configuration {name:?} for {kind}",
                    if config.local { "local " } else { "" }
                ));
            }
            if config.local {
                Error::invalid(format!(
                    "no local provider for {kind}. {}",
                    (self.options.advise)(&Advice::LocalProvider)
                ))
            } else {
                Error::invalid(format!("this program has no provider for {kind}"))
            }
        })
    }

    fn checked_provider(&self, resource: &Resource) -> Result<&'e dyn Provider> {
        let provider = self.provider(&resource.kind, &resource.provider)?;
        if provider.generates_secrets() {
            if resource.lookup {
                return Err(Error::invalid(
                    "cannot look up generated private attributes",
                ));
            }
            self.runtime.require_key()?;
        }
        Ok(provider)
    }

    pub(crate) fn provider_of(
        &self,
        row: &Row,
        config: &spelter_core::ProviderConfig,
    ) -> Result<&'e dyn Provider> {
        let kind = row.kind();
        self.providers.select(row.kind(), config).ok_or_else(|| {
            if let Some(name) = &config.name {
                return Error::invalid(format!("missing {}provider configuration {name:?} for {kind}", if config.local {"local "} else {""}));
            }
            if config.local {
                return Error::invalid(format!(
                    "{} requires the local provider for {}", row.id(), row.kind()
                ));
            }
            let add = (self.options.advise)(&Advice::ProviderGone {
                origin: row.origin().map(str::to_owned),
            });
            Error::invalid(format!(
                "state holds {}, a {}, and this program no longer has a provider for that type; {add} to change or delete it",
                row.id(), row.kind()
            ))
        })
    }

    fn check_key(&self, document: &Document) -> Result<()> {
        if self.runtime.has_source() {
            return Ok(());
        }
        let generators = document.resources.iter().filter_map(|r| {
            let provider = self.providers.select(&r.kind, &r.provider)?;
            provider.generates_secrets().then(|| r.id.clone())
        });
        let mut names = secrets_of(document)
            .into_iter()
            .map(|(_, name)| name)
            .chain(generators)
            .take(6)
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Ok(());
        }
        if names.len() == 6 {
            names[5] = "…".into();
        }
        Err(Error::invalid(format!(
            r#"Secrets require a stage key ({}). Configure Stack::new({:?}).state_passphrase_env("STATE_PASSPHRASE")"#,
            names.join(", "),
            document.stack
        )))
    }

    fn check_targets(&self, document: &Document) -> Result<()> {
        if self.options.local_only
            && let Some(r) = document
                .resources
                .iter()
                .find(|r| !r.provider.local && r.kind != spelter_core::ACTION)
        {
            return Err(Error::invalid(format!(
                "{} explicitly targets a remote provider in a dev session",
                r.id
            )));
        }
        Ok(())
    }

    pub(crate) async fn stored_rows(
        &self,
        stack: &str,
        stage: &str,
    ) -> Result<(BTreeMap<String, Row>, Option<spelter_core::Sealed>)> {
        let rows = self
            .state
            .list(stack, stage)
            .await
            .context("reading state")?;
        if self.options.local_only
            && rows.iter().any(|r| {
                r.kind() != spelter_core::ACTION
                    && (!r.current().provider().local
                        || r.retired().iter().any(|g| !g.provider().local))
            })
        {
            return Err(Error::invalid(
                "dev requires a separate stage without remote resources",
            ));
        }
        let mut rows = Row::index(rows)?;
        let stored = self.state.outputs(stack, stage).await?;
        let mut outputs = stored.clone();
        if self.options.local_only
            && self.runtime.record.is_none()
            && (!rows.is_empty() || outputs.is_some())
        {
            return Err(Error::invalid("dev state has no scratch key record"));
        }
        self.runtime
            .project(stack, stage, &mut rows, &mut outputs, None)?;
        Ok((rows, stored))
    }

    pub(crate) async fn read_stage(
        &self,
        stack: &str,
        stage: &str,
    ) -> Result<(BTreeMap<String, Row>, Option<spelter_core::Sealed>)> {
        let (rows, outputs) = self
            .stored_rows(stack, stage)
            .await
            .map_err(|e| self.runtime.opening(e))?;
        self.check_records(&rows, stage)?;
        let kinds = self.options.selection.as_ref().map(|s| s.kinds());
        for row in rows.values() {
            if kinds.as_ref().is_some_and(|k| !k.contains(row.kind())) {
                continue;
            }
            self.pinned(row).await?;
        }
        Ok((rows, outputs))
    }

    /// Refuse a row whose current or retired generation was recorded at
    /// another destination than its provider now points to.
    pub(crate) async fn pinned(&self, row: &Row) -> Result<()> {
        let current = row.current();
        let configurations = std::iter::once((current.provider(), current.destination())).chain(
            row.retired()
                .iter()
                .map(|old| (old.provider(), old.destination())),
        );
        for (config, pin) in configurations {
            if let Some(pin) = pin
                && let Some(provider) = self.providers.select(row.kind(), config)
                && provider.destination().await?.as_deref() != Some(pin)
            {
                return Err(Error::conflict(format!(
                    "{} belongs to destination {pin:?}. Restore the original provider configuration before changing or deleting it",
                    row.id()
                )));
            }
        }
        Ok(())
    }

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

    async fn secrets(&self, document: &Document) -> Result<BTreeMap<String, Hidden>> {
        let mut values = BTreeMap::new();
        let mut missing = Vec::new();
        for (secret, name) in secrets_of(document) {
            match self.program.secret(&secret).await {
                Ok(value) => {
                    values.insert(secret_key(&secret), value);
                }
                Err(_) => match &secret {
                    spelter_core::SecretRef::Named(name) => {
                        let mut message = format!("could not read secret {name}");
                        if let Some(help) = self.program.secret_help(name) {
                            message.push_str(". ");
                            message.push_str(&help);
                        }
                        missing.push(message);
                    }
                    spelter_core::SecretRef::Held(_) => {
                        missing.push(format!("could not read the secret for {name}"))
                    }
                },
            }
        }
        if missing.is_empty() {
            Ok(values)
        } else {
            Err(Error::invalid(missing.join("\n")))
        }
    }

    fn pin_secrets(&self, values: &BTreeMap<String, Hidden>) -> Result<BTreeMap<String, Sealed>> {
        values
            .iter()
            .map(|(name, value)| {
                let location = crate::seal::Location::Source(name);
                let pin = self.runtime.fingerprint(value.expose(), location, &[])?;
                Ok((name.clone(), Tree::Leaf(pin)))
            })
            .collect()
    }

    pub(crate) async fn repair_action(
        &self,
        identity: Identity<'_>,
        row: &Row,
        resource: &Resource,
        inputs: &Inputs<Veil>,
        observed: Drift,
        generations: &Generations,
    ) -> Result<Action> {
        let provider = self.provider_of(row, row.current().provider())?;
        let decision = self
            .settle(
                (identity, provider),
                row,
                (inputs, resource),
                Some(crate::drift::Checked {
                    drift: observed,
                    verdict: None,
                }),
                generations,
            )
            .await?;
        if decision.action == Action::Replace {
            return Err(Error::conflict(format!(
                "{} needs a replacement. Run deploy",
                row.id()
            )));
        }
        Ok(decision.action)
    }

    async fn settle(
        &self,
        (identity, provider): (Identity<'_>, &dyn Provider),
        row: &Row,
        (veiled, resource): (&Inputs<Veil>, &Resource),
        checked: Option<crate::drift::Checked>,
        generations: &Generations,
    ) -> Result<Settled> {
        let diff = diff(row.current().inputs(), veiled);
        let mut interrupted = row.status() == Status::Pending(Step::Update)
            || row.current().secret_inputs() != &resource.secret_inputs()
            || row.current().permission_text()
                != &crate::inspection::joined_in_permissions(resource);
        if diff.is_empty() && row.current().access().is_some() {
            let requested = crate::inspection::confirmed(provider, identity, row.current())?;
            interrupted |=
                !crate::inspection::same_statement(requested.as_ref(), row.current().access());
        }
        let attrs = row
            .current()
            .attrs()
            .ok_or_else(|| Error::invalid(format!("invalid archive row {:?}", row.id())))?;
        if provider.generates_secrets() && row.current().encrypted_attrs().is_none() {
            return Err(Error::invalid(format!(
                "{} is missing its encrypted attributes. Restore the complete stage from a trusted backup",
                row.id()
            )));
        }
        let before = known(&self.runtime.restore(identity, row.current())?);
        let observation = provider.observation();
        if observation != spelter_core::Observation::StateOnly
            && (checked.is_some()
                || interrupted
                || !diff.is_empty()
                || self.options.force
                || !provider.recreate_missing()
                || observation == spelter_core::Observation::Always)
        {
            let checked = match checked {
                Some(checked) => checked,
                None => {
                    self.current_drift((identity.stack, identity.stage), row, generations)
                        .await?
                }
            };
            match checked.drift {
                Drift::Missing | Drift::Replaced => {
                    let gone = (identity, provider);
                    return self
                        .remake(gone, row, (veiled, resource), &checked, generations, diff)
                        .await;
                }
                Drift::Unowned => {
                    return Err(Error::conflict(format!(
                        "something else holds its object now, so it is not updated. {}{}",
                        held_by(checked.verdict.as_ref()),
                        self.lost_advice(row, true)
                    )));
                }
                Drift::Unchanged => (),
                _ => interrupted = true,
            }
        }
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
                    adopting: false,
                    protected: resource.protect || row.protect(),
                    prior: Some(Prior {
                        inputs: row.current().inputs(),
                        attrs,
                    }),
                    inputs: veiled,
                    differences: &diff.differences,
                })
            })
            .await?;
        self.check_forecast(&planned.attrs)?;
        let mut diff = diff;
        diff.notes = planned.notes;
        diff.takes = planned.takes;
        Ok(if !diff.certain() && !interrupted {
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

    /// Plan a resource whose recorded object is gone, missing or replaced,
    /// from its declaration alone: nothing is planned against what is gone.
    /// A declaration at another address is made there, and the removal
    /// check decides what becomes of the old generation. At the same
    /// address the object is made again, over an occupant only as
    /// [`Engine::may_take`] allows; the caller's probe of the address then
    /// forecasts it as an adoption. While the declaration's address is not
    /// known, it is taken to be the recorded one.
    async fn remake(
        &self,
        (identity, provider): (Identity<'_>, &dyn Provider),
        row: &Row,
        (veiled, resource): (&Inputs<Veil>, &Resource),
        checked: &crate::drift::Checked,
        generations: &Generations,
        mut diff: Diff,
    ) -> Result<Settled> {
        let recorded = provider.physical_key(identity, &row.current().inputs().props)?;
        let declared = crate::seal::settled_inputs(veiled)
            .map(|inputs| provider.physical_key(identity, &inputs.props))
            .transpose()?;
        if declared.is_some_and(|key| key != recorded) {
            return Ok(Settled {
                action: Action::Replace,
                conditional: false,
                delete_first: false,
                attrs: Tree::Leaf(Opaque::Unknown),
                diff,
            });
        }
        if !provider.recreate_missing() {
            let protected = row.protect() || resource.protect;
            return Err(self.missing(identity.id, checked.drift, protected));
        }
        let occupant = checked
            .verdict
            .as_ref()
            .filter(|_| checked.drift == Drift::Replaced);
        let attrs = match occupant {
            Some(occupant) => {
                self.may_take(resource, occupant, generations)
                    .map_err(|error| error.context(OCCUPIED))?;
                Tree::Leaf(Opaque::Unknown)
            }
            None => {
                let forecast = self.foresee(identity, provider, veiled, false).await?;
                diff.notes = forecast.notes;
                diff.takes = forecast.takes;
                forecast.attrs
            }
        };
        Ok(Settled {
            action: Action::Create,
            conditional: false,
            delete_first: false,
            attrs,
            diff,
        })
    }

    fn check_forecast(&self, attrs: &Partial) -> Result<()> {
        let mut private = false;
        attrs.leaves(&mut |leaf| private |= matches!(leaf, Opaque::Secret(_)));
        if private {
            self.runtime.require_key()?;
        }
        Ok(())
    }

    async fn foresee(
        &self,
        identity: Identity<'_>,
        provider: &dyn Provider,
        inputs: &Inputs<Veil>,
        adopting: bool,
    ) -> Result<spelter_core::Planned> {
        let planned = self
            .patiently(identity.id, || {
                provider.plan(PlanRequest {
                    identity,
                    adopting,
                    protected: false,
                    prior: None,
                    inputs,
                    differences: &[],
                })
            })
            .await?;
        self.check_forecast(&planned.attrs)?;
        Ok(planned)
    }

    #[allow(clippy::too_many_arguments)]
    async fn target(
        &self,
        provider: &dyn Provider,
        candidate: Identity<'_>,
        resource: &Resource,
        props: &Sealed,
        row: Option<&Row>,
        delete_first: bool,
        generations: &Generations,
        forecast: Option<(&Inputs<Veil>, &[String])>,
    ) -> Result<Target> {
        let mut identity = candidate;
        let mut retiring = None;
        let mut recreating = false;
        let mut resumed = None;
        let mut attrs = None;
        if let Some(row) = row {
            let current = Identity {
                instance: row.current().instance(),
                naming_id: row.current().naming_id(),
                ..candidate
            };
            let same_mode = row.current().provider() == &resource.provider;
            let current_key = if same_mode {
                provider.physical_key(current, &row.current().inputs().props)?
            } else {
                String::new()
            };
            let mut resume = same_mode
                && interrupted(row)
                && provider.physical_key(current, props)? == current_key;
            let credential = resume && keeps_credentials(provider);
            if credential {
                if row.status() == Status::Pending(Step::Delete) && row.current().attrs().is_some()
                {
                    resume = false;
                } else {
                    let request = Observe {
                        identity: current,
                        props: &row.current().inputs().props,
                        attrs: None,
                    };
                    let found = self
                        .patiently(current.id, || provider.observe(request))
                        .await?;
                    let found = self.providers.judged(found, request, generations)?;
                    if let Some(issued) = found.as_ref().filter(|o| o.verdict == Verdict::Ours) {
                        if row.protect() {
                            let credential = issued.attrs.get("id").unwrap_or(&issued.attrs);
                            return Err(Error::conflict(format!(
                                "the provider found credential {credential} for this protected generator, but the stage has no record of its secret. If nothing uses it, revoke it at the provider and run cargo spelter deploy --stage {} again. If anything uses it, the stage record was lost or changed. Do not revoke it. Restore the stage from a trusted backup",
                                current.stage
                            )));
                        }
                        if resource.protect && row.status() == Status::Pending(Step::Create) {
                            return Err(Error::conflict(
                                "the first create did not finish. Deploy once without .protect() to finish it, then add protection",
                            ));
                        }
                        resume = false;
                    } else {
                        resumed = Some(found);
                    }
                }
                if !resume && candidate.instance == current.instance {
                    return Err(Error::conflict(
                        "the generator has already issued a credential. Plan again to retire it",
                    ));
                }
            }
            if same_mode && !interrupted(row) && candidate.instance == current.instance {
                if provider.physical_key(candidate, props)? != current_key {
                    return Err(Error::conflict(
                        "a missing resource changed its physical key. Review a replacement",
                    ));
                }
                recreating = true;
                attrs = row.current().attrs();
            } else if resume {
                identity = current;
                attrs = row.current().attrs();
                for old in row
                    .retired()
                    .iter()
                    .filter(|old| old.delete_first() && old.provider() == &resource.provider)
                {
                    let previous = Identity {
                        instance: old.instance(),
                        naming_id: old.naming_id(),
                        ..candidate
                    };
                    if provider.physical_key(previous, old.props())? == current_key {
                        if row.retain() || resource.on_removal.retains() {
                            let mut notes = Vec::new();
                            if let Some((inputs, _)) = forecast
                                && let Some(attrs) = old.attrs()
                            {
                                let prior = Inputs {
                                    props: old.props().clone(),
                                    ..Default::default()
                                };
                                let changes = diff(&prior, inputs);
                                if let Ok(planned) = provider
                                    .plan(PlanRequest {
                                        identity: previous,
                                        adopting: false,
                                        protected: row.protect() || resource.protect,
                                        prior: Some(Prior {
                                            inputs: &prior,
                                            attrs,
                                        }),
                                        inputs,
                                        differences: &changes.differences,
                                    })
                                    .await
                                {
                                    notes = planned.notes;
                                }
                            }
                            return Err(self.kept_replacement(candidate.id, &notes));
                        }
                        retiring = Some(Observe {
                            identity: previous,
                            props: old.props(),
                            attrs: old.attrs(),
                        });
                    }
                }
            } else {
                if resource.protect
                    && row.status() == Status::Pending(Step::Delete)
                    && keeps_credentials(provider)
                {
                    return Err(Error::conflict(format!(
                        "removal of this credential was interrupted. Finish the removal with cargo spelter deploy --stage {} while the resource is absent from the program, then declare it with protection",
                        current.stage
                    )));
                }
                if row.protect() || resource.protect {
                    return Err(self.protected("replace"));
                }
                let key = provider.physical_key(candidate, props)?;
                if same_mode && key == current_key {
                    if !(delete_first || credential && forecast.is_some()) {
                        return Err(Error::conflict(
                            "the replacement would overwrite its current physical object; choose a different name",
                        ));
                    }
                    if row.retain() || resource.on_removal.retains() {
                        return Err(self.kept_replacement(
                            candidate.id,
                            forecast.map_or(&[], |(_, notes)| notes),
                        ));
                    }
                    retiring = Some(Observe {
                        identity: current,
                        props: &row.current().inputs().props,
                        attrs: row.current().attrs(),
                    });
                }
                for old in row
                    .retired()
                    .iter()
                    .filter(|old| old.provider() == &resource.provider)
                {
                    let previous = Identity {
                        instance: old.instance(),
                        naming_id: old.naming_id(),
                        ..candidate
                    };
                    if provider.physical_key(previous, old.props())? == key {
                        if keeps_credentials(provider) {
                            return Err(Error::conflict(
                                "a retired credential still uses this address. Finish cleanup with the previous declaration or choose a different address and run cargo spelter plan",
                            ));
                        }
                        identity = previous;
                        attrs = old.attrs();
                        break;
                    }
                }
            }
        }
        let probe = retiring.unwrap_or(Observe {
            identity,
            props,
            attrs,
        });
        let observed = match resumed.filter(|_| retiring.is_none()) {
            Some(found) => found,
            None => {
                let found = self
                    .patiently(identity.id, || provider.observe(probe))
                    .await?;
                self.providers.judged(found, probe, generations)?
            }
        };
        let verdict = observed.as_ref().map(|found| &found.verdict);
        if recreating && verdict == Some(&Verdict::Ours) {
            return Err(Error::conflict("the missing object reappeared. Plan again"));
        }
        if let Some(found) = observed
            .as_ref()
            .filter(|found| !matches!(found.verdict, Verdict::Ours | Verdict::Made))
        {
            if retiring.is_some() {
                return Err(Error::conflict(
                    "the generation to delete no longer owns its target",
                ));
            }
            let taken = self.may_take(resource, &found.verdict, generations);
            if found.replaced {
                taken.map_err(|error| error.context(OCCUPIED))?;
            } else {
                taken?;
            }
        }
        Ok(Target {
            delete_first: retiring.is_some(),
            instance: identity.instance.to_owned(),
            found: observed.filter(|_| retiring.is_none()),
        })
    }

    fn may_take(
        &self,
        resource: &Resource,
        verdict: &Verdict,
        generations: &Generations,
    ) -> Result<()> {
        let adopt = resource.adopt.unwrap_or(self.options.adopt);
        match verdict {
            Verdict::Ours | Verdict::Made => Ok(()),
            Verdict::Generation(instance) => match generations.owners.get(instance) {
                Some(old) if old.id == resource.id => Err(Error::conflict(format!(
                    "it was deployed through {}, which reaches the same object as {}, which it is declared with now. A change of configuration replaces a resource, and a replacement cannot be the object it replaces. Declare it with {} again",
                    configuration(&old.config),
                    configuration(&resource.provider),
                    configuration(&old.config),
                ))),
                Some(old) if generations.declared.contains(&old.id) => {
                    Err(Error::conflict(format!(
                        "it is held by {}, which the program declares too: {} and {} claim the same physical object",
                        old.id, old.id, resource.id
                    )))
                }
                Some(old) => {
                    let advice = (self.options.advise)(&Advice::Rename {
                        id: resource.id.clone(),
                        old: old.id.clone(),
                    });
                    Err(Error::conflict(format!(
                        "it is held by {}, another resource of this stack and stage, and one object cannot belong to two. {advice}",
                        old.id
                    )))
                }
                None if self.options.adopt || resource.adopt == Some(true) => Ok(()),
                None => Err(self.kept_earlier()),
            },
            Verdict::Foreign if adopt => Ok(()),
            Verdict::Foreign if resource.adopt == Some(false) => Err(Error::conflict(
                "it already exists and adoption is disabled on this resource",
            )),
            Verdict::Foreign => Err(self.already_exists()),
            Verdict::Claimed(by) => Err(Error::conflict(format!(
                "it already exists and is held by {by}, and Spelter takes nothing from that holder, even when asked to adopt"
            ))),
        }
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

    /// Plan `document`, ask `approver`, then do what the plan shows. The
    /// stage is held for the whole of it, so no other deploy can run in
    /// between.
    pub async fn deploy(&self, document: &Document, approver: &dyn Approver) -> Result<Deployment> {
        self.check_key(document)?;
        let opening = |e| self.runtime.opening(e);
        let lock = self
            .state
            .lock(&document.stack, &document.stage)
            .await
            .map_err(opening)?;
        lock.run(async |writer| {
            let runtime = self
                .stage_runtime(&document.stack, &document.stage, None)
                .await
                .map_err(opening)?;
            let engine = self.scoped(&runtime);
            let plan = engine.plan_pinned(document, None).await?;
            engine.run_plan(writer, plan, approver).await
        })
        .await
    }

    /// Ask `approver` about `plan`, check again what it removes, then do
    /// what it shows, while the caller holds the stage.
    pub(crate) async fn run_plan(
        &self,
        writer: &dyn spelter_core::StateWriter,
        plan: Plan,
        approver: &dyn Approver,
    ) -> Result<Deployment> {
        if !approver.plan(&plan).await {
            return Err(Error::conflict(
                "the plan was not approved; nothing was changed",
            ));
        }
        let work = &plan.work;
        let rows = work.migration.as_ref().map_or(&work.rows, |m| &m.rows);
        let mut now = plan.changes.clone();
        self.check_removals(&work.document, rows, &mut now).await?;
        if let Some((change, _)) = plan.changes.iter().zip(&now).find(|(was, is)| was != is) {
            return Err(replaced_since_planned(&change.id));
        }
        self.execute(writer, plan, approver, &Default::default())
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
        let destroying = Engine {
            options: Options {
                destroying: true,
                ..self.options.clone()
            },
            ..*self
        };
        destroying
            .deploy(&Document::empty(stack, stage), approver)
            .await
    }
}

fn configuration(config: &spelter_core::ProviderConfig) -> String {
    let local = if config.local { "local " } else { "" };
    match &config.name {
        Some(name) => format!("the {local}provider configuration {name:?}"),
        None => format!("the default {local}provider configuration"),
    }
}

/// Why a removal stops when what it would delete was replaced after the
/// plan that shows the deletion was made.
pub(crate) fn replaced_since_planned(id: &str) -> Error {
    Error::conflict(format!(
        "{id}: its recorded object was replaced after the plan was made. Plan again"
    ))
}
