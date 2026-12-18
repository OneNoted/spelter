//! A saved plan is a closed document plus bounds on provider calls. State is
//! still observed under the original lock. No serialized closure or old plan
//! object is executed. Native providers and their target projections are trusted.
use std::{cell::RefCell, collections::BTreeMap, io::Read};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spelter_core::{
    Document, Error, Identity, Inputs, Provider, ProviderConfig, Result, Retired, Row, Seal, Sealed,
};

use super::{Action, ApprovePlanned, Change, Deployment, Engine, Plan, naming_id};
use crate::{
    Disposition, Permissions,
    inspection::{self, AccessReport, Details, Graph, Sources},
};

const FORMAT: &str = "spelter.approval.v1";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn fingerprint<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    let mut json = serde_json::to_value(value)?;
    json.sort_all_objects();
    Ok(hex(ring::digest::digest(
        &ring::digest::SHA256,
        &serde_json::to_vec(&json)?,
    )
    .as_ref()))
}

fn executable() -> Result<String> {
    #[cfg(target_os = "linux")]
    let path = "/proc/self/exe";
    #[cfg(not(target_os = "linux"))]
    let path = std::env::current_exe()?;
    let mut file = std::fs::File::open(path)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex(hash.finish().as_ref()))
}

/// The complete identity of a provider operation as checked at dispatch.
/// The inputs commitment includes permission statements and private seals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizedEffect {
    pub stack: String,
    pub stage: String,
    pub id: String,
    pub kind: String,
    pub action: Action,
    #[serde(flatten)]
    pub provider: ProviderConfig,
    pub version: u32,
    pub destination: Option<String>,
    pub target: String,
    pub instance: String,
    pub inputs: String,
    pub permissions: String,
    pub delete_first: bool,
}

/// The field whose permission statements hold a private value that an
/// approval cannot record, if one does.
///
/// A secret named by its source, such as the text of a Worker's secret
/// binding, is not such a value: the approval records where it flows and a
/// salted fingerprint, as it does for a named secret in props or wiring,
/// and the apply reads it again and refuses a changed value. Anything else
/// that is hidden, a value the program holds or a private attribute of
/// another resource, cannot be shown to whoever approves, so it is refused.
fn private_permission(resource: &spelter_core::Resource, inputs: &Inputs<Seal>) -> Option<String> {
    use spelter_core::{Hole, SecretRef, Tree};
    // Every pointer into a permission statement and whether each source
    // that flows there is a named secret.
    let mut named_only: BTreeMap<String, bool> = BTreeMap::new();
    resource
        .inputs
        .to_tree()
        .visit_sources(|source, pointer, _| {
            let named = matches!(source, Hole::Secret(SecretRef::Named(_)));
            let entry = named_only.entry(pointer.to_owned()).or_insert(true);
            *entry &= named;
        });
    fn hidden(tree: &Tree<Seal>, pointer: &str, found: &mut Vec<String>) {
        match tree {
            Tree::Map(map) => {
                for (key, child) in map {
                    let key = key.replace('~', "~0").replace('/', "~1");
                    hidden(child, &format!("{pointer}/{key}"), found);
                }
            }
            Tree::List(items) => {
                for (index, child) in items.iter().enumerate() {
                    hidden(child, &format!("{pointer}/{index}"), found);
                }
            }
            Tree::Leaf(_) => found.push(pointer.to_owned()),
            _ => {}
        }
    }
    for (field, given) in &inputs.given {
        let mut found = Vec::new();
        let escaped = field.replace('~', "~0").replace('/', "~1");
        hidden(&given.allow, &format!("/given/{escaped}/allow"), &mut found);
        if found
            .iter()
            .any(|pointer| named_only.get(pointer) != Some(&true))
        {
            return Some(field.clone());
        }
    }
    None
}

