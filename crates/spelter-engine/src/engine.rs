//! The engine: compare what a document declares with what state records,
//! say what will change, then make the cloud match.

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
    Data, Document, Effect, Error, ErrorKind, Hidden, Holder, Identity, Inputs, Observe, Observed,
    Opaque, Partial, PlanRequest, Prior, Program, Provider, Resource, Result, ResultExt, Row,
    Sealed, StateStore, Status, Step, Tree,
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
#[derive(Clone)]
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
            // A checkpoint atomically replaces the whole stage. Drain in-flight
            // writes first, then hold new ones until the checkpoint finishes.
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

/// A physical object admitted for creation, recovery or replacement.
struct Target {
    delete_first: bool,
    instance: String,
    observed: Option<Observed>,
}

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

/// Only settle a change against a generation that this provider can update.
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

    /// A protected resource cannot be deleted or replaced.
    pub(crate) fn protected(&self, action: &str) -> Error {
        let advice = (self.options.advise)(&Advice::Unprotect);
        Error::conflict(format!("{}. {advice}", crate::plan::protected(action)))
    }

    /// An object this stack did not create is in the way.
    fn already_exists(&self) -> Error {
        let advice = (self.options.advise)(&Advice::Adopt { kept: false });
        Error::conflict(format!(
            "it already exists and has no ownership record in this state; {advice}"
        ))
    }

    /// An object this stack and stage let go earlier is in the way.
    fn kept_earlier(&self) -> Error {
        let advice = (self.options.advise)(&Advice::Adopt { kept: true });
        Error::conflict(format!(
            "it already exists: it was kept by an earlier deploy or destroy of this stack and stage; {advice}"
        ))
    }

    /// A generation of `row` that the deploy was to delete is no longer
    /// its resource's: something else holds the object now. `removed`
    /// says the deploy removes the resource, not one generation of it for
    /// a replacement.
    ///
    /// Giving the object back always works. Forgetting the resource is
    /// offered only where it leaves nothing else of it behind: the
    /// resource is going, and this generation is all it has.
    pub(crate) fn lost(&self, row: &Row, removed: bool) -> Error {
        let id = row.id();
        let advice = self.lost_advice(row, removed);
        Error::conflict(format!(
            "{id} no longer owns its object: something else holds it now, so it is not deleted. {advice}"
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

/// The generations of a stage, by instance: which resource each belongs
/// to, through which provider configuration, and which resources the
/// program declares.
pub(crate) struct Generations {
    owners: BTreeMap<String, (String, spelter_core::ProviderConfig)>,
    declared: std::collections::BTreeSet<String>,
}

pub(crate) fn generations<'a>(
    rows: impl IntoIterator<Item = &'a Row>,
    document: &Document,
) -> Generations {
    let mut owners = BTreeMap::new();
    for row in rows {
        let current = std::iter::once((row.current().instance(), row.current().provider()));
        let retired = row
            .retired()
            .iter()
            .map(|old| (old.instance(), old.provider()));
        for (instance, config) in current.chain(retired) {
            owners.insert(instance.to_owned(), (row.id().to_owned(), config.clone()));
        }
    }
    let declared = document.resources.iter().map(|r| r.id.clone()).collect();
    Generations { owners, declared }
}

// A unit action returns JSON null. Wrap results so the serialized row
// distinguishes success with no value from an unconfirmed attempt.
fn action_result(row: &Row) -> Result<&Value> {
    row.current()
        .attrs()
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

    /// The provider of a resource that is only in state.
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
        self.providers.recover(&rows)?;
        self.check_records(&rows, stage)?;
        let kinds = self
            .options
            .selection
            .as_ref()
            .map(|s| s.kinds(self.providers));
        for row in rows.values() {
            if kinds.as_ref().is_some_and(|k| !k.contains(row.kind())) {
                continue;
            }
            let current = row.current();
            let configurations = std::iter::once((current.provider(), current.destination()))
                .chain(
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
        }
        Ok((rows, outputs))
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

    // Source fingerprints also cover credentials used only in outputs or
    // inside expressions. Re-check the whole set before the first write.
    fn pin_secrets(
        &self,
        values: &BTreeMap<String, Hidden>,
        expected: Option<&BTreeMap<String, Sealed>>,
    ) -> Result<BTreeMap<String, Sealed>> {
        let mut pins = BTreeMap::new();
        for (name, value) in values {
            let location = crate::seal::Location::Source(name);
            let pin = Tree::Leaf(self.runtime.fingerprint(value.expose(), location, &[])?);
            if expected.is_some_and(|p| p.get(name) != Some(&pin)) {
                return Err(Error::conflict(format!(
                    "secret {name} has changed since review. Plan again"
                )));
            }
            pins.insert(name.clone(), pin);
        }
        if expected.is_some_and(|p| p.len() != pins.len()) {
            return Err(Error::conflict("the reviewed secret sources changed"));
        }
        Ok(pins)
    }

    /// Reuse normal planning for an observed drift and for late rewiring.
    /// A repair is never authority to replace an object.
    pub(crate) async fn repair_action(
        &self,
        identity: Identity<'_>,
        row: &Row,
        resource: &Resource,
        inputs: &Inputs<Veil>,
        observed: Drift,
    ) -> Result<Action> {
        let provider = self.provider_of(row, row.current().provider())?;
        let decision = self
            .settle(identity, provider, row, inputs, resource, Some(observed))
            .await?;
        if decision.action == Action::Replace {
            return Err(Error::conflict(format!(
                "{} needs a replacement. Run deploy",
                row.id()
            )));
        }
        Ok(decision.action)
    }

    /// What new inputs do to a resource that is live or half updated.
    async fn settle(
        &self,
        identity: Identity<'_>,
        provider: &dyn Provider,
        row: &Row,
        veiled: &Inputs<Veil>,
        resource: &Resource,
        checked: Option<Drift>,
    ) -> Result<Settled> {
        let diff = diff(row.current().inputs(), veiled);
        // Two credentials can happen to have identical material today.
        // Switching the named source still changes the authorization.
        let mut interrupted = row.status() == Status::Pending(Step::Update)
            || row.current().secret_inputs() != &resource.secret_inputs()
            || row.current().permission_text()
                != &crate::inspection::joined_in_permissions(resource);
        // Provider updates can expand implicit rights even with identical
        // authored inputs. Such a change must go through review and apply.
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
        // A regular deploy may skip reads. A requested refresh compares the
        // live object with its recorded attributes before deciding to skip it.
        // Private outputs do not preclude observing public ownership.
        let mut absent = false;
        let observation = provider.observation();
        if observation != spelter_core::Observation::StateOnly
            && (checked.is_some()
                || interrupted
                || !diff.is_empty()
                || self.options.force
                || !provider.recreate_missing()
                || observation == spelter_core::Observation::Always)
        {
            let drift = match checked {
                Some(drift) => drift,
                None => {
                    self.current_drift(identity.stack, identity.stage, row)
                        .await?
                }
            };
            match drift {
                Drift::Missing if !provider.recreate_missing() => {
                    return Err(missing(identity.id));
                }
                Drift::Missing => {
                    absent = true;
                    interrupted = true;
                }
                Drift::Unowned => {
                    return Err(Error::conflict(format!(
                        "something else holds its object now, so it is not updated. {}",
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
        // A missing object requires create authority. Its former attributes
        // (UID, URL, etc.) cannot be used to forecast this attempt. Still let
        // the provider request a replacement for a change of identity.
        if absent && !matches!(planned.effect, Effect::Replace { .. }) {
            let forecast = self.foresee(identity, provider, veiled, false).await?;
            diff.notes = forecast.notes;
            diff.takes = forecast.takes;
            return Ok(Settled {
                action: Action::Create,
                conditional: false,
                delete_first: false,
                attrs: forecast.attrs,
                diff,
            });
        }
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

    // A provider can return a private value even if it omitted the capability
    // declaration. Inspect the forecast before it can be merged with unknowns.
    fn check_forecast(&self, attrs: &Partial) -> Result<()> {
        let mut private = false;
        attrs.leaves(&mut |leaf| private |= matches!(leaf, Opaque::Secret(_)));
        if private {
            self.runtime.require_key()?;
        }
        Ok(())
    }

    /// What a provider foresees for an instance that does not exist yet,
    /// or that it takes over when `adopting`: its attributes, and what the
    /// service deletes because of the write.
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

    /// Select the physical generation *before* recording intent or deleting
    /// anything. The requested address can belong to a retired generation
    /// when a previous replacement failed, even after its create succeeded.
    /// `generations` are the stage's, by instance, to tell who holds an
    /// object that another generation wrote.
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
        // The retiring generation can own the very address we are about
        // to use. Its credentials of ownership are not the candidate's.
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
                    let found = self
                        .patiently(current.id, || {
                            provider.observe(Observe {
                                identity: current,
                                props: &row.current().inputs().props,
                                attrs: None,
                            })
                        })
                        .await?;
                    if let Some(issued) = found.as_ref().filter(|o| o.is_ours()) {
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
                        // Resuming is held to the rule a fresh replacement
                        // meets below. Retention may have been turned on
                        // since the crash, and the old object is still there.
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
                self.patiently(identity.id, || provider.observe(probe))
                    .await?
            }
        };
        if recreating && observed.as_ref().is_some_and(|found| found.is_ours()) {
            return Err(Error::conflict("the missing object reappeared. Plan again"));
        }
        if let Some(found) = observed.as_ref().filter(|found| !found.is_ours()) {
            if retiring.is_some() {
                return Err(Error::conflict(
                    "the generation to delete no longer owns its target",
                ));
            }
            let taken = self.may_take(resource, &found.holder, generations);
            if recreating {
                taken.map_err(|error| {
                    error.context("its recorded object is gone and another is in its place")
                })?;
            } else {
                taken?;
            }
        }
        Ok(Target {
            delete_first: retiring.is_some(),
            instance: identity.instance.to_owned(),
            // Observations of the old generation expire on deletion. A
            // different replacement address can still require adoption.
            observed: observed.filter(|_| retiring.is_none()),
        })
    }

    /// Whether a plan may take an object that `holder` holds for
    /// `resource`, decided from the stage's generations. Every refusal
    /// happens while planning, before anything is written, and again
    /// before a create or a replacement.
    fn may_take(
        &self,
        resource: &Resource,
        holder: &Holder,
        generations: &Generations,
    ) -> Result<()> {
        let adopt = resource.adopt.unwrap_or(self.options.adopt);
        match holder {
            Holder::Ours => Ok(()),
            // Another resource of this stage holds it: taking it would
            // leave that resource managing an object it no longer has.
            Holder::Generation(instance) => match generations.owners.get(instance) {
                // The planner resumes or replaces a generation of the same
                // resource and configuration by its address, so this is one
                // deployed through another configuration that reaches the
                // same object. A change of configuration replaces the
                // resource, and the replacement would be what it replaces.
                Some((old, config)) if *old == resource.id => Err(Error::conflict(format!(
                    "it was deployed through {}, which reaches the same object as {}, which it is declared with now. A change of configuration replaces a resource, and a replacement cannot be the object it replaces. Declare it with {} again",
                    configuration(config),
                    configuration(&resource.provider),
                    configuration(config),
                ))),
                Some((old, _)) if generations.declared.contains(old) => {
                    Err(Error::conflict(format!(
                        "it is held by {old}, which the program declares too: {old} and {} claim the same physical object",
                        resource.id
                    )))
                }
                Some((old, _)) => {
                    let advice = (self.options.advise)(&Advice::Rename {
                        id: resource.id.clone(),
                        old: old.clone(),
                    });
                    Err(Error::conflict(format!(
                        "it is held by {old}, another resource of this stack and stage, and one object cannot belong to two. {advice}"
                    )))
                }
                // No generation of the stage has it: an earlier deploy or
                // destroy let it go. It is taken back as anything else is,
                // with adoption, even where the resource disables adoption
                // of what this stack did not write.
                None if self.options.adopt || resource.adopt == Some(true) => Ok(()),
                None => Err(self.kept_earlier()),
            },
            Holder::Foreign if adopt => Ok(()),
            Holder::Foreign if resource.adopt == Some(false) => Err(Error::conflict(
                "it already exists and adoption is disabled on this resource",
            )),
            Holder::Foreign => Err(self.already_exists()),
            Holder::Claimed(by) => Err(Error::conflict(format!(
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
            if !approver.plan(&plan).await {
                return Err(Error::conflict(
                    "the plan was not approved; nothing was changed",
                ));
            }
            engine.execute(writer, plan, approver, None).await
        })
        .await
    }

    /// Do what `plan` shows. Fails without changing anything if state or a
    /// known physical target has changed since the plan was made.
    pub async fn apply(&self, plan: Plan, approver: &dyn Approver) -> Result<Deployment> {
        let lock = self.state.lock(&plan.stack, &plan.stage).await?;
        lock.run(async |writer| {
            self.check_targets(&plan.work.document)?;
            let runtime = self
                .stage_runtime(&plan.stack, &plan.stage, Some(&plan.work.key))
                .await?;
            if runtime.installing != plan.work.installing {
                return Err(Error::conflict(
                    "the stage key changed since planning. Plan again",
                ));
            }
            let engine = self.scoped(&runtime);
            let (rows, outputs) = engine.read_stage(&plan.stack, &plan.stage).await?;
            if rows != plan.work.rows
                || outputs != plan.work.outputs
                || crate::imports::read(&plan.work.document, self.state).await? != plan.work.imports
            {
                return Err(Error::conflict(
                    "state has changed since this plan was made; plan again",
                ));
            }
            engine.execute(writer, plan, approver, None).await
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

/// A provider configuration in words: `provider configuration "east"`.
fn configuration(config: &spelter_core::ProviderConfig) -> String {
    let local = if config.local { "local " } else { "" };
    match &config.name {
        Some(name) => format!("the {local}provider configuration {name:?}"),
        None => format!("the default {local}provider configuration"),
    }
}

pub(crate) fn missing(id: &str) -> Error {
    Error::conflict(format!(
        "{id} disappeared. Restore the original object or rotate to a new name before deploying"
    ))
}
