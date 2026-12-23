use super::{
    Claims, Engine, Generations, NOT_CONFIRMED, OCCUPANT_STAYS, Planned, Standing, action_result,
    can_settle, interrupted, naming_id, plain, walk,
};
use crate::graph::{Graph, Reservation, Reservations};
use crate::plan::{Action, Change, Decided, Diff, Line, Plan, Work, diff};
use crate::resolve::{Attrs, Resolver};
use crate::seal::{seal_inputs, settled, settled_inputs};
use futures_util::future::LocalBoxFuture;
use spelter_core::{
    Document, Error, Identity, Inputs, Opaque, Resource, Result, ResultExt, Row, Status, Step,
    Tree, Verdict,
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
    pub(super) async fn check_removals(
        &self,
        document: &Document,
        rows: &BTreeMap<String, Row>,
        changes: &mut [Change],
    ) -> Result<()> {
        let generations = super::generations(rows.values(), Some(document));
        for change in changes {
            let mut forgotten = Vec::new();
            for (index, removal) in change.removals.iter().enumerate() {
                if !removal.disposition.deletes() {
                    continue;
                }
                let row = rows
                    .get(&change.id)
                    .ok_or_else(|| Error::invalid("no such resource for cleanup"))?;
                let old = removal.generation(row)?;
                match self.standing(document, row, &old, &generations).await? {
                    Standing::Recorded(found) if found.elsewhere() && old.attrs().is_some() => {
                        let removed = change.action == Action::Delete;
                        return Err(self.lost(row, removed, Some(&found.verdict)));
                    }
                    Standing::Recorded(found) if found.elsewhere() => {
                        forgotten.push((index, NOT_CONFIRMED));
                    }
                    Standing::Gone { occupant: Some(_) } => forgotten.push((index, OCCUPANT_STAYS)),
                    _ => {}
                }
            }
            for (index, note) in forgotten {
                change.removals[index].disposition = crate::Disposition::Forget;
                let note = Line::Note(note.into());
                if !change.lines.contains(&note) {
                    change.lines.push(note);
                }
            }
            let current = change.removals.last().map(|removal| removal.disposition);
            if change.action == Action::Delete && current == Some(crate::Disposition::Forget) {
                change.action = Action::Forget;
                change.access = None;
            }
        }
        Ok(())
    }

    pub(super) async fn standing(
        &self,
        document: &Document,
        row: &Row,
        old: &spelter_core::Retired,
        generations: &Generations,
    ) -> Result<Standing> {
        let provider = self.provider_of(row, old.provider())?;
        let request = spelter_core::Observe {
            identity: Identity {
                stack: &document.stack,
                stage: &document.stage,
                id: row.id(),
                instance: old.instance(),
                naming_id: old.naming_id(),
            },
            props: old.props(),
            attrs: old.attrs(),
        };
        let live = self
            .patiently(row.id(), || provider.observe(request))
            .await?;
        self.providers.standing(live, request, generations)
    }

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
            let read = self.current_drift((&document.stack, &document.stage), row, generations);
            let (inputs, drift) = futures_util::future::join(inputs, read).await;
            (inputs?, Some(drift?))
        } else {
            (inputs.await?, None)
        };
        let approved = resolver.approved.and_then(|steps| steps.get(&resource.id));
        let current = row.map_or(resource.id.as_str(), |r| r.current().instance());
        let veiled = seal_inputs(&inputs, self.runtime, &resource.id, current)?;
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
                    adoption: None,
                    expect: expect(&instance)?,
                    instance,
                    delete_first: false,
                    takes: Default::default(),
                    there: false,
                },
                attrs,
            });
        }
        let provider = self.checked_provider(resource)?;
        if resource.lookup {
            if row.is_some() {
                return Err(Error::invalid(
                    "this ID is still managed by the stack. Retain it and remove the declaration before using a lookup",
                ));
            }
            let mut change = fresh(Action::Read);
            let attrs = match settled(&veiled.props) {
                Some(props) => {
                    let found = self.lookup(provider, identity("lookup"), &props).await?;
                    change.lines = notes(Action::Read, found.notes);
                    plain(&found.attrs)
                }
                None => Tree::Leaf(Opaque::Unknown),
            };
            return Ok(Planned {
                change,
                decided: Decided {
                    adoption: None,
                    instance: "lookup".into(),
                    delete_first: false,
                    expect: expect("lookup")?,
                    takes: Default::default(),
                    there: false,
                },
                attrs,
            });
        }
        let mut adoption = None;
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
                    delete_first = approved.is_some_and(|step| {
                        step.instance == row.current().instance() && step.delete_first
                    });
                    Action::Replace
                } else {
                    Action::Create
                })
            }
            Some(row) => {
                let current = identity(row.current().instance());
                let mut result = self
                    .settle(
                        (current, provider),
                        row,
                        (&veiled, resource),
                        checked,
                        generations,
                    )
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
                    if let Some(found) = target.observed() {
                        adoption = Some(found.attrs.clone());
                        adopting = true;
                        let forecast = self.foresee(current, provider, &veiled, true).await?;
                        result.attrs = forecast.attrs;
                        result.diff.notes = forecast.notes;
                        result.diff.takes = forecast.takes;
                    }
                }
                if row.current().permission_text().is_empty()
                    && !row.current().secret_inputs().is_empty()
                    && !crate::inspection::joined_in_permissions(resource).is_empty()
                {
                    result
                        .diff
                        .notes
                        .push("The previous permission text was not recorded.".into());
                }
                if result.action != Action::Replace {
                    let takes = std::mem::take(&mut result.diff.takes);
                    return Ok(Planned {
                        decided: Decided {
                            adoption,
                            instance: row.current().instance().to_owned(),
                            delete_first: false,
                            expect: expect(row.current().instance())?,
                            takes: if super::contents::takes_anything(result.action) {
                                takes
                            } else {
                                Default::default()
                            },
                            there: adopting || result.action != Action::Create,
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
                if self.options.repair.is_some() {
                    return Err(Error::conflict(
                        "repairing it needs a replacement. Run deploy",
                    ));
                }
                if row.protect() || resource.protect {
                    return Err(self.protected("replace"));
                }
                delete_first = result.delete_first;
                replacement_notes = result.diff.notes.clone();
                change(Action::Replace, result.conditional, result.diff, 0)
            }
        };

        let mut instance = match (approved, reservation) {
            (Some(step), _) => step.instance.clone(),
            (None, Some(r))
                if !row.is_some_and(|row| {
                    row.current().instance() == r.instance
                        && (!interrupted(row)
                            || super::keeps_credentials(provider)
                            || row.current().provider() != &resource.provider)
                }) =>
            {
                r.instance.clone()
            }
            _ => self.runtime.random_hex(16)?,
        };
        let candidate = identity(&instance);
        let mut takes = spelter_core::Contents::default();
        let mut there = false;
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
            delete_first |= target.delete_first;
            there = target.observed().is_some();
            adoption = target
                .observed()
                .filter(|found| found.verdict != Verdict::Ours)
                .map(|found| found.attrs.clone());
            change.adopting = adoption.is_some();
            if row.is_none() && change.adopting {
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
            if super::contents::takes_anything(change.action) {
                takes = forecast.takes;
                change.lines.extend(notes(change.action, forecast.notes));
            } else if change.action == Action::Replace && !delete_first {
                takes = forecast.takes;
            }
            forecast.attrs
        } else if row.is_some_and(|row| interrupted(row) || !row.retired().is_empty()) {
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
                adoption,
                expect: expect(&instance)?,
                instance,
                delete_first,
                takes,
                there,
            },
            attrs,
        })
    }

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
                let known = self.known_inputs(resource, &attrs.borrow(), reserved);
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
                        );
                        slot.instance.clone_from(&plan.decided.instance);
                        changed = true;
                    }
                }
                let known = Rc::new(plan.attrs.clone());
                attrs.borrow_mut().insert(resource.id.clone(), known);
                plans.push(plan);
            }
            if !changed {
                return Ok(plans);
            }
        }
        let members = group.iter().map(|&i| document.resources[i].id.as_str());
        Err(Error::conflict(format!(
            "a new name for one of {} leads back to a new name for itself, so this circle cannot be planned. Take one of the references between them out, deploy, and put it back",
            Vec::from_iter(members).join(", ")
        )))
    }

    pub async fn plan(&self, document: &Document) -> Result<Plan> {
        document.check()?;
        self.check_key(document)?;
        let runtime = self
            .stage_runtime(&document.stack, &document.stage, None)
            .await?;
        self.scoped(&runtime).plan_pinned(document, None).await
    }

    pub(crate) async fn plan_pinned(
        &self,
        document: &Document,
        approved: Option<&BTreeMap<String, Decided>>,
    ) -> Result<Plan> {
        crate::in_pass(self.plan_in_pass(document, approved)).await
    }

    async fn plan_in_pass(
        &self,
        document: &Document,
        approved: Option<&BTreeMap<String, Decided>>,
    ) -> Result<Plan> {
        if self.options.repair.is_none() {
            document.check()?;
        }
        if let Some(selection) = &self.options.selection {
            selection.check(document)?;
        }
        self.check_targets(document)?;
        self.check_providers(document)?;
        let graph = Graph::new(document, self.providers)?;
        let (saved, outputs) = self.read_stage(&document.stack, &document.stage).await?;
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
        let migration = match self.options.repair {
            Some(_) => None,
            None => crate::rename::resolve(document, &saved, self.providers, self.runtime)?,
        };
        if migration.is_some() && self.options.selection.is_some() {
            return Err(Error::invalid(
                "a rename or provider state upgrade requires a full deployment",
            ));
        }
        let rows = migration.as_ref().map_or(&saved, |m| &m.rows);
        if self.runtime.record.is_some() {
            self.check_missing_generators(document, rows)?;
        }
        let generations = &super::generations(rows.values(), Some(document));
        let secrets = self.secrets(document).await?;
        let secret_pins = self.pin_secrets(&secrets)?;
        let imports = crate::imports::read(document, self.state).await?;
        let reserved = RefCell::new(graph.reserve(document, rows, self)?);
        let resolver = Resolver {
            approved,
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
        let walked = walk(
            &graph,
            self.options.concurrency,
            |_| false,
            visit,
            |_, _| {},
        );
        let partial = self.options.selection.is_some();
        let named: BTreeSet<&str> = document.resources.iter().map(|r| r.id.as_str()).collect();
        let place = (document.stack.as_str(), document.stage.as_str());
        let by_hand = self.by_hand(place, rows, |row| !partial || named.contains(row.id()));
        let (_, by_hand) = futures_util::future::join(walked, by_hand).await;

        let mut open = BTreeMap::<String, BTreeSet<String>>::new();
        for (resource, planned) in document.resources.iter().zip(planned.borrow().iter()) {
            if (planned.as_ref()).is_none_or(|(_, decided)| decided.expect.is_some()) {
                continue;
            }
            let known = self.known_inputs(resource, &attrs.borrow(), &reserved.borrow());
            for wanted in crate::graph::taken(resource) {
                let found = known.get(&wanted.resource);
                let found = found.map(|found| crate::resolve::pick(found, &wanted.path));
                if found.is_none_or(|found| crate::resolve::has_unknown(&found)) {
                    let path = [std::slice::from_ref(&wanted.resource), &wanted.path[..]];
                    let names = open.entry(resource.id.clone()).or_default();
                    names.insert(path.concat().join("."));
                }
            }
        }
        let (mut attrs, reserved) = (attrs.into_inner(), reserved.into_inner());
        let leaves = match approved {
            Some(_) => self.leaves(document, &resolver, &attrs).await,
            None => None,
        };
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
            let source = entry.0.renamed_from.as_ref().unwrap_or(&entry.0.id);
            if let Some(row) = saved
                .get(source)
                .filter(|_| entry.0.action == Action::Update)
                && let Some(provider) = self.providers.select(row.kind(), row.current().provider())
                && provider.version() > row.current().version()
            {
                let (to, kind) = (provider.version(), row.kind());
                let generic = format!("brings it up to version {to} of the {kind} provider");
                let note = provider.upgrade(row.current().version()).unwrap_or(generic);
                entry.0.lines.push(Line::Note(note));
            }
            changes.push(entry.0);
            decided.push(entry.1);
        }
        if problems.is_empty() {
            let (mut seen, mut readers) = (BTreeSet::new(), BTreeSet::new());
            loop {
                let tied = self.tied(document, rows, &changes, &decided)?;
                let tied = tied.into_iter().find(|(i, _)| seen.insert(*i));
                let reader = || Some((readers.pop_first()?, Vec::new()));
                let Some((i, made)) = tied.or_else(reader) else {
                    break;
                };
                let resource = &document.resources[i];
                if changes[i].action == Action::Noop || changes[i].conditional {
                    let row = match rows.get(&resource.id) {
                        Some(row) if !made.is_empty() => {
                            spelter_core::step(Some(row), super::rewrite(row))?
                        }
                        row => row.cloned(),
                    };
                    let known = self.known_inputs(resource, &attrs, &reserved);
                    let again = self.plan_resource(
                        document,
                        resource,
                        row.as_ref(),
                        &resolver,
                        &known,
                        reserved.get(&resource.id),
                        generations,
                    );
                    let again = again.await.with_context(|| resource.id.clone())?;
                    (changes[i], decided[i]) = (again.change, again.decided);
                    let before = attrs.insert(resource.id.clone(), Rc::new(again.attrs));
                    if before != attrs.get(&resource.id).cloned() {
                        readers.extend(&graph.downstream[i]);
                    }
                }
                if changes[i].action == Action::Update && !made.is_empty() {
                    let (are, one) = match made.len() {
                        1 => ("is", "one"),
                        _ => ("are", "ones"),
                    };
                    changes[i].lines.push(Line::Note(format!(
                        "is written again, since {} {are} made again and it is still tied to the {one} before",
                        made.join(" and ")
                    )));
                }
            }
            let opening = self.opening(document, &graph, &reserved, &changes)?;
            for (i, users) in opening
                .empty
                .into_iter()
                .filter(|(i, _)| !decided[*i].there)
            {
                let uses = if users.len() == 1 { "uses" } else { "use" };
                changes[i].lines.push(Line::Note(format!(
                    "goes up empty first, since {} {uses} its name before it is there",
                    users.join(" and ")
                )));
            }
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
            let resource = document.resources.get(index);
            let previous = prior.map(|r| r.current());
            let before = previous.map(|old| crate::inspection::previous_access(old, resource));
            crate::inspection::name_secrets_in_grants(
                &mut change.grants,
                resource,
                before.as_ref(),
            );
            if change.kind == spelter_core::ACTION
                || matches!(change.action, Action::Read | Action::Noop | Action::Forget)
            {
                continue;
            }
            let mut unresolved = None;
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
                unresolved = Some(document.resources[index].secret_inputs());
                None
            };
            change.access = crate::AccessChange::compare(
                before,
                after,
                unresolved,
                change.action == Action::Replace,
            );
        }
        self.check_removals(document, rows, &mut changes).await?;
        let mut problems = self
            .contents(document, rows, &claims, &decided, &mut changes)
            .await?;
        let by_hand = by_hand?;
        problems.extend(super::by_hand::blocked(&by_hand, &changes));
        if !problems.is_empty() {
            return Err(Error::conflict(summarize(problems)));
        }
        for change in &mut changes {
            change.lines.sort_by_key(Line::order);
        }
        if let Some(selection) = &self.options.selection {
            selection.protect(document, rows, &changes)?;
        }
        Ok(Plan {
            stack: document.stack.clone(),
            stage: document.stage.clone(),
            selection: self.options.selection.clone(),
            changes,
            by_hand: super::by_hand::findings(by_hand),
            first_key: self.runtime.installing && (!saved.is_empty() || outputs.is_some()),
            work: Work {
                key: self.runtime.record.clone(),
                claims,
                document: document.clone(),
                rows: saved,
                outputs,
                leaves,
                open,
                migration,
                imports,
                reserved,
                decided,
                secret_pins,
            },
        })
    }

    /// What is there and tied to an object that is made again here, by the index of its
    /// resource and with the objects.
    pub(super) fn tied<'a>(
        &self,
        document: &'a Document,
        rows: &BTreeMap<String, Row>,
        changes: &[Change],
        decided: &[Decided],
    ) -> Result<Vec<(usize, Vec<&'a str>)>> {
        let mut made = Vec::new();
        for (i, resource) in document.resources.iter().enumerate() {
            if matches!(changes[i].action, Action::Create | Action::Replace) && !decided[i].there {
                let provider = self.provider(&resource.kind, &resource.provider)?;
                made.push((resource.id.as_str(), provider));
            }
        }
        let mut tied = Vec::new();
        for (id, row) in rows {
            let uses = |made: &str| row.links().iter().any(|link| link.source.resource == made);
            let used = made.iter().filter(|(made, _)| uses(made));
            let used = used.filter(|(_, provider)| provider.ties(row.kind()));
            let used: Vec<&str> = used.map(|(made, _)| *made).collect();
            if used.is_empty() {
                continue;
            }
            match document.resources.iter().position(|r| r.id == *id) {
                Some(i) if matches!(changes[i].action, Action::Noop | Action::Update) => {
                    tied.push((i, used));
                }
                None if self.options.selection.is_some() => {
                    return Err(Error::conflict(format!(
                        "cannot make {} again while {id}, which has to be written again with it, is outside the selection. Include it or deploy the full stack",
                        used.join(" and ")
                    )));
                }
                _ => {}
            }
        }
        Ok(tied)
    }

    /// Which members of a circle go up empty before the first is written, by index and
    /// with those that need them there, and which others are written before whom.
    pub(super) fn opening<'a>(
        &self,
        document: &'a Document,
        graph: &Graph,
        reserved: &Reservations,
        changes: &[Change],
    ) -> Result<Opening<'a>> {
        let all = &document.resources;
        let mut left: BTreeSet<usize> = (0..all.len())
            .filter(|&i| reserved.contains_key(&all[i].id))
            .collect();
        let mut needs = Vec::new();
        for &used in &left {
            if !matches!(changes[used].action, Action::Create | Action::Replace) {
                continue;
            }
            let provider = self.provider(&all[used].kind, &all[used].provider)?;
            needs.extend(left.iter().copied().filter_map(|user| {
                let written = changes[user].action != Action::Noop || changes[user].conditional;
                let names = reserved[&all[user].id].early.contains(&all[used].id);
                (written && names && provider.ties(&all[user].kind)).then_some((user, used))
            }));
        }
        let mut empty = BTreeMap::new();
        while !left.is_empty() {
            let missing = |&&(user, used): &&(usize, usize)| {
                left.contains(&user) && left.contains(&used) && !empty.contains_key(&used)
            };
            let first = left.iter().copied().find(|i| {
                !graph.upstream[*i].iter().any(|j| left.contains(j))
                    && !needs.iter().filter(missing).any(|(user, _)| user == i)
            });
            if let Some(first) = first {
                left.remove(&first);
                continue;
            }
            let Some(&(_, next)) = needs.iter().find(missing) else {
                return Err(Error::msg("spelter bug: a circle without a first member"));
            };
            let users = needs
                .iter()
                .filter(missing)
                .filter(|(_, used)| *used == next);
            let users = users.map(|&(user, _)| all[user].id.as_str()).collect();
            empty.insert(next, users);
        }
        needs.retain(|(_, used)| !empty.contains_key(used));
        Ok(Opening {
            empty,
            after: needs,
        })
    }

    async fn leaves(
        &self,
        document: &Document,
        resolver: &Resolver<'_>,
        attrs: &Attrs,
    ) -> Option<Option<spelter_core::Sealed>> {
        let mut values = BTreeMap::new();
        for (name, expr) in &document.outputs {
            values.insert(name.clone(), resolver.resolve(expr, attrs).await.ok()?);
        }
        crate::seal::recorded(document, &Tree::Map(values), self.runtime).ok()?
    }
}

pub(super) struct Opening<'a> {
    pub empty: BTreeMap<usize, Vec<&'a str>>,
    /// Each with one that is written before it.
    pub after: Vec<(usize, usize)>,
}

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
