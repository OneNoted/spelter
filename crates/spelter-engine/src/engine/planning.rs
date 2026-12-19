//! Resolve a declaration against a snapshot. Leave the live stage untouched.

use super::{
    Claims, Engine, Generations, Planned, action_result, can_settle, interrupted, known_inputs,
    naming_id, plain, walk,
};
use crate::graph::{Graph, Reservation, Reservations};
use crate::plan::{Action, Change, Decided, Diff, Line, Plan, Work, diff};
use crate::resolve::{Attrs, Resolver};
use crate::seal::{seal_inputs, settled, settled_inputs};
use futures_util::future::LocalBoxFuture;
use spelter_core::{
    Document, Error, Identity, Inputs, Opaque, Resource, Result, ResultExt, Row, Status, Step, Tree,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

impl crate::Removal {
    pub(super) fn generation<'a>(
        &self,
        row: &'a Row,
    ) -> Result<std::borrow::Cow<'a, spelter_core::Retired>> {
        use std::borrow::Cow;
        if self.instance == row.current().instance() {
            let first = self.disposition == crate::Disposition::BeforeReplacement;
            Ok(Cow::Owned(row.current().clone().retire(first)))
        } else {
            row.retired()
                .iter()
                .find(|old| old.instance() == self.instance)
                .map(Cow::Borrowed)
                .ok_or_else(|| Error::invalid("no such generation for cleanup"))
        }
    }
}

