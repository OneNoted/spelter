use std::{cell::RefCell, collections::BTreeMap, io::Read};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spelter_core::{
    Document, Error, Inputs, Provider, ProviderConfig, Result, Retired, Row, Seal, Sealed,
};

use super::admit::admit;
use super::{Action, ApprovePlanned, Change, Deployment, Engine, Plan, Standing};
use crate::plan::Decided;
use crate::plan::{Going, Gone, Line};
use crate::{
    Disposition, Permissions,
    inspection::{self, AccessReport, Details, Graph, Sources},
    runtime::hex,
};
use std::collections::BTreeSet;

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
    pub(super) fn deleted(
        (stack, stage): (&str, &str),
        (id, kind): (&str, &str),
        removal: &crate::Removal,
        removed: &Removed,
    ) -> Result<Self> {
        Ok(Self {
            stack: stack.into(),
            stage: stage.into(),
            id: id.into(),
            kind: kind.into(),
            action: Action::Delete,
            provider: removal.provider.clone(),
            version: removed.version,
            destination: removal.destination.clone(),
            target: removal
                .target
                .clone()
                .unwrap_or_else(|| removal.instance.clone()),
            instance: removal.instance.clone(),
            inputs: removed.inputs.clone(),
            permissions: fingerprint(&())?,
            delete_first: removal.disposition == Disposition::BeforeReplacement,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reviewed {
    step: Decided,
    version: u32,
    description: spelter_core::Description,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Removed {
    version: u32,
    inputs: String,
}

impl Removed {
    pub(super) fn of(provider: &dyn Provider, old: &Retired) -> Result<Self> {
        Ok(Self {
            version: provider.version(),
            inputs: fingerprint(&(old.props(), &old.attrs()))?,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Pin {
    effect: AuthorizedEffect,
    description: spelter_core::Description,
    inputs: Inputs<Seal>,
}

impl Pin {
    fn of(
        document: &Document,
        resource: &spelter_core::Resource,
        change: &Change,
        reviewed: &Reviewed,
    ) -> Result<Self> {
        let step = &reviewed.step;
        let inputs = step
            .expect
            .clone()
            .ok_or_else(|| Error::invalid(format!("{} has unresolved inputs", resource.id)))?;
        let effect = AuthorizedEffect {
            stack: document.stack.clone(),
            stage: document.stage.clone(),
            id: resource.id.clone(),
            kind: resource.kind.clone(),
            action: change.action,
            provider: resource.provider.clone(),
            version: reviewed.version,
            destination: change.destination.clone(),
            target: change
                .target
                .clone()
                .unwrap_or_else(|| step.instance.clone()),
            instance: step.instance.clone(),
            inputs: fingerprint(&inputs)?,
            permissions: fingerprint(&AccessReport::new(resource, &inputs, &reviewed.description))?,
            delete_first: step.delete_first,
        };
        Ok(Self {
            effect,
            description: reviewed.description.clone(),
            inputs,
        })
    }
}

/// A closed, integrity-checked authorization. The digest must be obtained
/// through a trusted channel, separate from the file being applied.
#[derive(Clone, Debug, Serialize)]
pub struct SavedPlan {
    sha256: String,
    review: Review,
    #[serde(skip)]
    pins: BTreeMap<String, Pin>,
    #[serde(skip)]
    effects: Vec<AuthorizedEffect>,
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
    outputs: String,
    imports: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<spelter_core::WrappedKey>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    first_key: bool,
    secrets: BTreeMap<String, Sealed>,
    steps: BTreeMap<String, Reviewed>,
    removed: Vec<Removed>,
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
    fn derive(&self) -> Result<(BTreeMap<String, Pin>, Vec<AuthorizedEffect>)> {
        let document = Document::read(&self.document)?;
        let mut pins = BTreeMap::new();
        for (resource, change) in document.resources.iter().zip(&self.changes) {
            let reviewed = self
                .steps
                .get(&resource.id)
                .ok_or_else(|| Error::invalid("missing approved resource"))?;
            pins.insert(
                resource.id.clone(),
                Pin::of(&document, resource, change, reviewed)?,
            );
        }
        let mut effects: Vec<AuthorizedEffect> = pins
            .values()
            .filter(|pin| !matches!(pin.effect.action, Action::Read | Action::Noop))
            .map(|pin| pin.effect.clone())
            .collect();
        let mut removed = self.removed.iter();
        for change in &self.changes {
            for removal in deleting(change) {
                let facts = removed
                    .next()
                    .ok_or_else(|| Error::invalid("missing cleanup authority"))?;
                effects.push(AuthorizedEffect::deleted(
                    (&document.stack, &document.stage),
                    (&change.id, &change.kind),
                    removal,
                    facts,
                )?);
            }
        }
        if removed.next().is_some() {
            return Err(Error::invalid("cleanup outside the displayed plan"));
        }
        Ok((pins, effects))
    }
}

fn deleting(change: &Change) -> impl Iterator<Item = &crate::Removal> {
    change
        .removals
        .iter()
        .filter(|removal| removal.disposition.deletes())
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
            let pin = &self.pins[&r.id];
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
        self.effects.clone()
    }
    pub fn state(&self) -> &str {
        &self.review.state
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

    fn check_base(&self, rows: &BTreeMap<String, Row>) -> Result<(Vec<AuthorizedEffect>, bool)> {
        let mut previous = Vec::new();
        let mut untouched = rows.len() == self.review.base.len();
        for (id, row) in rows {
            if row.approval().is_some() && row.approval() == Some(&stamp(self.digest(), row, true)?)
            {
                let pin = self
                    .pins
                    .get(id)
                    .ok_or_else(|| Error::invalid("unexpected completed resource"))?;
                previous.push(pin.effect.clone());
                untouched = false;
                continue;
            }
            let reviewed = self.review.base.get(id) == Some(&Baseline::of(row)?);
            untouched &= reviewed;
            if !reviewed && row.approval() != Some(&stamp(self.digest(), row, false)?) {
                return Err(Error::conflict(format!(
                    "state changed outside the approved apply at {id}. Plan again"
                )));
            }
        }
        Ok((previous, untouched))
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

    pub(super) fn reviewed(
        &self,
        resource: &spelter_core::Resource,
        change: &Change,
        step: &Decided,
    ) -> Result<Option<Reviewed>> {
        let Some(inputs) = step
            .expect
            .as_ref()
            .filter(|_| !change.conditional && resource.kind != spelter_core::ACTION)
        else {
            return Ok(None);
        };
        let provider = self.provider(&resource.kind, &resource.provider)?;
        let target = change.target.as_deref().unwrap_or(&step.instance);
        Ok(Some(Reviewed {
            step: step.clone(),
            version: provider.version(),
            description: inspection::inspect(
                provider,
                inputs,
                target,
                change.destination.as_deref(),
            ),
        }))
    }

    pub(super) fn written(
        &self,
        document: &Document,
        resource: &spelter_core::Resource,
        change: &Change,
        step: &Decided,
    ) -> Result<Option<AuthorizedEffect>> {
        self.reviewed(resource, change, step)?
            .map(|reviewed| Ok(Pin::of(document, resource, change, &reviewed)?.effect))
            .transpose()
    }

    fn deletions(
        &self,
        document: &Document,
        row: &Row,
        change: &Change,
    ) -> Result<Vec<(AuthorizedEffect, Removed)>> {
        deleting(change)
            .map(|removal| {
                let old = removal.generation(row)?;
                let removed = Removed::of(self.provider_of(row, &removal.provider)?, &old)?;
                let effect = AuthorizedEffect::deleted(
                    (&document.stack, &document.stage),
                    (row.id(), row.kind()),
                    removal,
                    &removed,
                )?;
                Ok((effect, removed))
            })
            .collect()
    }

    fn review(&self, plan: &Plan) -> Result<Review> {
        let work = &plan.work;
        let document = &work.document;
        let rows = work.migration.as_ref().map_or(&work.rows, |m| &m.rows);
        let mut steps = BTreeMap::new();
        for ((resource, decision), change) in document
            .resources
            .iter()
            .zip(&work.decided)
            .zip(&plan.changes)
        {
            let reviewed = self.reviewed(resource, change, decision)?.ok_or_else(|| {
                Error::invalid(format!(
                    "{} has unresolved inputs. Deploy prerequisites or forecast those outputs before saving",
                    resource.id
                ))
            })?;
            steps.insert(resource.id.clone(), reviewed);
        }
        let mut removed = Vec::new();
        for change in &plan.changes {
            if let Some(row) = rows.get(&change.id) {
                let deletions = self.deletions(document, row, change)?;
                removed.extend(deletions.into_iter().map(|(_, facts)| facts));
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
            outputs: fingerprint(&work.outputs)?,
            imports: fingerprint(&work.imports.iter().collect::<Vec<_>>())?,
            key: work.key.clone(),
            first_key: plan.first_key,
            secrets: work.secret_pins.clone(),
            steps,
            removed,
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
        let mut review = engine.review(&plan)?;
        review.sources = sources;
        let saved = SavedPlan {
            sha256: fingerprint(&review)?,
            review,
            pins: BTreeMap::new(),
            effects: Vec::new(),
        };
        Ok((plan, SavedPlan::read(serde_json::to_value(&saved)?)?))
    }

    /// Check the approved steps again inside the stage lock, then run them.
    /// A retry can finish outstanding work, but changing inputs, a
    /// destination or the executable needs new review.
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
        if executable()? != saved.review.executable {
            return Err(another_build());
        }
        if self.state.address()? != saved.state() {
            return Err(Error::conflict(
                "the state backend changed since review. Plan again",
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
            let steps = saved
                .review
                .steps
                .iter()
                .map(|(id, reviewed)| (id.clone(), reviewed.step.clone()))
                .collect();
            let mut plan = engine.plan_pinned(&document, Some(&steps)).await?;
            let ledger = engine.preflight(saved, &plan, proof).await?;
            plan.work.secret_pins = saved.review.secrets.clone();
            let deployed = engine
                .execute(writer, plan, &ApprovePlanned, &ledger)
                .await?;
            let receipt = ledger.receipt();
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

    async fn preflight(&self, saved: &SavedPlan, plan: &Plan, proof: bool) -> Result<Ledger> {
        let (review, work) = (&saved.review, &plan.work);
        if fingerprint(&work.imports.iter().collect::<Vec<_>>())? != review.imports
            || (plan.first_key && !review.first_key)
        {
            return Err(Error::conflict("deployment context changed since review"));
        }
        let (previous, untouched) = saved.check_base(&work.rows)?;
        let stored = fingerprint(&work.outputs)?;
        if !saved.is_partial() && stored != review.outputs {
            let finished = plan.is_noop() && work.migration.is_none();
            if !finished || work.leaves.as_ref().map(fingerprint).transpose()? != Some(stored) {
                return Err(outputs_changed());
            }
        }
        if untouched && plan.changes.len() != review.changes.len() {
            return Err(Error::conflict(
                "the locked plan has a different set of changes",
            ));
        }
        let shown: BTreeSet<Going> = review.changes.iter().flat_map(Change::going).collect();
        for (index, is) in plan.changes.iter().enumerate() {
            if let Some(going) = is.going().find(|going| !shown.contains(going)) {
                return Err(Error::conflict(format!(
                    "{} would now also delete {going}, which the review did not show. Plan again",
                    is.id
                )));
            }
            let Some(was) = review.changes.iter().find(|was| was.id == is.id) else {
                return Err(Error::conflict(format!(
                    "{} is not in the review. Plan again",
                    is.id
                )));
            };
            if let (Some(step), Some(reviewed)) =
                (work.decided.get(index), review.steps.get(&is.id))
                && let Some(more) = admit((was, &reviewed.step), (is, step))
            {
                return Err(more.refusal(was, is).context(&is.id));
            }
            if untouched && !displayed(was, is) {
                return Err(Error::conflict(format!(
                    "{} differs from the displayed review. Plan again",
                    is.id
                )));
            }
            self.still_going(was, is).await?;
        }
        let requested = self.requested(plan).await?;
        check_resume(&saved.effects, &previous, &requested)?;
        if proof {
            prove(
                saved.digest(),
                saved.digest(),
                &saved.effects,
                &previous,
                &requested,
                false,
                self.options.advise,
            )?;
        }
        Ok(Ledger {
            approval: Some(Approval {
                digest: saved.sha256.clone(),
                previous,
                requested,
                outputs: review.outputs.clone(),
            }),
            completed: RefCell::default(),
        })
    }

    async fn still_going(&self, was: &Change, is: &Change) -> Result<()> {
        let mut left: BTreeMap<&str, Vec<Going>> = BTreeMap::new();
        for (line, generation, loss) in was.losses() {
            if matches!(loss, Going::Object(..)) && !is.lines.contains(line) {
                left.entry(generation).or_default().push(loss);
            }
        }
        for (generation, addresses) in left {
            let config = was
                .removals
                .iter()
                .find(|removal| removal.instance == generation)
                .map_or(&was.provider, |removal| &removal.provider);
            let provider = self.provider(&was.kind, config)?;
            let place = was.generation(generation).0;
            let stays = self
                .still_there(&was.id, provider, place.as_deref(), &addresses)
                .await?;
            if !stays.is_empty() {
                return Err(Error::conflict(format!(
                    "{} would now leave {}, which the review showed going with it. Plan again",
                    was.id,
                    stays.join(", ")
                )));
            }
        }
        Ok(())
    }

    async fn requested(&self, plan: &Plan) -> Result<Vec<AuthorizedEffect>> {
        let work = &plan.work;
        let rows = work.migration.as_ref().map_or(&work.rows, |m| &m.rows);
        let generations = super::generations(rows.values(), Some(&work.document));
        let mut effects = Vec::new();
        for (index, change) in plan.changes.iter().enumerate() {
            let declared = work
                .document
                .resources
                .get(index)
                .zip(work.decided.get(index));
            if let Some((resource, step)) = declared
                && let Some(effect) = self.written(&work.document, resource, change, step)?
                && !matches!(effect.action, Action::Read | Action::Noop)
            {
                effects.push(effect);
            }
            let Some(row) = rows.get(&change.id) else {
                continue;
            };
            let deletions = self.deletions(&work.document, row, change)?;
            for (removal, (effect, _)) in deleting(change).zip(deletions) {
                let old = removal.generation(row)?;
                let skipped = old.attrs().is_none()
                    && matches!(
                        self.standing(&work.document, row, &old, &generations).await?,
                        Standing::Recorded(found) if found.elsewhere()
                    );
                if !skipped {
                    effects.push(effect);
                }
            }
        }
        Ok(effects)
    }
}

fn displayed(was: &Change, is: &Change) -> bool {
    if is.action == Action::Noop && was.action != Action::Noop {
        return is.renamed_from == was.renamed_from
            && is.protect == was.protect
            && is.on_removal == was.on_removal
            && is.removals == was.removals;
    }
    let optional = |line: &Line| {
        matches!(
            line,
            Line::Goes {
                what: Gone::Object(_) | Gone::Unseen(_),
                ..
            } | Line::OnRemoval(Gone::Object(_) | Gone::Unseen(_))
        )
    };
    let (mut is, mut was) = (is.compared(), was.compared());
    let (lines, shown) = (
        std::mem::take(&mut is.lines),
        std::mem::take(&mut was.lines),
    );
    is == was
        && lines.iter().all(|line| shown.contains(line))
        && shown
            .iter()
            .all(|line| lines.contains(line) || optional(line))
}

#[derive(Default)]
struct Approval {
    digest: String,
    previous: Vec<AuthorizedEffect>,
    requested: Vec<AuthorizedEffect>,
    outputs: String,
}

fn another_build() -> Error {
    Error::conflict(
        "this plan was saved by another build of this program. Plan again with this build",
    )
}

fn outputs_changed() -> Error {
    Error::conflict("the stack outputs changed since review. Plan again")
}

#[derive(Default)]
pub(crate) struct Ledger {
    approval: Option<Approval>,
    completed: RefCell<Vec<AuthorizedEffect>>,
}

impl Ledger {
    pub(super) fn check(&self, effect: &AuthorizedEffect) -> Result<()> {
        let approved = (self.approval.as_ref()).is_none_or(|a| a.requested.contains(effect));
        if approved && !self.completed.borrow().contains(effect) {
            Ok(())
        } else {
            Err(Error::conflict(format!(
                "{} is outside the locked preflight",
                effect.id
            )))
        }
    }

    pub(super) fn checkpoint(&self, row: &mut Row) -> Result<()> {
        let Some(approval) = &self.approval else {
            return Ok(());
        };
        let confirmed = approval
            .previous
            .iter()
            .chain(self.completed.borrow().iter())
            .any(|e| {
                e.id == row.id()
                    && e.instance == row.current().instance()
                    && e.action != Action::Delete
            });
        let approval = Some(stamp(&approval.digest, row, confirmed)?);
        *row = spelter_core::step(Some(row), spelter_core::Transition::Checkpoint { approval })?
            .unwrap();
        Ok(())
    }

    pub(super) fn may_replace_outputs(&self, stored: &Option<Sealed>) -> Result<()> {
        match &self.approval {
            Some(approval) if fingerprint(stored)? != approval.outputs => Err(outputs_changed()),
            _ => Ok(()),
        }
    }
    pub(super) fn record(&self, operation: AuthorizedEffect) {
        self.completed.borrow_mut().push(operation);
    }

    fn receipt(self) -> Receipt {
        let Approval {
            digest,
            previous,
            requested,
            ..
        } = self.approval.unwrap_or_default();
        Receipt {
            approval: digest,
            previous,
            requested,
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
    use crate::{NoProgram, Providers, Runtime, Silent};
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
            let pins = engine.scoped(&runtime).pin_secrets(&values).unwrap();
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
    fn a_saved_plan_refuses_a_stage_key_it_did_not_review() {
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
            let (_, saved) = engine.save(&Document::empty("shop", "prod")).await.unwrap();
            let rotated = Runtime::instant()
                .state_key([4; 32])
                .generate("shop", "prod")
                .await
                .unwrap();
            state
                .lock("shop", "prod")
                .await
                .unwrap()
                .put_key(rotated.record.as_ref().unwrap())
                .await
                .unwrap();
            let refused = engine.apply_saved(&saved, saved.digest(), false);
            assert!(refused.await.is_err());
        });
    }
}
