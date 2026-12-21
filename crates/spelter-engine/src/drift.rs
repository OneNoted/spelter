use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;
use spelter_core::{
    ACTION, Document, Error, Exemption, Expr, Hole, Identity, InputLink, Inputs, Observe, Resource,
    Result, ResultExt, Row, Seal, Status, Verdict,
};

use crate::Engine;
use crate::engine::{Claims, Generations, Standing, generations};
use crate::graph::Graph;
use crate::plan::{Action, Change, Decided, Plan, Work};

/// How one recorded resource compares to the provider's observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Drift {
    Unchanged,
    Missing,
    /// The recorded object is gone and another stands in its place.
    Replaced,
    Changed,
    Unowned,
    Interrupted,
    Skipped,
    Repaired,
}

/// No props or observed values are exposed in a drift report.
#[derive(Debug, Serialize)]
pub struct DriftReport {
    pub resources: BTreeMap<String, Drift>,
}

impl DriftReport {
    /// 1 is reserved for a failed check or repair.
    pub fn exit_code(&self) -> u8 {
        if self
            .resources
            .values()
            .any(|d| d.needs_repair() || *d == Drift::Unowned)
        {
            2
        } else if self.resources.values().any(|d| *d == Drift::Interrupted) {
            3
        } else {
            0
        }
    }
}

impl Drift {
    fn needs_repair(self) -> bool {
        matches!(self, Self::Missing | Self::Replaced | Self::Changed)
    }
}

pub(crate) fn links(resource: &Resource) -> Vec<InputLink> {
    links_in(&resource.inputs.to_tree())
}

pub(crate) fn links_in(expr: &Expr) -> Vec<InputLink> {
    let mut links = Vec::new();
    expr.visit_sources(|source, pointer, computed| {
        if let Hole::Ref(source) = source {
            links.push(InputLink {
                pointer: pointer.to_owned(),
                source: source.clone(),
                computed,
            });
        }
    });
    links
}

pub(crate) fn identity<'a>(stack: &'a str, stage: &'a str, row: &'a Row) -> Identity<'a> {
    Identity {
        stack,
        stage,
        id: row.id(),
        instance: row.current().instance(),
        naming_id: row.current().naming_id(),
    }
}

fn classify(row: &Row, standing: &Standing) -> Drift {
    match standing {
        Standing::Gone { occupant: None } => Drift::Missing,
        Standing::Gone { occupant: Some(_) } => Drift::Replaced,
        Standing::Recorded(found) if found.verdict != Verdict::Ours => Drift::Unowned,
        Standing::Recorded(found) if Some(&found.attrs) != row.current().attrs() => Drift::Changed,
        Standing::Recorded(_) => Drift::Unchanged,
    }
}

pub(crate) fn recover<L>(
    inputs: &Inputs<Seal>,
    id: &str,
    advise: fn(&crate::Advice) -> String,
) -> Result<Inputs<L>> {
    inputs.try_map(&mut |_| {
        Err(Error::invalid(format!(
            "{id} requires a secret that state only fingerprints. {}",
            advise(&crate::Advice::Force { supply: true })
        )))
    })
}

pub(crate) fn changed_value(link: &InputLink, source: &Row, attrs: &Value) -> Option<Value> {
    let select = |value: &Value| {
        link.source
            .path
            .iter()
            .try_fold(value, |v, key| v.get(key))
            .cloned()
    };
    let value = select(attrs);
    (source.current().attrs().and_then(select) != value).then(|| value.unwrap_or(Value::Null))
}

pub(crate) fn rewire(
    row: &Row,
    rows: &BTreeMap<String, Row>,
    repaired: &BTreeMap<String, Row>,
) -> Result<Inputs<Seal>> {
    let mut inputs = row.current().inputs().write();
    for link in row.links() {
        let source = &link.source.resource;
        let Some(attrs) = repaired.get(source).and_then(|r| r.current().attrs()) else {
            continue;
        };
        let Some(value) = changed_value(link, &rows[source], attrs) else {
            continue;
        };
        if link.computed {
            return Err(Error::conflict(format!(
                "{}{} depends on a changed attribute of {source}. Run deploy to recompute it",
                row.id(),
                link.pointer
            )));
        }
        let target = inputs.pointer_mut(&link.pointer).ok_or_else(|| {
            Error::invalid(format!(
                "missing deployed input {}{}",
                row.id(),
                link.pointer
            ))
        })?;
        *target = value;
    }
    Inputs::read(&inputs)
}

/// What checking one recorded resource found: its drift, and the verdict
/// on its object when there is one.
#[derive(Clone, Debug)]
pub(crate) struct Checked {
    pub(crate) drift: Drift,
    pub(crate) verdict: Option<Verdict>,
}