impl Engine<'_> {
    // Deletion can be last in the schedule. Discover a transfer before any
    // unrelated work starts or a delete intent invalidates the live state.
    pub(super) async fn check_removals(
        &self,
        document: &Document,
        rows: &BTreeMap<String, Row>,
        changes: &[Change],
    ) -> Result<()> {
        for change in changes {
            for removal in &change.removals {
                if removal.disposition == crate::Disposition::Retain {
                    continue;
                }
                let row = rows
                    .get(&change.id)
                    .ok_or_else(|| Error::invalid("no such resource for cleanup"))?;
                let old = removal.generation(row)?;
                // Ordinary cleanup can abandon an unconfirmed attempt without
                // touching a foreign object. Saved deletes check these too.
                if old.attrs().is_some() {
                    let removed = change.action == Action::Delete;
                    self.check_removal(document, row, &old, removed).await?;
                }
            }
        }
        Ok(())
    }

    pub(super) async fn check_removal(
        &self,
        document: &Document,
        row: &Row,
        old: &spelter_core::Retired,
        removed: bool,
    ) -> Result<()> {
        let provider = self.provider_of(row, old.provider())?;
        let identity = Identity {
            stack: &document.stack,
            stage: &document.stage,
            id: row.id(),
            instance: old.instance(),
            naming_id: old.naming_id(),
        };
        let live = self
            .patiently(row.id(), || {
                provider.observe(spelter_core::Observe {
                    identity,
                    props: old.props(),
                    attrs: old.attrs(),
                })
            })
            .await?;
        if live.is_some_and(|object| !object.is_ours()) {
            return Err(self.lost(row, removed));
        }
        Ok(())
    }

    /// A mandatory observation depends only on the confirmed generation.
    /// Authenticate private state in settle before reading those objects.
    fn observe_early(&self, row: &Row, resource: &Resource) -> Result<bool> {
        if resource.lookup || resource.kind == spelter_core::ACTION || !can_settle(row, resource) {
            return Ok(false);
        }
        let provider = self.provider_of(row, row.current().provider())?;
        Ok(provider.observation() == spelter_core::Observation::Always
            && row.current().attrs().is_some()
            && row.current().encrypted_attrs().is_none()
            && !provider.generates_secrets())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn plan_resource(
        &self,
        document: &Document,
        resource: &Resource,
        row: Option<&Row>,
        resolver: &Resolver<'_>,
        attrs: &Attrs,
        reservation: Option<&Reservation>,
        generations: &Generations,
    ) -> Result<Planned> {
        if let Some(row) = row
            && row.kind() != resource.kind
        {
            return Err(Error::invalid(format!(
                "it was deployed as {} and is now declared as {}; give the new resource a different ID",
                row.kind(),
                resource.kind
            )));
        }
        let inputs = resolver.inputs(&resource.inputs, attrs);
        let (inputs, checked) = if let Some(row) = row
            && self.observe_early(row, resource)?
        {
            // Complete both operations even if one fails. Resolving inputs
            // can own a build subprocess that must not be left running.
            let read = self.current_drift(&document.stack, &document.stage, row);
            let (inputs, drift) = futures_util::future::join(inputs, read).await;
            (inputs?, Some(drift?))
        } else {
            (inputs.await?, None)
        };
        // Compare in the current generation, then bind settled inputs to
        // the actual target once replacement and rollback are resolved.
        let reviewed = resolver.approval.and_then(|a| a.instance(&resource.id));
        let current = row
            .map(|r| r.current().instance())
            .or(reviewed)
            .unwrap_or(&resource.id);
        let pinned = resolver
            .approval
            .and_then(|a| a.inputs(&resource.id))
            .map(|inputs| {
                self.runtime.rebind(
                    &resource.id,
                    inputs.clone(),
                    reviewed.unwrap_or(current),
                    current,
                )
            })
            .transpose()?;
        let veiled = seal_inputs(
            &inputs,
            pinned
                .as_ref()
                .or_else(|| row.map(|row| row.current().inputs())),
            self.runtime,
            &resource.id,
            current,
        )?;
        let expect = |instance: &str| {
            settled_inputs(&veiled)
                .map(|inputs| self.runtime.rebind(&resource.id, inputs, current, instance))
                .transpose()
        };
        let identity = |instance| Identity {
            stack: &document.stack,
            stage: &document.stage,
            id: &resource.id,
            instance,
            naming_id: naming_id(row, instance),
        };
        // What the provider says about a change that turns out to do
        // nothing is not said.
        let notes = |action, notes: Vec<String>| -> Vec<Line> {
            if action == Action::Noop {
                return Vec::new();
            }
            notes.into_iter().map(Line::Note).collect()
        };
        let change = |action, conditional, diff: Diff, leftovers| Change {
            id: resource.id.clone(),
            kind: resource.kind.clone(),
            provider: resource.provider.clone(),
            destination: None,
            target: None,
            renamed_from: None,
            action,
            adopting: false,
            conditional,
            props: diff.props,
            grants: diff.grants,
            access: None,
            protect: None,
            on_removal: None,
            leftovers,
            removals: Vec::new(),
            lines: notes(action, diff.notes),
            after: Vec::new(),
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
                Some(row) => row.current().instance().to_owned(),
                None => self.runtime.random_hex(16)?,
            };
            let mut change = fresh(Action::Run);
            let mut attrs = Tree::Leaf(Opaque::Unknown);
            if let Some(row) = row.filter(|r| r.status() == Status::Live) {
                let difference = diff(row.current().inputs(), &veiled);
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
                    expect: expect(&instance)?,
                    instance,
                    delete_first: false,
                    takes: Default::default(),
                },
                attrs,
            });
        }
        let provider = self.provider(&resource.kind, &resource.provider)?;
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
                    expect: expect("lookup")?,
                    takes: Default::default(),
                },
                attrs,
            });
        }
        let mut delete_first = false;
        let mut replacement_notes = Vec::new();
        let mut change = match row {
            None => fresh(Action::Create),
            Some(row) if row.current().provider() != &resource.provider => {
                if row.protect() || resource.protect {
                    return Err(self.protected("replace"));
                }
                if !resource.on_removal.retains() {
                    self.provider_of(row, row.current().provider())?;
                }
                fresh(Action::Replace)
            }
            Some(row) if interrupted(row) => {
                fresh(if row.status() == Status::Pending(Step::Replace) {
                    // After dropping the retired row the deletion is done,
                    // but the replacement is still the same approved operation.
                    delete_first = row.retired().iter().any(|old| old.delete_first())
                        || resolver.approval.is_some_and(|plan| {
                            plan.delete_first(&resource.id, row.current().instance())
                        });
                    Action::Replace
                } else {
                    Action::Create
                })
            }
            Some(row) => {
                let current = identity(row.current().instance());
                let mut result = self
                    .settle(current, provider, row, &veiled, resource, checked)
                    .await?;
                let mut adopting = false;
                if result.action == Action::Create
                    && let Some(props) = settled(&veiled.props)
                {
                    let target = self
                        .target(
                            provider,
                            current,
                            resource,
                            &props,
                            Some(row),
                            false,
                            generations,
                            None,
                        )
                        .await?;
                    if target.observed.is_some() {
                        adopting = true;
                        // Taking over what stands there takes what a
                        // first create over it would.
                        let forecast = self.foresee(current, provider, &veiled, true).await?;
                        result.attrs = forecast.attrs;
                        result.diff.notes = forecast.notes;
                        result.diff.takes = forecast.takes;
                    }
                }
                if result.action != Action::Replace {
                    // A write that lands on the object takes what its
                    // provider foresaw; nothing else does.
                    let takes = std::mem::take(&mut result.diff.takes);
                    return Ok(Planned {
                        decided: Decided {
                            instance: row.current().instance().to_owned(),
                            delete_first: false,
                            expect: expect(row.current().instance())?,
                            takes: if super::contents::takes_anything(result.action) {
                                takes
                            } else {
                                Default::default()
                            },
                        },
                        change: Change {
                            adopting,
                            ..change(
                                result.action,
                                result.conditional,
                                result.diff,
                                row.retired().len(),
                            )
                        },
                        attrs: result.attrs,
                    });
                }
                if row.protect() || resource.protect {
                    return Err(self.protected("replace"));
                }
                delete_first = result.delete_first;
                replacement_notes = result.diff.notes.clone();
                change(Action::Replace, result.conditional, result.diff, 0)
            }
        };

        // The first pass of a cycle starts with the live identities. Once
        // a member needs replacement, reuse its new identity on every pass.
        let mut instance = match reservation {
            Some(r)
                if !row.is_some_and(|row| {
                    row.current().instance() == r.instance
                        && (!interrupted(row)
                            || super::keeps_credentials(provider)
                            || row.current().provider() != &resource.provider)
                }) =>
            {
                r.instance.clone()
            }
            _ => match resolver
                .approval
                .and_then(|approval| approval.instance(&resource.id))
            {
                Some(instance) => instance.to_owned(),
                None => self.runtime.random_hex(16)?,
            },
        };
        let candidate = identity(&instance);
        let mut takes = spelter_core::Contents::default();
        let attrs = if let Some(props) = settled(&veiled.props) {
            let target = self
                .target(
                    provider,
                    candidate,
                    resource,
                    &props,
                    row,
                    delete_first,
                    generations,
                    Some((&veiled, &replacement_notes)),
                )
                .await?;
            change.adopting = target.observed.as_ref().is_some_and(|o| !o.is_ours());
            if row.is_none() && target.observed.is_some() {
                change.action = Action::Adopt;
            }
            let forecast = self
                .foresee(
                    identity(&target.instance),
                    provider,
                    &veiled,
                    change.adopting,
                )
                .await?;
            instance = target.instance;
            // A create that lands on an object already there, or that has
            // the service act on another, takes what its write deletes; a
            // replacement makes a new object and takes nothing.
            if super::contents::takes_anything(change.action) {
                takes = forecast.takes;
                change.lines.extend(notes(change.action, forecast.notes));
            }
            forecast.attrs
        } else if row.is_some_and(|row| interrupted(row) || !row.retired().is_empty()) {
            // The address will decide which saved generation to resume.
            Tree::Leaf(Opaque::Unknown)
        } else {
            let forecast = self.foresee(candidate, provider, &veiled, false).await?;
            change.lines.extend(notes(change.action, forecast.notes));
            takes.recheck = forecast.takes.recheck;
            forecast.attrs
        };
        Ok(Planned {
            change,
            decided: Decided {
                expect: expect(&instance)?,
                instance,
                delete_first,
                takes,
            },
            attrs,
        })
    }

    /// Replan a binding component until every peer sees the generation
    /// that will actually be created. A change to a peer's wiring can itself
    /// require replacement. Ordinary resources take just one pass.
    #[allow(clippy::too_many_arguments)]
    async fn plan_group(
        &self,
        document: &Document,
        group: &[usize],
        rows: &BTreeMap<String, Row>,
        resolver: &Resolver<'_>,
        attrs: &RefCell<Attrs>,
        reserved: &mut Reservations,
        generations: &Generations,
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
                        generations,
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
                            &resource.provider,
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
        let runtime = self
            .stage_runtime(&document.stack, &document.stage, None)
            .await?;
        self.scoped(&runtime).plan_pinned(document, None).await
    }

    pub(super) async fn plan_pinned(
        &self,
        document: &Document,
        approval: Option<&crate::SavedPlan>,
    ) -> Result<Plan> {
        document.check()?;
        if let Some(selection) = &self.options.selection {
            selection.check(document)?;
        }
        self.check_targets(document)?;
        self.check_providers(document)?;
        let graph = Graph::new(document)?;
        let (saved, outputs) = self.read_stage(&document.stack, &document.stage).await?;
        // Compare with the original snapshot, before a rename or removal
        // can vacate an address that aliases a declared ID on disk.
        let declared: BTreeMap<_, _> = document
            .resources
            .iter()
            .map(|r| (r.id.to_ascii_lowercase(), &r.id))
            .collect();
        for old in saved.keys() {
            if let Some(&id) = declared.get(&old.to_ascii_lowercase())
                && old != id
            {
                return Err(Error::conflict(format!(
                    "declared ID {id:?} and saved ID {old:?} differ only in case"
                )));
            }
        }
        let migration = crate::rename::resolve(document, &saved, self.providers, self.runtime)?;
        if migration.is_some() && self.options.selection.is_some() {
            return Err(Error::invalid(
                "a rename or provider state upgrade requires a full deployment",
            ));
        }
        let rows = migration.as_ref().map_or(&saved, |m| &m.rows);
        if self.runtime.record.is_some() {
            self.check_missing_generators(document, rows)?;
        }
        let generations = &super::generations(rows.values(), document);
        let secrets = self.secrets(document).await?;
        let secret_pins =
            self.pin_secrets(&secrets, approval.map(crate::SavedPlan::secret_pins))?;
        let imports = crate::imports::read(document, self.state).await?;
        let reserved = RefCell::new(graph.reserve(document, rows, self, approval)?);
        let resolver = Resolver {
            approval,
            program: self.program,
            imports: &imports,
            secrets: &secrets,
        };

        let count = document.resources.len();
        let attrs: RefCell<Attrs> = RefCell::new(Attrs::new());
        let planned: RefCell<Vec<Option<(Change, Decided)>>> =
            RefCell::new((0..count).map(|_| None).collect());
        let problems: RefCell<Vec<Error>> = RefCell::new(Vec::new());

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
                    .plan_group(
                        document,
                        group,
                        rows,
                        resolver,
                        attrs,
                        &mut slots,
                        generations,
                    )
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
                        problems.borrow_mut().push(error);
                        false
                    }
                }
            })
        };
        walk(
            &graph,
            self.options.concurrency,
            |_| false,
            visit,
            |_, _| {},
        )
        .await;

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
            if let Some(row) = rows.get(&entry.0.id) {
                for path in self.runtime.unconfirmed_inputs(row)? {
                    entry.0.lines.push(Line::Note(format!(
                        "Secret at {path} was unverified before protection. Send its current value again."
                    )));
                }
            }
            changes.push(entry.0);
            decided.push(entry.1);
        }
        for (id, row) in rows {
            if self.options.selection.is_some() && !declared.contains(id.as_str()) {
                continue;
            }
            if !row.retain() {
                for old in row.retired() {
                    if let Err(error) = self.provider_of(row, old.provider()) {
                        problems.push(error);
                    }
                }
            }
            if declared.contains(id.as_str()) {
                continue;
            }
            if row.protect() {
                problems.push(self.protected("delete").context(id.clone()));
                continue;
            }
            if !row.retain()
                && let Err(error) = self.provider_of(row, row.current().provider())
            {
                problems.push(error);
            }
            changes.push(Change {
                id: id.clone(),
                kind: row.kind().to_owned(),
                provider: row.current().provider().clone(),
                destination: row.current().destination().map(ToOwned::to_owned),
                target: None,
                renamed_from: None,
                adopting: false,
                action: if row.retain() {
                    Action::Forget
                } else {
                    Action::Delete
                },
                conditional: false,
                props: Vec::new(),
                grants: Vec::new(),
                access: None,
                protect: None,
                on_removal: None,
                leftovers: 0,
                removals: Vec::new(),
                lines: Vec::new(),
                after: Vec::new(),
            });
        }
        if !problems.is_empty() {
            return Err(Error::invalid(summarize(problems)));
        }
        let claims = Claims::collect(self, document, rows, &decided).await?;
        for (index, change) in changes.iter_mut().enumerate() {
            let prior = rows.get(&change.id);
            change.target = match change.action {
                Action::Delete | Action::Forget => {
                    prior.and_then(|row| claims.address(row, row.current().instance()))
                }
                _ => claims.planned.get(&change.id).cloned(),
            };
            if let Some(resource) = document.resources.get(index)
                && !resource.lookup
                && resource.kind != spelter_core::ACTION
            {
                change.describe_generation(self.provider(&resource.kind, &resource.provider)?);
                change.protect = (resource.protect != prior.is_some_and(|r| r.protect()))
                    .then_some(resource.protect);
                change.on_removal = (resource.on_removal
                    != prior.map_or(spelter_core::OnRemoval::Delete, |r| r.on_removal()))
                .then_some(resource.on_removal);
            }
            if let Some(row) = prior {
                let successor = decided.get(index).map(|d| d.instance.as_str());
                let retain = document
                    .resources
                    .get(index)
                    .map_or(row.retain(), |r| r.on_removal.retains());
                let first = decided.get(index).is_some_and(|d| d.delete_first);
                change.removals = claims.removals(row, successor, retain, first);
                change.leftovers = row
                    .retired()
                    .iter()
                    .filter(|old| Some(old.instance()) != successor)
                    .count();
            }
            if change.destination.is_none() {
                change.destination = claims.destination(&change.kind, &change.provider);
            }
            // A reviewer tells two secrets apart, and sees what text one is
            // joined to, never its value.
            crate::inspection::name_secrets_in_grants(
                &mut change.grants,
                document.resources.get(index),
                rows.get(&change.id).map(|r| r.current()),
            );
            if change.kind == spelter_core::ACTION
                || matches!(change.action, Action::Read | Action::Noop | Action::Forget)
            {
                continue;
            }
            let previous = rows.get(&change.id).map(|r| r.current());
            let mut unresolved = false;
            let after = if change.action == Action::Delete {
                None
            } else if let Some(inputs) = decided[index].expect.as_ref() {
                let provider = self.provider(&change.kind, &change.provider)?;
                let target = change.target.as_deref().unwrap_or(&decided[index].instance);
                let description = crate::inspection::inspect(
                    provider,
                    inputs,
                    target,
                    change.destination.as_deref(),
                );
                // Content the provider names, such as a container image,
                // that this change replaces: a plan says so in words.
                if let Some(previous) = previous {
                    let before = crate::inspection::inspect(
                        provider,
                        previous.inputs(),
                        target,
                        change.destination.as_deref(),
                    );
                    let changed = description.artifacts.iter().filter(|(name, digest)| {
                        before
                            .artifacts
                            .get(*name)
                            .is_some_and(|old| old != *digest)
                    });
                    change
                        .lines
                        .extend(changed.map(|(name, _)| Line::Changed(name.clone())));
                }
                Some(crate::AccessReport::new(
                    &document.resources[index],
                    inputs,
                    &description,
                ))
            } else {
                unresolved = true;
                None
            };
            change.access = crate::AccessChange::compare(
                previous,
                after,
                unresolved,
                change.action == Action::Replace,
            );
        }
        // What goes with what the plan deletes. What is kept in the cloud
        // loses nothing.
        let problems = self
            .contents(document, rows, &claims, &decided, &mut changes)
            .await?;
        if !problems.is_empty() {
            return Err(Error::conflict(summarize(problems)));
        }
        for change in &mut changes {
            change.lines.sort_by_key(Line::order);
        }
        if let Some(selection) = &self.options.selection {
            selection.protect(document, rows, &changes)?;
        }
        self.check_removals(document, rows, &changes).await?;
        let reseal_outputs = match (&self.options.selection, &outputs) {
            (None, Some(tree)) => self
                .runtime
                .unconfirmed(tree, crate::seal::Location::Outputs)?,
            _ => Vec::new(),
        };
        Ok(Plan {
            reseal_outputs,
            stack: document.stack.clone(),
            stage: document.stage.clone(),
            selection: self.options.selection.clone(),
            changes,
            work: Work {
                key: self.runtime.record.clone(),
                installing: self.runtime.installing,
                initial_outputs: self.runtime.installing.then_some(outputs).flatten(),
                repair: false,
                claims,
                document: document.clone(),
                rows: saved,
                migration,
                imports,
                reserved: reserved.into_inner(),
                decided,
                secret_pins,
            },
        })
    }
}

