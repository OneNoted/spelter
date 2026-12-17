//! Inspect deployed intent without evaluating the current stack program.
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;
use spelter_core::{
    ACTION, Apply, Error, Expr, Hidden, Hole, Identity, InputLink, Inputs, Observe, Observed,
    Resource, Result, ResultExt, Row, Seal, Status, Transition, step,
};

use crate::Engine;
use crate::engine::plain_attrs;
use crate::graph::{Reservation, Reservations, components, stable};

/// How one recorded resource compares to the provider's observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Drift {
    Unchanged,
    Missing,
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
        matches!(self, Self::Missing | Self::Changed)
    }
}

/// Keep only attribute paths and where they were used. A computed value
/// cannot be reconstructed if an input to its closure changes.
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
        id: &row.id,
        instance: &row.current.instance,
        naming_id: row.current.naming_id.as_deref(),
    }
}

fn classify(row: &Row, observed: Option<&Observed>) -> Drift {
    match observed {
        None => Drift::Missing,
        Some(found) if !found.owned => Drift::Unowned,
        Some(found) if Some(&found.attrs) != row.current.attrs.as_ref() => Drift::Changed,
        _ => Drift::Unchanged,
    }
}

fn recover(inputs: &Inputs<Seal>, id: &str) -> Result<Inputs<Hidden>> {
    inputs.try_map(&mut |_| {
        Err(Error::invalid(format!(
            "{id} requires a secret that state only fingerprints. Run deploy --force to supply it"
        )))
    })
}

fn changed_value(link: &InputLink, source: &Row, attrs: &Value) -> Option<Value> {
    let select = |value: &Value| {
        link.source
            .path
            .iter()
            .try_fold(value, |v, key| v.get(key))
            .cloned()
    };
    let value = select(attrs);
    (source.current.attrs.as_ref().and_then(select) != value).then(|| value.unwrap_or(Value::Null))
}

fn start_update(row: &Row) -> Result<Row> {
    Ok(step(
        Some(row),
        Transition::Update {
            upstream: row.current.upstream.clone(),
            protect: row.protect,
        },
    )?
    .unwrap())
}

fn rewire(
    row: &Row,
    rows: &BTreeMap<String, Row>,
    repaired: &BTreeMap<String, Value>,
) -> Result<Inputs<Seal>> {
    let mut inputs = row.current.inputs.write();
    for link in &row.links {
        let source = &link.source.resource;
        let Some(attrs) = repaired.get(source) else {
            continue;
        };
        let Some(value) = changed_value(link, &rows[source], attrs) else {
            continue;
        };
        if link.computed {
            return Err(Error::conflict(format!(
                "{}{} depends on a changed attribute of {source}. Run deploy to recompute it",
                row.id, link.pointer
            )));
        }
        let target = inputs.pointer_mut(&link.pointer).ok_or_else(|| {
            Error::invalid(format!("missing deployed input {}{}", row.id, link.pointer))
        })?;
        *target = value;
    }
    Inputs::read(&inputs)
}