impl Engine<'_> {
    pub(crate) async fn current_drift(
        &self,
        (stack, stage): (&str, &str),
        row: &Row,
        generations: &Generations,
    ) -> Result<Checked> {
        let provider = self.provider_of(row, row.current().provider())?;
        let request = Observe {
            identity: identity(stack, stage, row),
            props: &row.current().inputs().props,
            attrs: row.current().attrs(),
        };
        let observed = self
            .patiently(row.id(), || provider.observe(request))
            .await
            .with_context(|| format!("checking {}", row.id()))?;
        let standing = self.providers.standing(observed, request, generations)?;
        let drift = classify(row, &standing);
        let verdict = match standing {
            Standing::Recorded(found)
            | Standing::Gone {
                occupant: Some(found),
            } => Some(found.verdict),
            Standing::Gone { occupant: None } => None,
        };
        Ok(Checked { drift, verdict })
    }

    /// Why the object state records for `id` may be forgotten past the
    /// checks that keep it: drift reports it unowned, or replaced, or
    /// missing where its kind cannot be made again. It
    /// reads that one object through the row's recorded provider
    /// configuration and writes nothing.
    pub async fn exemption(
        &self,
        (stack, stage): (&str, &str),
        rows: &BTreeMap<String, Row>,
        id: &str,
    ) -> Result<Option<Exemption>> {
        let row = rows
            .get(id)
            .ok_or_else(|| Error::invalid("no such resource in state"))?;
        self.pinned(row).await?;
        let provider = self.provider_of(row, row.current().provider())?;
        if row.kind() == ACTION || provider.observation() == spelter_core::Observation::StateOnly {
            return Ok(None);
        }
        let generations = generations(rows.values(), None);
        let checked = crate::in_pass(self.current_drift((stack, stage), row, &generations));
        Ok(match checked.await?.drift {
            Drift::Unowned => Some(Exemption::NoLongerOurs),
            Drift::Replaced => Some(Exemption::Replaced),
            Drift::Missing if !provider.recreate_missing() => Some(Exemption::Gone),
            _ => None,
        })
    }

    /// Check only resources recorded in this stage. No provider writes.
    pub async fn drift(&self, stack: &str, stage: &str) -> Result<DriftReport> {
        let runtime = self.existing_runtime(stack, stage).await?;
        let (rows, _) = self.scoped(&runtime).read_stage(stack, stage).await?;
        let (report, _) = crate::in_pass(self.inspect_rows(stack, stage, &rows)).await?;
        Ok(report)
    }

    /// The drift of every row, and the verdict on each object found.
    async fn inspect_rows(
        &self,
        stack: &str,
        stage: &str,
        rows: &BTreeMap<String, Row>,
    ) -> Result<(DriftReport, BTreeMap<String, Verdict>)> {
        let mut resources = BTreeMap::new();
        let mut verdicts = BTreeMap::new();
        let generations = generations(rows.values(), None);
        for row in rows.values() {
            let status = if row.status() != Status::Live || !row.retired().is_empty() {
                Drift::Interrupted
            } else if row.kind() == ACTION
                || self
                    .provider_of(row, row.current().provider())?
                    .observation()
                    == spelter_core::Observation::StateOnly
            {
                Drift::Skipped
            } else {
                let checked = self
                    .current_drift((stack, stage), row, &generations)
                    .await?;
                if let Some(verdict) = checked.verdict {
                    verdicts.insert(row.id().to_owned(), verdict);
                }
                checked.drift
            };
            resources.insert(row.id().to_owned(), status);
        }
        Ok((DriftReport { resources }, verdicts))
    }

    /// Reconcile missing or changed resources with the last *confirmed*
    /// inputs. Never evaluate new declarations, rerun actions, or rewrite
    /// stack outputs. Interrupted rows must be recovered by a deploy.
    pub async fn repair(&self, stack: &str, stage: &str) -> Result<DriftReport> {
        let lock = self.state.lock(stack, stage).await?;
        lock.run(async |writer| {
            let runtime = self.existing_runtime(stack, stage).await?;
            self.scoped(&runtime)
                .repair_locked(writer, stack, stage)
                .await
        })
        .await
    }

    async fn repair_locked(
        &self,
        writer: &dyn spelter_core::StateWriter,
        stack: &str,
        stage: &str,
    ) -> Result<DriftReport> {
        let (rows, _) = self.read_stage(stack, stage).await?;
        let (mut report, verdicts) = crate::in_pass(self.inspect_rows(stack, stage, &rows)).await?;
        if report.resources.values().any(|d| *d == Drift::Interrupted) {
            return Ok(report);
        }
        let mut pending = BTreeSet::new();
        for (id, status) in &report.resources {
            if *status == Drift::Unowned {
                return Err(Error::conflict(format!(
                    "{id} is no longer owned by this stage"
                )));
            }
            if status.needs_repair() {
                let row = &rows[id];
                let provider = self.provider_of(row, row.current().provider())?;
                if matches!(status, Drift::Missing | Drift::Replaced)
                    && !provider.recreate_missing()
                {
                    return Err(self.missing(id, *status, row.protect()));
                }
                if *status == Drift::Replaced {
                    return Err(self
                        .repair_takes_nothing(verdicts.get(id))
                        .context(id.clone()));
                }
                pending.insert(id);
            }
        }
        let mut consumers = BTreeMap::<&String, BTreeSet<&String>>::new();
        for (id, row) in &rows {
            if report.resources[id] != Drift::Skipped {
                for link in row.links() {
                    consumers
                        .entry(&link.source.resource)
                        .or_default()
                        .insert(id);
                }
            }
        }
        let mut visit: Vec<_> = pending.iter().copied().collect();
        while let Some(source) = visit.pop() {
            for &id in consumers.get(source).into_iter().flatten() {
                if pending.insert(id) {
                    visit.push(id);
                }
            }
        }
        for &id in &pending {
            let row = &rows[id];
            if row.current().encrypted_attrs().is_some()
                || self
                    .provider_of(row, row.current().provider())?
                    .generates_secrets()
            {
                return Err(Error::conflict(format!(
                    "{id} has private attributes. {}",
                    (self.options.advise)(&crate::Advice::Force { supply: false })
                )));
            }
        }
        if pending.is_empty() {
            return Ok(report);
        }

        let mut document = Document::empty(stack, stage);
        let mut changes = Vec::new();
        let mut decided = Vec::new();
        for id in pending {
            let row = &rows[id];
            let provider = self.provider_of(row, row.current().provider())?;
            if provider.version() != row.current().version() {
                return Err(Error::conflict(format!(
                    "{id} needs a provider upgrade. Run deploy"
                )));
            }
            let resource = Resource {
                id: id.clone(),
                kind: row.kind().to_owned(),
                provider: row.current().provider().clone(),
                on_removal: row.on_removal(),
                protect: row.protect(),
                adopt: None,
                lookup: false,
                former: Vec::new(),
                inputs: recover(row.current().inputs(), id, self.options.advise)?,
            };
            let observed = report.resources[id];
            let action = if observed.needs_repair() {
                let inputs = recover(row.current().inputs(), id, self.options.advise)?;
                self.repair_action(
                    identity(stack, stage, row),
                    row,
                    &resource,
                    &inputs,
                    observed,
                    &generations(rows.values(), None),
                )
                .await?
            } else {
                Action::Noop
            };
            document.resources.push(resource);
            changes.push(Change {
                id: id.clone(),
                kind: row.kind().to_owned(),
                provider: row.current().provider().clone(),
                action,
                destination: row.current().destination().map(ToOwned::to_owned),
                target: None,
                renamed_from: None,
                adopting: false,
                conditional: true,
                props: vec![],
                grants: vec![],
                access: None,
                protect: None,
                on_removal: None,
                leftovers: 0,
                removals: vec![],
                lines: Vec::new(),
                after: Vec::new(),
            });
            decided.push(Decided {
                adoption: None,
                takes: Default::default(),
                instance: row.current().instance().to_owned(),
                delete_first: false,
                expect: Some(row.current().inputs().clone()),
            });
        }
        let graph = Graph::recorded(&document, &rows)?;
        let reserved = graph.reserve(&document, &rows, self)?;
        for (id, slot) in &reserved {
            for link in rows[id].links() {
                let source = &link.source;
                if slot.peers.contains(&source.resource)
                    && (source.path.is_empty()
                        || source
                            .path
                            .iter()
                            .try_fold(&reserved[&source.resource].attrs, |v, key| v.get(key))
                            .is_none())
                {
                    return Err(Error::conflict(format!(
                        "{id} needs a late attribute in a cycle. Run deploy"
                    )));
                }
            }
        }
        let claims = Claims::collect(self, &document, &rows, &decided).await?;
        let plan = Plan {
            stack: stack.into(),
            stage: stage.into(),
            selection: None,
            changes,
            first_key: false,
            work: Work {
                key: self.runtime.record.clone(),
                repair: true,
                outputs: None,
                leaves: None,
                rows,
                document,
                decided,
                reserved,
                claims,
                imports: Default::default(),
                migration: None,
                secret_pins: Default::default(),
            },
        };
        let deployment = self
            .execute(writer, plan, &crate::ApprovePlanned, &Default::default())
            .await?;
        for (id, action) in deployment.changes {
            if action != Action::Noop {
                report.resources.insert(id, Drift::Repaired);
            }
        }
        Ok(report)
    }
}