impl AuthorizedEffect {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn write(
        provider: &dyn Provider,
        destination: Option<String>,
        identity: Identity<'_>,
        resource: &spelter_core::Resource,
        action: Action,
        inputs: &Inputs<Seal>,
        delete_first: bool,
    ) -> Result<(Self, spelter_core::Description)> {
        let target = provider.physical_key(identity, &inputs.props)?;
        let description = inspection::inspect(provider, inputs, &target, destination.as_deref());
        if let Some(field) = private_permission(resource, inputs) {
            return Err(Error::invalid(format!(
                "{} has private permission statements in {field}. Only public permissions and named secrets can be approved",
                resource.id
            )));
        }
        let permissions = AccessReport::new(resource, inputs, &description);
        Ok((
            Self {
                stack: identity.stack.into(),
                stage: identity.stage.into(),
                id: identity.id.into(),
                kind: resource.kind.clone(),
                action,
                provider: resource.provider.clone(),
                version: provider.version(),
                destination,
                target,
                instance: identity.instance.into(),
                inputs: fingerprint(inputs)?,
                permissions: fingerprint(&permissions)?,
                delete_first,
            },
            description,
        ))
    }

    pub(super) fn delete(
        provider: &dyn Provider,
        destination: Option<String>,
        identity: Identity<'_>,
        kind: &str,
        old: &Retired,
        delete_first: bool,
    ) -> Result<Self> {
        Ok(Self {
            stack: identity.stack.into(),
            stage: identity.stage.into(),
            id: identity.id.into(),
            kind: kind.into(),
            action: Action::Delete,
            provider: old.provider().clone(),
            version: provider.version(),
            destination,
            target: provider.physical_key(identity, old.props())?,
            instance: old.instance().to_owned(),
            inputs: fingerprint(&(old.props(), &old.attrs()))?,
            permissions: fingerprint(&())?,
            delete_first,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    effect: AuthorizedEffect,
    description: spelter_core::Description,
    inputs: Inputs<Seal>,
}

/// A closed, integrity-checked authorization. The digest must be obtained
/// through a trusted channel, separate from the file being applied.
#[derive(Clone, Debug, Serialize)]
pub struct SavedPlan {
    sha256: String,
    review: Review,
}

/// The digest binds the entire row. Keep its public removal policy beside
/// it so offline review can independently reconstruct lifecycle changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    digest: String,
    protect: bool,
    on_removal: spelter_core::OnRemoval,
}

impl Baseline {
    fn of(row: &Row) -> Result<Self> {
        Ok(Self {
            digest: fingerprint(row)?,
            protect: row.protect(),
            on_removal: row.on_removal(),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    format: String,
    executable: String,
    state: String,
    document: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selection: Option<crate::Selection>,
    /// The review destroys the stage, rather than deploy a program that
    /// declares nothing: its refusals say what to do before a destroy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    destroy: bool,
    sources: Sources,
    base: BTreeMap<String, Baseline>,
    imports: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<spelter_core::WrappedKey>,
    secrets: BTreeMap<String, Sealed>,
    resources: BTreeMap<String, Pin>,
    cleanup: Vec<AuthorizedEffect>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reseal_outputs: Vec<String>,
    changes: Vec<Change>,
}

/// Successful logical provider operations observed in this invocation.
/// A receipt can be checked against the approved plan without credentials.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub approval: String,
    /// Writes still confirmed by this approval's durable resource rows.
    /// Deleted rows and effects with lost acknowledgements are absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous: Vec<AuthorizedEffect>,
    pub requested: Vec<AuthorizedEffect>,
    pub effects: Vec<AuthorizedEffect>,
}

impl Review {
    fn effects(&self) -> Vec<AuthorizedEffect> {
        self.resources
            .values()
            .filter(|pin| !matches!(pin.effect.action, Action::Read | Action::Noop))
            .map(|pin| pin.effect.clone())
            .chain(self.cleanup.iter().cloned())
            .collect()
    }
}

fn stamp(approval: &str, row: &Row, confirmed: bool) -> Result<String> {
    let row = spelter_core::step(
        Some(row),
        spelter_core::Transition::Checkpoint { approval: None },
    )?
    .unwrap();
    fingerprint(&(approval, row, confirmed))
}

impl SavedPlan {
    /// Applying this approval preserves unselected resources and stack outputs.
    pub fn is_partial(&self) -> bool {
        self.review.selection.is_some()
    }

    pub fn digest(&self) -> &str {
        &self.sha256
    }
    pub fn document(&self) -> Result<Document> {
        Document::read(&self.review.document)
    }
    /// The concrete graph as reviewed, including source coordinates from
    /// declaration time. Reading this requires no providers or credentials.
    pub fn graph(&self) -> Result<Graph> {
        Graph::assemble(&self.document()?, &self.review.sources, true, |r| {
            let pin = &self.review.resources[&r.id];
            Details {
                version: Some(pin.effect.version),
                target: Some(pin.effect.target.clone()),
                destination: pin.effect.destination.clone(),
                description: pin.description.clone(),
                access: AccessReport::new(r, &pin.inputs, &pin.description),
            }
        })
    }

    pub fn permissions(&self) -> Result<Permissions> {
        Ok(self.graph()?.permissions())
    }

    /// Display exactly what was approved without consulting the live stage.
    pub fn render(&self, color: bool) -> String {
        self.render_with(color, crate::Advice::plain)
    }

    /// [`SavedPlan::render`], with what to do in the words of `advise`.
    pub fn render_with(&self, color: bool, advise: fn(&crate::Advice) -> String) -> String {
        crate::plan::render_changes(
            &self.review.changes,
            &self.review.reseal_outputs,
            color,
            self.is_partial(),
            advise,
        )
    }

    pub fn changes(&self) -> &[Change] {
        &self.review.changes
    }
    pub fn effects(&self) -> Vec<AuthorizedEffect> {
        self.review.effects()
    }
    pub fn state(&self) -> &str {
        &self.review.state
    }
    pub(crate) fn instance(&self, id: &str) -> Option<&str> {
        self.review
            .resources
            .get(id)
            .map(|p| p.effect.instance.as_str())
    }
    pub(super) fn delete_first(&self, id: &str, instance: &str) -> bool {
        self.review
            .resources
            .get(id)
            .is_some_and(|pin| pin.effect.instance == instance && pin.effect.delete_first)
    }

    pub(super) fn secret_pins(&self) -> &BTreeMap<String, Sealed> {
        &self.review.secrets
    }

    pub(super) fn inputs(&self, id: &str) -> Option<&Inputs<Seal>> {
        self.review.resources.get(id).map(|p| &p.inputs)
    }

    pub fn expect(&self, digest: &str) -> Result<()> {
        if self.digest() == digest {
            Ok(())
        } else {
            Err(Error::conflict(
                "the saved plan does not match the reviewed SHA-256 digest",
            ))
        }
    }

    /// Validate the effects reported by an apply, without re-reading state.
    pub fn verify_receipt(&self, receipt: &Receipt) -> Result<()> {
        self.expect(&receipt.approval)?;
        check_resume(&self.effects(), &receipt.previous, &receipt.requested)?;
        subset(&receipt.requested, &receipt.effects)?;
        if receipt.effects.len() != receipt.requested.len() {
            return Err(Error::invalid(
                "receipt omitted an operation from the locked plan",
            ));
        }
        Ok(())
    }

    fn check_base(&self, rows: &BTreeMap<String, Row>) -> Result<Vec<AuthorizedEffect>> {
        let mut previous = Vec::new();
        for (id, row) in rows {
            if row.approval().is_some() && row.approval() == Some(&stamp(self.digest(), row, true)?)
            {
                let pin = self
                    .review
                    .resources
                    .get(id)
                    .ok_or_else(|| Error::invalid("unexpected completed resource"))?;
                previous.push(pin.effect.clone());
                continue;
            }
            if self.review.base.get(id) != Some(&Baseline::of(row)?)
                && row.approval() != Some(&stamp(self.digest(), row, false)?)
            {
                return Err(Error::conflict(format!(
                    "state changed outside the approved apply at {id}. Plan again"
                )));
            }
        }
        for id in self.review.base.keys().filter(|id| !rows.contains_key(*id)) {
            // A completed deletion or move has no original row left to stamp.
            if !self.review.changes.iter().any(|change| {
                (change.id == *id && matches!(change.action, Action::Delete | Action::Forget))
                    || (change.renamed_from.as_ref() == Some(id) && rows.contains_key(&change.id))
            }) {
                return Err(Error::conflict(format!(
                    "base state is missing {id}. Plan again"
                )));
            }
        }
        Ok(previous)
    }
}

fn check_resume(
    approved: &[AuthorizedEffect],
    previous: &[AuthorizedEffect],
    requested: &[AuthorizedEffect],
) -> Result<()> {
    if let Some(done) = previous.iter().find(|e| requested.contains(e)) {
        return Err(Error::conflict(format!(
            "{} already completed under this approval. Plan again to repair drift",
            done.id
        )));
    }
    subset(approved, &[previous, requested].concat())
}

fn subset(approved: &[AuthorizedEffect], requested: &[AuthorizedEffect]) -> Result<()> {
    for operations in [approved, requested] {
        for (i, e) in operations.iter().enumerate() {
            if operations[..i].contains(e)
                || e.target.is_empty()
                || e.instance.is_empty()
                || e.inputs.is_empty()
                || e.permissions.is_empty()
                || !matches!(
                    e.action,
                    Action::Create | Action::Update | Action::Replace | Action::Delete
                )
            {
                return Err(Error::invalid(format!(
                    "invalid or repeated effect for {}",
                    e.id
                )));
            }
        }
    }
    for effect in requested {
        if !approved.contains(effect) {
            return Err(Error::conflict(format!(
                "{} {:?} is outside the approved effects. Plan again",
                effect.id, effect.action
            )));
        }
    }
    Ok(())
}

impl Engine<'_> {
    // The low-level Engine entry points and the typed SDK must check the
    // same live targets, regardless of the caller's ordinary plan options.
    fn reviewing(&self) -> Self {
        let mut engine = self.clone();
        engine.options.force = true;
        engine
    }

    async fn review(&self, plan: &Plan) -> Result<Review> {
        let work = &plan.work;
        let document = &work.document;
        document.check_closed()?;
        let rows = work.migration.as_ref().map_or(&work.rows, |m| &m.rows);
        let mut resources = BTreeMap::new();
        let mut cleanup = Vec::new();
        for ((resource, decision), change) in document
            .resources
            .iter()
            .zip(&work.decided)
            .zip(&plan.changes)
        {
            let Some(inputs) = decision.expect.as_ref().filter(|_| !change.conditional) else {
                return Err(Error::invalid(format!(
                    "{} has unresolved inputs. Deploy prerequisites or forecast those outputs before saving",
                    resource.id
                )));
            };
            if change.action == Action::Adopt || change.adopting {
                return Err(Error::invalid(format!(
                    "{} needs explicit ownership transfer before saving a plan",
                    resource.id
                )));
            }
            let identity = Identity {
                stack: &plan.stack,
                stage: &plan.stage,
                id: &resource.id,
                instance: &decision.instance,
                naming_id: naming_id(rows.get(&resource.id), &decision.instance),
            };
            let provider = self.provider(&resource.kind, &resource.provider)?;
            let destination = work.claims.destination(&resource.kind, &resource.provider);
            let (effect, description) = AuthorizedEffect::write(
                provider,
                destination,
                identity,
                resource,
                change.action,
                inputs,
                decision.delete_first,
            )?;
            if !description.unpinned.is_empty() && !resource.lookup {
                return Err(Error::invalid(format!(
                    "{} needs pinned artifact digests for a saved plan ({})",
                    resource.id,
                    description.unpinned.join(", ")
                )));
            }
            if effect.target.is_empty() || effect.target == effect.instance {
                return Err(Error::invalid(format!(
                    "{} needs a provider physical_key for saved plans",
                    resource.id
                )));
            }
            resources.insert(
                resource.id.clone(),
                Pin {
                    effect,
                    description,
                    inputs: inputs.clone(),
                },
            );
        }
        for change in &plan.changes {
            for removal in &change.removals {
                if removal.disposition == Disposition::Retain {
                    continue;
                }
                let row = &rows[&change.id];
                let first = removal.disposition == Disposition::BeforeReplacement;
                let old = removal.generation(row)?;
                // Ordinary cleanup can abandon an unconfirmed attempt.
                // A saved delete always authorizes an actual provider call.
                if old.attrs().is_none() {
                    let removed = change.action == Action::Delete;
                    self.check_removal(document, row, &old, removed).await?;
                }
                let identity = Identity {
                    stack: &plan.stack,
                    stage: &plan.stage,
                    id: row.id(),
                    instance: old.instance(),
                    naming_id: old.naming_id(),
                };
                let provider = self.provider_of(row, old.provider())?;
                let dest = work.claims.destination(row.kind(), old.provider());
                let op =
                    AuthorizedEffect::delete(provider, dest, identity, row.kind(), &old, first)?;
                if op.target.is_empty() || op.target == op.instance {
                    return Err(Error::invalid(format!(
                        "{} has no physical key for reviewed deletion",
                        row.id()
                    )));
                }
                cleanup.push(op);
            }
        }
        let base = work
            .rows
            .iter()
            .map(|(id, row)| Ok((id.clone(), Baseline::of(row)?)))
            .collect::<Result<_>>()?;
        Ok(Review {
            format: FORMAT.into(),
            state: self.state.address()?,
            executable: executable()?,
            document: document.write(),
            selection: plan.selection.clone(),
            destroy: self.options.destroying,
            sources: Sources::new(),
            base,
            imports: fingerprint(&work.imports.iter().collect::<Vec<_>>())?,
            key: work.key.clone(),
            secrets: work.secret_pins.clone(),
            resources,
            cleanup,
            reseal_outputs: plan.reseal_outputs.clone(),
            changes: plan.changes.clone(),
        })
    }

    /// Build a durable authorization for only fully determined effects.
    pub async fn save(&self, document: &Document) -> Result<(Plan, SavedPlan)> {
        self.save_with_sources(document, Sources::new()).await
    }

    /// Save a review with optional source locations for inspection.
    pub async fn save_with_sources(
        &self,
        document: &Document,
        sources: Sources,
    ) -> Result<(Plan, SavedPlan)> {
        document.check_closed()?;
        let engine = self.reviewing();
        let plan = engine.plan(document).await?;
        let mut review = engine.review(&plan).await?;
        review.sources = sources;
        let saved = SavedPlan {
            sha256: fingerprint(&review)?,
            review,
        };
        // Make sure this exact file will survive a serde round trip.
        SavedPlan::read(serde_json::to_value(&saved)?)?;
        Ok((plan, saved))
    }

    /// Replan inside the stage lock. A retry can finish outstanding work,
    /// but changing inputs, a destination or the executable needs new review.
    pub async fn apply_saved(
        &self,
        saved: &SavedPlan,
        expected: &str,
        proof: bool,
    ) -> Result<(Deployment, Receipt)> {
        saved.expect(expected)?;
        let document = saved.document()?;
        document.check_closed()?;
        if self.state.address()? != saved.state() || executable()? != saved.review.executable {
            return Err(Error::conflict(
                "the state backend or provider executable changed since review",
            ));
        }
        let lock = self.state.lock(&document.stack, &document.stage).await?;
        lock.run(async |writer| {
            let runtime = self
                .stage_runtime(&document.stack, &document.stage, Some(&saved.review.key))
                .await?;
            let mut engine = self.scoped(&runtime).reviewing();
            engine.options.selection = saved.review.selection.clone();
            engine.options.destroying = saved.review.destroy;
            let plan = engine.plan_pinned(&document, Some(saved)).await?;
            let previous = saved.check_base(&plan.work.rows)?;
            let candidate = engine.review(&plan).await?;
            let guard = saved.authorize(&candidate, previous, proof, self.options.advise)?;
            engine
                .gone_already(&saved.review.changes, &candidate.changes)
                .await?;
            let deployed = engine
                .execute(writer, plan, &ApprovePlanned, Some(&guard))
                .await?;
            let receipt = Receipt {
                approval: saved.sha256.clone(),
                previous: guard.previous,
                requested: guard.allowed,
                effects: guard.completed.into_inner(),
            };
            saved.verify_receipt(&receipt)?;
            if proof {
                prove(
                    saved.digest(),
                    &receipt.approval,
                    &receipt.requested,
                    &[],
                    &receipt.effects,
                    true,
                    self.options.advise,
                )
                .map_err(|e| e.context("deployment finished but receipt verification failed"))?;
            }
            Ok((deployed, receipt))
        })
        .await
    }
}

impl Engine<'_> {
    /// Refuse a saved plan whose review named an object going that applying
    /// it no longer takes, unless that object is gone already: a plan may
    /// take less than its review showed only because something went first.
    async fn gone_already(&self, saved: &[Change], candidate: &[Change]) -> Result<()> {
        use crate::plan::{Gone, Line};
        for old in saved {
            let Some(new) = candidate.iter().find(|change| change.id == old.id) else {
                continue;
            };
            let mut left: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for line in &old.lines {
                if let Line::Goes {
                    generation,
                    what: Gone::Object(object),
                } = line
                    && !new.lines.contains(line)
                {
                    left.entry(generation.clone())
                        .or_default()
                        .push(object.address.clone());
                }
            }
            for (generation, addresses) in left {
                let config = old
                    .removals
                    .iter()
                    .find(|removal| removal.instance == generation)
                    .map_or(&old.provider, |removal| &removal.provider);
                let provider = self.provider(&old.kind, config)?;
                let there = self
                    .patiently(&old.id, || provider.exists(&addresses))
                    .await?;
                let stays: Vec<&String> = addresses
                    .iter()
                    .zip(there)
                    .filter(|(_, there)| *there)
                    .map(|(address, _)| address)
                    .collect();
                if !stays.is_empty() {
                    return Err(Error::conflict(format!(
                        "{} would now leave {}, which the review showed going with it. Plan again",
                        old.id,
                        stays
                            .iter()
                            .map(|address| address.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            }
        }
        Ok(())
    }
}

impl SavedPlan {
    fn authorize(
        &self,
        candidate: &Review,
        previous: Vec<AuthorizedEffect>,
        proof: bool,
        advise: fn(&crate::Advice) -> String,
    ) -> Result<Guard<'_>> {
        let saved = &self.review;
        if candidate.state != saved.state
            || candidate.imports != saved.imports
            || candidate.document != saved.document
            || candidate.selection != saved.selection
            || candidate.destroy != saved.destroy
            || candidate.executable != saved.executable
            || candidate.key != saved.key
            || candidate.secrets != saved.secrets
        {
            return Err(Error::conflict("deployment context changed since review"));
        }
        // A deletion may take with it only what the review showed: what is
        // in a namespace can change between review and apply, and the base
        // that the display check compares changes after a partial apply.
        // What could not be looked into is compared by what it is, not by
        // the reason a read gave.
        let shown: std::collections::BTreeSet<crate::plan::Going> =
            saved.changes.iter().flat_map(Change::going).collect();
        for change in &candidate.changes {
            if let Some(going) = change.going().find(|going| !shown.contains(going)) {
                return Err(Error::conflict(format!(
                    "{} would now also delete {going}, which the review did not show. Plan again",
                    change.id
                )));
            }
        }
        saved.check_display(candidate)?;
        for (id, new) in &candidate.resources {
            let Some(pin) = saved.resources.get(id) else {
                return Err(Error::conflict("unapproved resource"));
            };
            let mut expected = pin.clone();
            // The same reviewed generation may already be live after a
            // successful step in a partially completed rollout.
            if new.effect.action == Action::Noop {
                expected.effect.action = Action::Noop;
                expected.effect.delete_first = false;
            }
            if *new != expected {
                return Err(Error::conflict(format!(
                    "{id} changed target, action, permissions or inputs since review"
                )));
            }
        }
        let approved = self.effects();
        let allowed = candidate.effects();
        check_resume(&approved, &previous, &allowed)?;
        if proof {
            prove(
                self.digest(),
                self.digest(),
                &approved,
                &previous,
                &allowed,
                false,
                advise,
            )?;
        }
        Ok(Guard {
            saved: self,
            previous,
            allowed,
            completed: RefCell::default(),
        })
    }
}

pub(crate) struct Guard<'a> {
    saved: &'a SavedPlan,
    previous: Vec<AuthorizedEffect>,
    allowed: Vec<AuthorizedEffect>,
    completed: RefCell<Vec<AuthorizedEffect>>,
}

impl Guard<'_> {
    pub(super) fn check(&self, requested: &AuthorizedEffect) -> Result<()> {
        if self.allowed.contains(requested) && !self.completed.borrow().contains(requested) {
            Ok(())
        } else {
            Err(Error::conflict(format!(
                "{} is outside the locked preflight",
                requested.id
            )))
        }
    }

    pub(super) fn checkpoint(&self, row: &mut Row) -> Result<()> {
        // A migration or reservation can stamp a live row before its write.
        // Only a successful provider call counts as completed. Keep that bit
        // through later checkpoints, including retired-generation cleanup.
        let confirmed = self
            .previous
            .iter()
            .chain(self.completed.borrow().iter())
            .any(|e| {
                e.id == row.id()
                    && e.instance == row.current().instance()
                    && e.action != Action::Delete
            });
        let approval = Some(stamp(self.saved.digest(), row, confirmed)?);
        *row = spelter_core::step(Some(row), spelter_core::Transition::Checkpoint { approval })?
            .unwrap();
        Ok(())
    }

    pub(super) fn record(&self, operation: AuthorizedEffect) {
        self.completed.borrow_mut().push(operation);
    }
}

mod proof;
mod validation;
use proof::prove;

#[cfg(test)]
mod permission_tests {
    use std::collections::BTreeMap;

    use spelter_core::{Given, Hole, Inputs, Ref, Resource, Seal, SecretRef, Tree};

    use super::private_permission;

    fn statement<L>(leaf: Tree<L>) -> Tree<L> {
        Tree::List(vec![Tree::Map(BTreeMap::from([
            ("name".to_owned(), Tree::from("TOKEN")),
            ("text".to_owned(), leaf),
        ]))])
    }

    fn field<L>(allow: Tree<L>) -> Given<L> {
        Given {
            capability: "Test.Secret".into(),
            may: None,
            on: Vec::new(),
            allow,
            wiring: Tree::from("TOKEN"),
        }
    }

    /// A resource given one field whose statement's `text` is `hole`.
    fn given(hole: Hole) -> (Resource, Inputs<Seal>) {
        let resource = Resource {
            id: "Api".into(),
            kind: "Test.Host".into(),
            on_removal: Default::default(),
            protect: false,
            adopt: None,
            former: Vec::new(),
            lookup: false,
            provider: Default::default(),
            inputs: Inputs {
                props: Tree::map(),
                given: BTreeMap::from([("token".to_owned(), field(statement(Tree::Leaf(hole))))]),
            },
        };
        let sealed = Inputs {
            props: Tree::map(),
            given: BTreeMap::from([(
                "token".to_owned(),
                field(statement(Tree::Leaf(Seal::of(
                    "salt",
                    &serde_json::json!("x"),
                )))),
            )]),
        };
        (resource, sealed)
    }

    /// A secret named by its source may be in a permission an approval
    /// records; a private attribute of another resource or a held secret
    /// may not.
    #[test]
    fn only_a_named_secret_is_approved_in_a_permission() {
        let (resource, sealed) = given(Hole::Secret(SecretRef::Named("TOKEN_SOURCE".into())));
        assert_eq!(private_permission(&resource, &sealed), None);
        let (resource, sealed) = given(Hole::Secret(SecretRef::Held(0)));
        assert_eq!(
            private_permission(&resource, &sealed).as_deref(),
            Some("token")
        );
        let (resource, sealed) = given(Hole::Ref(Ref {
            resource: "Key".into(),
            path: vec!["private".into()],
        }));
        assert_eq!(
            private_permission(&resource, &sealed).as_deref(),
            Some("token")
        );
        let (resource, sealed) = given(Hole::Concat(vec![
            Tree::from("Bearer "),
            Tree::Leaf(Hole::Secret(SecretRef::Named("TOKEN_SOURCE".into()))),
            Tree::Leaf(Hole::Secret(SecretRef::Held(0))),
        ]));
        assert_eq!(
            private_permission(&resource, &sealed).as_deref(),
            Some("token")
        );
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;
    use crate::{ApproveAll, NoProgram, Providers, Runtime, Silent};
    use spelter_core::{MemoryState, StateStore};

    #[test]
    fn saved_source_pins_only_open_for_the_named_source() {
        use crate::seal::Location;
        use spelter_core::{Hidden, Tree};
        futures::executor::block_on(async {
            let engine = Engine {
                state: &MemoryState::new(),
                program: &NoProgram,
                providers: &Providers::new(),
                reporter: &Silent,
                runtime: &Runtime::instant().state_key([3; 32]),
                options: Default::default(),
            };
            let runtime = engine.stage_runtime("shop", "prod", None).await.unwrap();
            let value = Value::from("private");
            let values = BTreeMap::from([("token".into(), Hidden::new(value.clone()))]);
            let pins = engine.scoped(&runtime).pin_secrets(&values, None).unwrap();
            let Tree::Leaf(seal) = &pins["token"] else {
                panic!()
            };
            assert!(
                runtime
                    .matches(seal, &value, Location::Source("token"), &[])
                    .unwrap()
            );
            for wrong in [
                Location::Source("other"),
                Location::Outputs,
                Location::Inputs("Site", "token"),
            ] {
                assert!(runtime.matches(seal, &value, wrong, &[]).is_err());
            }
        });
    }

    #[test]
    fn approval_and_in_memory_apply_check_the_exact_key_transition() {
        futures::executor::block_on(async {
            let state = MemoryState::new();
            let engine = Engine {
                state: &state,
                program: &NoProgram,
                providers: &Providers::new(),
                reporter: &Silent,
                runtime: &Runtime::instant().state_key([3; 32]),
                options: Default::default(),
            };
            let doc = Document::empty("shop", "prod");
            let (plan, saved) = engine.save(&doc).await.unwrap();
            let mut candidate = saved.review.clone();
            candidate.key = None;
            assert!(
                saved
                    .authorize(&candidate, vec![], false, crate::Advice::plain)
                    .is_err()
            );
            // Only the envelope was installed while the plan waited.
            state
                .lock("shop", "prod")
                .await
                .unwrap()
                .put_key(saved.review.key.as_ref().unwrap())
                .await
                .unwrap();
            assert!(engine.apply(plan, &ApproveAll).await.is_err());
        });
    }
}
