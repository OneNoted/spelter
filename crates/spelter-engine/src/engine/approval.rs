use std::{cell::RefCell, collections::BTreeMap, io::Read};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spelter_core::{
    Document, Error, Identity, Inputs, Provider, ProviderConfig, Result, Retired, Row, Seal, Sealed,
};

use super::{Action, ApprovePlanned, Change, Claims, Deployment, Engine, Plan, naming_id};
use crate::plan::Decided;
use crate::{
    Disposition, Permissions,
    inspection::{self, AccessReport, Details, Graph, Sources},
    runtime::hex,
};
use std::borrow::Cow;

const FORMAT: &str = "spelter.approval.v1";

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

fn private_permission(resource: &spelter_core::Resource, inputs: &Inputs<Seal>) -> Option<String> {
    use spelter_core::{Hole, SecretRef, Tree};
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    destroy: bool,
    sources: Sources,
    base: BTreeMap<String, Baseline>,
    imports: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<spelter_core::WrappedKey>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    first_key: bool,
    secrets: BTreeMap<String, Sealed>,
    resources: BTreeMap<String, Pin>,
    cleanup: Vec<AuthorizedEffect>,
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
            color,
            self.is_partial(),
            self.review.first_key,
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
    fn reviewing(&self) -> Self {
        let mut engine = self.clone();
        engine.options.force = true;
        engine
    }

    fn pin(
        &self,
        document: &Document,
        claims: &Claims,
        row: Option<&Row>,
        resource: &spelter_core::Resource,
        (change, decided): (&Change, &Decided),
    ) -> Result<Option<Pin>> {
        let Some(inputs) = decided
            .expect
            .as_ref()
            .filter(|_| !change.conditional && resource.kind != spelter_core::ACTION)
        else {
            return Ok(None);
        };
        let identity = Identity {
            stack: &document.stack,
            stage: &document.stage,
            id: &resource.id,
            instance: &decided.instance,
            naming_id: naming_id(row, &decided.instance),
        };
        let (effect, description) = AuthorizedEffect::write(
            self.provider(&resource.kind, &resource.provider)?,
            claims.destination(&resource.kind, &resource.provider),
            identity,
            resource,
            change.action,
            inputs,
            decided.delete_first,
        )?;
        Ok(Some(Pin {
            effect,
            description,
            inputs: inputs.clone(),
        }))
    }

    fn deletions<'r>(
        &self,
        document: &Document,
        claims: &Claims,
        row: &'r Row,
        change: &Change,
    ) -> Result<Vec<(AuthorizedEffect, Cow<'r, Retired>)>> {
        let mut deletions = Vec::new();
        for removal in &change.removals {
            if removal.disposition == Disposition::Retain {
                continue;
            }
            let old = removal.generation(row)?;
            let identity = Identity {
                stack: &document.stack,
                stage: &document.stage,
                id: row.id(),
                instance: old.instance(),
                naming_id: old.naming_id(),
            };
            let effect = AuthorizedEffect::delete(
                self.provider_of(row, old.provider())?,
                claims.destination(row.kind(), old.provider()),
                identity,
                row.kind(),
                &old,
                removal.disposition == Disposition::BeforeReplacement,
            )?;
            deletions.push((effect, old));
        }
        Ok(deletions)
    }

    pub(super) fn effects_of(
        &self,
        document: &Document,
        claims: &Claims,
        row: Option<&Row>,
        change: &Change,
        declared: Option<(&spelter_core::Resource, &Decided)>,
    ) -> Result<Vec<AuthorizedEffect>> {
        let mut effects = Vec::new();
        if let Some((resource, decided)) = declared
            && let Some(pin) = self.pin(document, claims, row, resource, (change, decided))?
        {
            effects.push(pin.effect);
        }
        if let Some(row) = row {
            let deletions = self.deletions(document, claims, row, change)?;
            effects.extend(deletions.into_iter().map(|(effect, _)| effect));
        }
        effects.retain(|effect| !matches!(effect.action, Action::Read | Action::Noop));
        Ok(effects)
    }

    pub(crate) fn ledger(&self, plan: &Plan) -> Result<Ledger> {
        let work = &plan.work;
        let rows = work.migration.as_ref().map_or(&work.rows, |m| &m.rows);
        let mut effects = Vec::new();
        for (index, change) in plan.changes.iter().enumerate() {
            let declared = work
                .document
                .resources
                .get(index)
                .zip(work.decided.get(index));
            effects.extend(self.effects_of(
                &work.document,
                &work.claims,
                rows.get(&change.id),
                change,
                declared,
            )?);
        }
        Ok(Ledger::new(None, Vec::new(), effects))
    }

    async fn review(&self, plan: &Plan) -> Result<Review> {
        let work = &plan.work;
        let document = &work.document;
        let rows = work.migration.as_ref().map_or(&work.rows, |m| &m.rows);
        let mut resources = BTreeMap::new();
        let mut cleanup = Vec::new();
        for ((resource, decision), change) in document
            .resources
            .iter()
            .zip(&work.decided)
            .zip(&plan.changes)
        {
            let row = rows.get(&resource.id);
            let Some(pin) = self.pin(document, &work.claims, row, resource, (change, decision))?
            else {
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
            if let Some(field) = private_permission(resource, &pin.inputs) {
                return Err(Error::invalid(format!(
                    "{} has private permission statements in {field}. Only public permissions and named secrets can be approved",
                    resource.id
                )));
            }
            if !pin.description.unpinned.is_empty() && !resource.lookup {
                return Err(Error::invalid(format!(
                    "{} needs pinned artifact digests for a saved plan ({})",
                    resource.id,
                    pin.description.unpinned.join(", ")
                )));
            }
            if pin.effect.target.is_empty() || pin.effect.target == pin.effect.instance {
                return Err(Error::invalid(format!(
                    "{} needs a provider physical_key for saved plans",
                    resource.id
                )));
            }
            resources.insert(resource.id.clone(), pin);
        }
        for change in &plan.changes {
            let Some(row) = rows.get(&change.id) else {
                continue;
            };
            for (op, old) in self.deletions(document, &work.claims, row, change)? {
                if old.attrs().is_none() {
                    let removed = change.action == Action::Delete;
                    self.check_removal(document, row, &old, removed).await?;
                }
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
            first_key: plan.first_key,
            secrets: work.secret_pins.clone(),
            resources,
            cleanup,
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
        self.check_key(&document)?;
        document.check_closed()?;
        if self.state.address()? != saved.state() || executable()? != saved.review.executable {
            return Err(Error::conflict(
                "the state backend or provider executable changed since review",
            ));
        }
        let lock = self.state.lock(&document.stack, &document.stage).await?;
        let applied = lock.run(async |writer| {
            let mut outer = Engine {
                options: self.options.clone(),
                ..*self
            };
            outer.options.destroying = saved.review.destroy;
            let runtime = outer
                .stage_runtime(&document.stack, &document.stage, Some(&saved.review.key))
                .await?;
            let mut engine = outer.scoped(&runtime).reviewing();
            engine.options.selection = saved.review.selection.clone();
            let plan = engine.plan_pinned(&document, Some(saved)).await?;
            let previous = saved.check_base(&plan.work.rows)?;
            let candidate = engine.review(&plan).await?;
            let ledger = saved.authorize(&candidate, previous, proof, self.options.advise)?;
            engine
                .gone_already(&saved.review.changes, &candidate.changes)
                .await?;
            let deployed = engine
                .execute(writer, plan, &ApprovePlanned, &ledger)
                .await?;
            let receipt = ledger.receipt(saved.sha256.clone());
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
        });
        crate::with_pass(0, applied).await
    }
}

impl Engine<'_> {
    async fn gone_already(&self, saved: &[Change], candidate: &[Change]) -> Result<()> {
        use crate::plan::Going;
        for old in saved {
            let Some(new) = candidate.iter().find(|change| change.id == old.id) else {
                continue;
            };
            let mut left: BTreeMap<&str, Vec<Going>> = BTreeMap::new();
            for (line, generation, loss) in old.losses() {
                if matches!(loss, Going::Object(..)) && !new.lines.contains(line) {
                    left.entry(generation).or_default().push(loss);
                }
            }
            for (generation, addresses) in left {
                let config = old
                    .removals
                    .iter()
                    .find(|removal| removal.instance == generation)
                    .map_or(&old.provider, |removal| &removal.provider);
                let provider = self.provider(&old.kind, config)?;
                let place = old.generation(generation).0;
                let stays = self
                    .still_there(&old.id, provider, place.as_deref(), &addresses)
                    .await?;
                if !stays.is_empty() {
                    return Err(Error::conflict(format!(
                        "{} would now leave {}, which the review showed going with it. Plan again",
                        old.id,
                        stays.join(", ")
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
    ) -> Result<Ledger> {
        let saved = &self.review;
        if candidate.state != saved.state
            || candidate.imports != saved.imports
            || candidate.document != saved.document
            || candidate.selection != saved.selection
            || candidate.destroy != saved.destroy
            || candidate.executable != saved.executable
            || candidate.key != saved.key
            || (candidate.first_key && !saved.first_key)
        {
            return Err(Error::conflict("deployment context changed since review"));
        }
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
        Ok(Ledger::new(Some(self.sha256.clone()), previous, allowed))
    }
}

pub(crate) struct Ledger {
    approval: Option<String>,
    previous: Vec<AuthorizedEffect>,
    allowed: RefCell<Vec<AuthorizedEffect>>,
    completed: RefCell<Vec<AuthorizedEffect>>,
}

impl Ledger {
    fn new(
        approval: Option<String>,
        previous: Vec<AuthorizedEffect>,
        allowed: Vec<AuthorizedEffect>,
    ) -> Self {
        Self {
            approval,
            previous,
            allowed: RefCell::new(allowed),
            completed: RefCell::default(),
        }
    }

    pub(super) fn allow(&self, effects: Vec<AuthorizedEffect>) {
        let mut allowed = self.allowed.borrow_mut();
        for effect in effects {
            if !allowed.contains(&effect) {
                allowed.push(effect);
            }
        }
    }

    pub(super) fn check(&self, requested: &AuthorizedEffect) -> Result<()> {
        if self.allowed.borrow().contains(requested) && !self.completed.borrow().contains(requested)
        {
            Ok(())
        } else {
            Err(Error::conflict(format!(
                "{} is outside the locked preflight",
                requested.id
            )))
        }
    }

    pub(super) fn checkpoint(&self, row: &mut Row) -> Result<()> {
        let Some(digest) = &self.approval else {
            return Ok(());
        };
        let confirmed = self
            .previous
            .iter()
            .chain(self.completed.borrow().iter())
            .any(|e| {
                e.id == row.id()
                    && e.instance == row.current().instance()
                    && e.action != Action::Delete
            });
        let approval = Some(stamp(digest, row, confirmed)?);
        *row = spelter_core::step(Some(row), spelter_core::Transition::Checkpoint { approval })?
            .unwrap();
        Ok(())
    }

    pub(super) fn record(&self, operation: AuthorizedEffect) {
        self.completed.borrow_mut().push(operation);
    }

    fn receipt(self, approval: String) -> Receipt {
        Receipt {
            approval,
            previous: self.previous,
            requested: self.allowed.into_inner(),
            effects: self.completed.into_inner(),
        }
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
                field(statement(Tree::Leaf(Seal::protected("x")))),
            )]),
        };
        (resource, sealed)
    }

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
            let keys = runtime.keys.as_ref().unwrap();
            let digest = keys.open(seal, Location::Source("token"), &[]).unwrap();
            assert_eq!(
                digest.as_slice(),
                ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(&value).unwrap())
                    .as_ref()
            );
            for wrong in [
                Location::Source("other"),
                Location::Outputs,
                Location::Inputs("Site", "token"),
            ] {
                assert!(keys.open(seal, wrong, &[]).is_err());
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