/// The problems of a plan, one line for each different problem, naming
/// every resource that has it: five resources that miss the same
/// credential make one line, not five.
fn summarize(problems: Vec<Error>) -> String {
    let mut lines: Vec<(String, Vec<String>)> = Vec::new();
    for problem in problems {
        let mut contexts = problem.contexts();
        let (id, rest) = match contexts.next() {
            Some(id) => {
                let mut rest: Vec<&str> = contexts.collect();
                rest.push(problem.message());
                (Some(id.to_owned()), rest.join(": "))
            }
            None => (None, problem.message().to_owned()),
        };
        match lines.iter_mut().find(|(text, _)| *text == rest) {
            Some((_, ids)) => ids.extend(id),
            None => lines.push((rest, id.into_iter().collect())),
        }
    }
    // Resources are planned side by side, so the problems arrive in whatever
    // order they finished. The same mistakes must read the same every time.
    for (_, ids) in &mut lines {
        ids.sort();
    }
    lines.sort_by(|(a_text, a_ids), (b_text, b_ids)| (a_ids, a_text).cmp(&(b_ids, b_text)));
    lines
        .into_iter()
        .map(|(text, ids)| match ids.as_slice() {
            [] => text,
            ids => format!("{}: {text}", list(ids)),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `A`, `A and B`, `A, B and C`.
pub(super) fn list(items: &[impl AsRef<str>]) -> String {
    match items {
        [] => String::new(),
        [one] => one.as_ref().to_owned(),
        [init @ .., last] => format!(
            "{} and {}",
            init.iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>()
                .join(", "),
            last.as_ref()
        ),
    }
}

impl Engine<'_> {
    /// Refuse a program that declares a resource no provider manages,
    /// once for the whole program and before anything is planned or built.
    fn check_providers(&self, document: &Document) -> Result<()> {
        let mut missing: Vec<(&str, &spelter_core::ProviderConfig, Vec<&str>)> = Vec::new();
        for resource in &document.resources {
            if resource.kind == spelter_core::ACTION
                || self
                    .providers
                    .select(&resource.kind, &resource.provider)
                    .is_some()
            {
                continue;
            }
            match missing
                .iter_mut()
                .find(|(kind, config, _)| *kind == resource.kind && **config == resource.provider)
            {
                Some((_, _, ids)) => ids.push(&resource.id),
                None => missing.push((&resource.kind, &resource.provider, vec![&resource.id])),
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let mut lines = Vec::new();
        let mut local = Vec::new();
        for (kind, config, ids) in missing {
            let ids = list(&ids);
            match &config.name {
                Some(name) => lines.push(format!(
                    "{ids}: missing {}provider configuration {name:?} for {kind}",
                    if config.local { "local " } else { "" }
                )),
                None if config.local => local.push(format!("{kind} ({ids})")),
                None => lines.push(format!("{ids}: this program has no provider for {kind}")),
            }
        }
        // Every local kind at once, with what to do about them.
        if !local.is_empty() {
            lines.push(format!(
                "no local provider for {}. {}",
                list(&local),
                (self.options.advise)(&crate::Advice::LocalProviders)
            ));
        }
        Err(Error::invalid(lines.join("\n")))
    }
}