impl Engine<'_> {
    async fn inspect(&self, stack: &str, stage: &str, row: &Row) -> Result<Option<Observed>> {
        let provider = self.provider_of(row, &row.current.provider)?;
        self.patiently(&row.id, || {
            provider.observe(Observe {
                identity: identity(stack, stage, row),
                props: &row.current.inputs.props,
                attrs: row.current.attrs.as_ref(),
            })
        })
        .await
        .with_context(|| format!("checking {}", row.id))
    }

    pub(crate) async fn current_drift(&self, stack: &str, stage: &str, row: &Row) -> Result<Drift> {
        Ok(classify(
            row,
            self.inspect(stack, stage, row).await?.as_ref(),
        ))
    }

    /// Check only resources recorded in this stage. No provider writes.
    pub async fn drift(&self, stack: &str, stage: &str) -> Result<DriftReport> {
        let rows = self.rows(stack, stage).await?;
        self.inspect_rows(stack, stage, &rows).await
    }

    async fn inspect_rows(
        &self,
        stack: &str,
        stage: &str,
        rows: &BTreeMap<String, Row>,
    ) -> Result<DriftReport> {
        let mut resources = BTreeMap::new();
        for row in rows.values() {
            let status = if row.status != Status::Live || !row.retired.is_empty() {
                Drift::Interrupted
            } else if row.kind == ACTION
                || self.provider_of(row, &row.current.provider)?.observation()
                    == spelter_core::Observation::StateOnly
            {
                Drift::Skipped
            } else {
                self.current_drift(stack, stage, row).await?
            };
            resources.insert(row.id.clone(), status);
        }
        Ok(DriftReport { resources })
    }

    /// Reconstruct the deployed dependency graph. A group can repeat its
    /// bindings without executing the program only when each peer still
    /// reserves the same attributes at its recorded identity.
    fn repair_order(
        &self,
        stack: &str,
        stage: &str,
        rows: &BTreeMap<String, Row>,
        pending: BTreeSet<&String>,
    ) -> Result<(Vec<String>, Reservations)> {
        let ids: Vec<_> = pending.into_iter().collect();
        let indices: BTreeMap<_, _> = ids
            .iter()
            .copied()
            .enumerate()
            .map(|(i, id)| (id, i))
            .collect();
        let mut edges = vec![vec![]; ids.len()];
        let mut reverse = vec![vec![]; ids.len()];
        for (i, id) in ids.iter().enumerate() {
            for dep in &rows[*id].current.upstream {
                if let Some(&j) = indices.get(dep) {
                    edges[i].push(j);
                    reverse[j].push(i);
                }
            }
        }
        let (groups, _) = components(&edges, &reverse);
        let mut reserved = Reservations::new();
        let mut order = Vec::with_capacity(ids.len());
        // Edges point from consumers to suppliers.
        for group in groups.into_iter().rev() {
            if group.len() > 1 {
                let peers: BTreeSet<_> = group.iter().map(|&i| ids[i].clone()).collect();
                for id in &peers {
                    let row = &rows[id];
                    let attrs = stable(
                        self.providers,
                        &row.kind,
                        &row.current.provider,
                        identity(stack, stage, row),
                    )?;
                    let slot = Reservation {
                        instance: row.current.instance.clone(),
                        attrs,
                        peers: peers.clone(),
                    };
                    slot.check(
                        id,
                        row.current
                            .attrs
                            .as_ref()
                            .ok_or_else(|| Error::invalid("missing cycle attributes"))?,
                    )?;
                    reserved.insert(id.clone(), slot);
                }
                for id in &peers {
                    for link in &rows[id].links {
                        let source = &link.source;
                        if peers.contains(&source.resource)
                            && (source.path.is_empty()
                                || source
                                    .path
                                    .iter()
                                    .try_fold(&reserved[&source.resource].attrs, |v, key| {
                                        v.get(key)
                                    })
                                    .is_none())
                        {
                            return Err(Error::conflict(format!(
                                "{id} needs a late attribute in a cycle. Run deploy"
                            )));
                        }
                    }
                }
            }
            order.extend(group.into_iter().map(|i| ids[i].clone()));
        }
        Ok((order, reserved))
    }

    /// Reconcile missing or changed resources with the last *confirmed*
    /// inputs. Never evaluate new declarations, rerun actions, or rewrite
    /// stack outputs. Interrupted rows must be recovered by a deploy.
    pub async fn repair(&self, stack: &str, stage: &str) -> Result<DriftReport> {
        let lock = self.state.lock(stack, stage).await?;
        let token = lock.token().to_owned();
        lock.run(self.repair_locked(&token, stack, stage)).await
    }

    async fn repair_locked(&self, token: &str, stack: &str, stage: &str) -> Result<DriftReport> {
        let rows = self.rows(stack, stage).await?;
        let mut report = self.inspect_rows(stack, stage, &rows).await?;
        // An interrupted repair may have changed a dependency without
        // confirming its new value. Only a deploy can resume that stage.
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
                recover(&row.current.inputs, id)?;
                let provider = self.provider_of(row, &row.current.provider)?;
                if *status == Drift::Missing && !provider.recreate_missing() {
                    return Err(crate::engine::missing(id));
                }
                if provider.version() != row.current.version {
                    return Err(Error::conflict(format!(
                        "{id} needs a provider upgrade. Run deploy"
                    )));
                }
                pending.insert(id);
            }
        }
        // A healthy consumer can still need a new address when its producer
        // is recreated. Consider it in dependency order, writing only if a
        // referenced value actually changes.
        let mut consumers = BTreeMap::<&String, BTreeSet<&String>>::new();
        for (id, row) in &rows {
            if report.resources[id] != Drift::Skipped {
                for link in &row.links {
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
        // A state-only repair has neither the application nor authority to
        // regenerate private attributes. Stop before changing any producer.
        for &id in &pending {
            let row = &rows[id];
            if row.current.encrypted_attrs.is_some()
                || self
                    .provider_of(row, &row.current.provider)?
                    .generates_secrets()
            {
                return Err(Error::conflict(format!(
                    "{id} has private attributes. Run deploy --force to review the change"
                )));
            }
        }
        let (order, reserved) = self.repair_order(stack, stage, &rows, pending)?;
        let mut repaired = BTreeMap::new();
        let mut invalidated = BTreeSet::new();
        for id in order {
            if !report.resources[&id].needs_repair() && !invalidated.contains(&id) {
                continue;
            }
            let row = &rows[&id];
            let provider = self.provider_of(row, &row.current.provider)?;
            let identity = identity(stack, stage, row);
            let sealed = rewire(row, &rows, &repaired)?;
            if provider.version() != row.current.version {
                return Err(Error::conflict(format!(
                    "{id} needs a provider upgrade. Run deploy"
                )));
            }
            if provider.physical_key(identity, &sealed.props)?
                != provider.physical_key(identity, &row.current.inputs.props)?
            {
                return Err(Error::conflict(format!(
                    "{id} needs a replacement. Run deploy"
                )));
            }
            let inputs = recover(&sealed, &id)?;
            let observed = self.inspect(stack, stage, row).await?;
            match classify(row, observed.as_ref()) {
                Drift::Missing if !provider.recreate_missing() => {
                    return Err(crate::engine::missing(&id));
                }
                Drift::Unowned => {
                    return Err(Error::conflict(format!(
                        "{id} is no longer owned by this stage"
                    )));
                }
                Drift::Unchanged if !invalidated.contains(&id) && sealed == row.current.inputs => {
                    report.resources.insert(id, Drift::Unchanged);
                    continue;
                }
                _ => {}
            }
            if row.current.access.is_some() {
                let key = provider.physical_key(identity, &sealed.props)?;
                let access = crate::inspection::inspect(
                    provider,
                    &sealed,
                    &key,
                    row.current.destination.as_deref(),
                )
                .access;
                if !crate::inspection::same_statement(access.as_ref(), row.current.access.as_ref())
                {
                    return Err(Error::conflict(format!(
                        "{id} needs different permissions. Review a new plan"
                    )));
                }
            }
            let pending = start_update(row)?;
            if !invalidated.contains(&id) {
                self.state.put(token, stack, stage, &pending).await?;
            }
            let result = self
                .patiently(&id, || {
                    provider.apply(Apply {
                        adopting: false,
                        protected: row.protect,
                        previous: None,
                        identity,
                        inputs: &inputs,
                        prior: None,
                        attrs: observed.as_ref().map(|o| &o.attrs),
                    })
                })
                .await
                .with_context(|| format!("repairing {id}"))?;
            let attrs = plain_attrs(&row.kind, result)?;
            if let Some(slot) = reserved.get(&id) {
                slot.check(&id, &attrs)?;
            }
            let target = provider.physical_key(identity, &sealed.props)?;
            let access = crate::inspection::inspect(
                provider,
                &sealed,
                &target,
                row.current.destination.as_deref(),
            )
            .access;
            let live = step(
                Some(&pending),
                Transition::Confirm {
                    access,
                    recorded: spelter_core::Recorded {
                        links: row.links.clone(),
                        secret_inputs: row.current.secret_inputs.clone(),
                        destination: row.current.destination.clone(),
                        default_provider: row.default_provider,
                    },
                    encrypted_attrs: None,
                    inputs: sealed,
                    attrs: attrs.clone(),
                    upstream: row.current.upstream.clone(),
                    retain: row.retain,
                    protect: row.protect,
                },
            )?
            .unwrap();
            // Mark affected consumers before confirming the new address.
            // A crash or an unevaluable closure must never leave the old
            // input looking safe to replay on a later repair.
            for &consumer in consumers.get(&id).into_iter().flatten() {
                let target = &rows[consumer];
                if target.links.iter().any(|link| {
                    link.source.resource == id && changed_value(link, row, &attrs).is_some()
                }) && invalidated.insert(consumer.clone())
                {
                    self.state
                        .put(token, stack, stage, &start_update(target)?)
                        .await?;
                }
            }
            self.state.put(token, stack, stage, &live).await?;
            repaired.insert(id.clone(), attrs);
            report.resources.insert(id, Drift::Repaired);
        }
        Ok(report)
    }
}
