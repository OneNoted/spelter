use super::admit::More;
use super::{
    Amendment, Approver, Claims, Deployment, Engine, Event, Planned, approval, interrupted,
    naming_id, walk,
};
use crate::graph::{Graph, Reservations};
use crate::plan::{Action, Change, Decided, Disposition, Going, Plan};
use crate::resolve::{Attrs, Resolver};
use crate::seal::{known, seal_inputs, settled, settled_inputs};
use futures_util::future::LocalBoxFuture;
use serde_json::Value;
use spelter_core::{
    Apply, Attempt, Data, Document, Error, Identity, Observe, Opaque, Provider, Resource, Result,
    ResultExt, Row, Transition, Tree, Verdict, step,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

mod cleanup;
mod resource;

struct CyclePlan<'a> {
    document: &'a Document,
    changes: &'a [Change],
    decisions: &'a [Decided],
    reserved: &'a Reservations,
    approver: &'a dyn Approver,
}

struct Rows<'a> {
    writer: &'a dyn spelter_core::StateWriter,
    ledger: &'a approval::Ledger,
    engine: &'a Engine<'a>,
    stack: &'a str,
    stage: &'a str,
    rows: RefCell<BTreeMap<String, Row>>,
    claims: RefCell<Claims>,
    shown: BTreeSet<Going>,
    forgotten: BTreeSet<(String, String)>,
    named: BTreeMap<(String, String), Vec<Going>>,
    lost: BTreeSet<(Going, String)>,
    links: BTreeMap<String, Vec<spelter_core::InputLink>>,
}

fn shown(changes: &[Change]) -> BTreeSet<Going> {
    let mut shown = BTreeSet::new();
    for change in changes {
        for removal in &change.removals {
            if removal.disposition.deletes() {
                let own = removal.target.clone().unwrap_or(removal.instance.clone());
                shown.insert(Going::Object(removal.destination.clone(), own));
            }
        }
        shown.extend(change.going());
    }
    shown
}

fn forgotten(changes: &[Change]) -> BTreeSet<(String, String)> {
    changes
        .iter()
        .flat_map(|change| {
            change
                .removals
                .iter()
                .filter(|removal| removal.disposition == Disposition::Forget)
                .map(|removal| (change.id.clone(), removal.instance.clone()))
        })
        .collect()
}

fn lost(changes: &[Change]) -> BTreeSet<(Going, String)> {
    let mut lost = BTreeSet::new();
    for change in changes {
        for line in &change.lines {
            let crate::Line::Goes { generation, what } = line else {
                continue;
            };
            let (place, own) = change.generation(generation);
            match what {
                crate::Gone::Loses(loss) => {
                    lost.insert((Going::Object(place, own), loss.clone()));
                }
                crate::Gone::Object(object) => {
                    if let Some(loss) = &object.loses {
                        let at = object.destination.clone().or(place);
                        lost.insert((Going::Object(at, object.address.clone()), loss.clone()));
                    }
                }
                _ => {}
            }
        }
    }
    lost
}

fn named(changes: &[Change]) -> BTreeMap<(String, String), Vec<Going>> {
    let mut named: BTreeMap<(String, String), Vec<Going>> = BTreeMap::new();
    for change in changes {
        for (_, generation, loss) in change.losses() {
            if matches!(loss, Going::Object(..)) {
                named
                    .entry((change.id.clone(), generation.to_owned()))
                    .or_default()
                    .push(loss);
            }
        }
    }
    named
}

impl Engine<'_> {
    pub(super) async fn still_there(
        &self,
        id: &str,
        provider: &dyn Provider,
        place: Option<&str>,
        left: &[Going],
    ) -> Result<Vec<String>> {
        let mut here = Vec::new();
        let mut stays = Vec::new();
        for object in left {
            match object {
                Going::Object(at, address) if at.as_deref() == place => here.push(address.clone()),
                _ => stays.push(object.to_string()),
            }
        }
        if !here.is_empty() {
            let there = self.patiently(id, || provider.exists(place, &here)).await?;
            if there.len() != here.len() {
                return Err(Error::conflict(format!(
                    "{id} could not check every object the plan showed going. Plan again"
                )));
            }
            stays.extend(
                here.into_iter()
                    .zip(there)
                    .filter(|(_, there)| *there)
                    .map(|(address, _)| address),
            );
        }
        Ok(stays)
    }
}

impl Rows<'_> {
    async fn dispatch(
        &self,
        provider: &dyn Provider,
        effect: &approval::AuthorizedEffect,
        request: Apply<'_>,
    ) -> Result<Data> {
        let mut current = None;
        if effect.action == Action::Update
            && let Some(previous) = request.prior
            && provider.observation() != spelter_core::Observation::StateOnly
        {
            let target = Observe {
                identity: request.identity,
                props: &previous.inputs.props,
                attrs: Some(previous.attrs),
            };
            let generations = super::generations(self.rows.borrow().values(), None);
            let found = self.engine.providers.judged(
                provider.observe(target).await?,
                target,
                &generations,
            )?;
            let held = super::held_by(found.as_ref().map(|found| &found.verdict));
            current = found.filter(|found| found.verdict == Verdict::Ours);
            if current.is_none() {
                return Err(Error::conflict(format!(
                    "the update lost its target or ownership. {held}Plan again"
                )));
            }
        }
        let expected = current.as_ref().map(|found| &found.evidence);
        let request = Apply {
            expected: expected.or(request.expected),
            ..request
        };
        self.ledger.check(effect)?;
        let result = provider.apply(request).await?;
        self.ledger.record(effect.clone());
        Ok(result)
    }

    async fn ask_again(
        &self,
        provider: &dyn Provider,
        (id, generation): (&str, &str),
        (doing, own): (&str, &str),
        contents: &spelter_core::Contents,
        place: Option<&str>,
        deleting: bool,
    ) -> Result<()> {
        let now = Going::of(contents, place, own);
        let itself = Going::Object(place.map(str::to_owned), own.to_owned());
        let at = |inside: &spelter_core::Inside, address: &str| {
            let place = inside.destination.clone().or(place.map(str::to_owned));
            Going::Object(place, address.to_owned())
        };
        for wait in &contents.waits {
            if !self.shown.contains(&at(wait, &wait.address))
                && wait
                    .with
                    .iter()
                    .all(|with| self.shown.contains(&at(wait, with)))
            {
                let blocked = wait.with.first().map_or(own, String::as_str);
                return Err(Error::conflict(format!(
                    "{blocked} cannot be deleted while {} is still there. Plan again",
                    wait.address
                )));
            }
        }
        let changed: Vec<&str> = contents
            .objects
            .iter()
            .filter(|inside| {
                inside
                    .with
                    .iter()
                    .all(|with| self.shown.contains(&at(inside, with)))
                    && (inside.held.is_some()
                        || inside.loses.as_ref().is_some_and(|loss| {
                            !self
                                .lost
                                .contains(&(at(inside, &inside.address), loss.clone()))
                        }))
            })
            .map(|inside| inside.address.as_str())
            .collect();
        if !changed.is_empty() {
            return Err(Error::conflict(format!(
                "{doing} would now take {}, which gained data or a holder after the plan. Plan again",
                changed.join(", ")
            )));
        }
        let unshown: Vec<String> = now
            .iter()
            .filter(|(going, with)| {
                (!deleting || *going != itself)
                    && !self.shown.contains(going)
                    && with.iter().all(|with| self.shown.contains(with))
            })
            .map(|(going, _)| going.to_string())
            .collect();
        if !unshown.is_empty() {
            return Err(Error::conflict(format!(
                "{doing} would now also delete {}, which the plan did not show. Plan again",
                unshown.join(", ")
            )));
        }
        let now: BTreeSet<&Going> = now
            .iter()
            .filter(|(_, with)| with.iter().all(|with| self.shown.contains(with)))
            .map(|(going, _)| going)
            .collect();
        let left: Vec<Going> = self
            .named
            .get(&(id.to_owned(), generation.to_owned()))
            .into_iter()
            .flatten()
            .filter(|going| !now.contains(going))
            .cloned()
            .collect();
        if left.is_empty() {
            return Ok(());
        }
        let stays = self.engine.still_there(id, provider, place, &left).await?;
        if !stays.is_empty() {
            return Err(Error::conflict(format!(
                "{doing} would now leave {}, which the plan showed going with it. Plan again",
                stays.join(", ")
            )));
        }
        Ok(())
    }

    fn get(&self, id: &str) -> Option<Row> {
        self.rows.borrow().get(id).cloned()
    }

    fn recorded(&self, resource: &Resource) -> spelter_core::Recorded {
        spelter_core::Recorded {
            links: self.links[&resource.id].clone(),
            secret_inputs: resource.secret_inputs(),
            permission_text: crate::inspection::joined_in_permissions(resource),
            destination: self
                .claims
                .borrow()
                .destination(&resource.kind, &resource.provider),
            default_provider: self.engine.default_provider(resource),
        }
    }

    async fn record(&self, id: &str, transition: Transition) -> Result<Option<Row>> {
        if let Some(repair) = &self.engine.options.repair
            && let Transition::Confirm { attrs, .. } = &transition
        {
            let before = repair.rows();
            for (consumer, links) in &self.links {
                if links.iter().any(|link| {
                    link.source.resource == id
                        && crate::drift::select(Some(attrs), &link.source.path)
                            != crate::drift::recorded(before, &link.source)
                }) && let Some(row) = self.get(consumer)
                    && row.status() == spelter_core::Status::Live
                {
                    self.save(consumer, super::rewrite(&row)).await?;
                }
            }
        }
        self.save(id, transition).await
    }

    async fn save(&self, id: &str, transition: Transition) -> Result<Option<Row>> {
        let mut next = step(self.rows.borrow().get(id), transition)?;
        if let Some(row) = &mut next {
            self.ledger.checkpoint(row)?;
        }
        match &next {
            Some(row) => self
                .writer
                .put(row)
                .await
                .with_context(|| format!("saving the state of {id}"))?,
            None => self
                .writer
                .remove(id)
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

struct Doomed {
    row: Row,
    early: BTreeSet<String>,
    orphan: bool,
    upstream: BTreeSet<String>,
    circle: Vec<Gone>,
}

#[derive(Clone)]
struct Gone {
    id: String,
    instance: String,
    naming_id: Option<String>,
}

impl Engine<'_> {
    fn default_provider(&self, resource: &Resource) -> bool {
        resource.provider == Default::default() && self.providers.is_default(&resource.kind)
    }

    fn intent(
        &self,
        action: Action,
        resource: &Resource,
        previous: Option<&Row>,
        generation: Attempt,
        delete_first: bool,
    ) -> Transition {
        let on_removal = resource.on_removal;
        let protect = resource.protect;
        match previous {
            None => Transition::Create {
                default_provider: self.default_provider(resource),
                id: resource.id.clone(),
                kind: resource.kind.clone(),
                origin: self
                    .providers
                    .origin(&resource.kind, &resource.provider)
                    .map(str::to_owned),
                on_removal,
                protect,
                generation,
            },
            Some(row) if interrupted(row) => Transition::Resume {
                delete_first,
                generation,
                on_removal,
                protect,
            },
            Some(_) if action == Action::Run => Transition::Update {
                upstream: generation.upstream,
                protect,
            },
            Some(row) if row.current().instance() == generation.instance => Transition::Recreate {
                generation,
                on_removal,
                protect,
            },
            Some(_) => Transition::Replace {
                generation,
                delete_first,
                on_removal,
            },
        }
    }

    async fn reserve_peer(
        &self,
        (plan, i): (&CyclePlan<'_>, usize),
        (decision, action): (&Decided, Action),
        inputs: &spelter_core::Inputs<spelter_core::Seal>,
        prior: Option<&Row>,
        generations: &super::Generations,
    ) -> Result<Option<Row>> {
        if !matches!(action, Action::Create | Action::Adopt | Action::Replace) {
            return Ok(None);
        }
        let (document, resource) = (plan.document, &plan.document.resources[i]);
        let identity = Identity {
            stack: &document.stack,
            stage: &document.stage,
            id: &resource.id,
            instance: &decision.instance,
            naming_id: naming_id(prior, &decision.instance),
        };
        let provider = self.provider(&resource.kind, &resource.provider)?;
        let target = self
            .target(
                provider,
                identity,
                resource,
                &inputs.props,
                prior,
                decision.delete_first,
                generations,
                None,
            )
            .await?;
        if target.instance != decision.instance {
            return Err(Error::conflict(
                "a reserved identity changed after planning",
            ));
        }
        let planned = &plan.changes[i];
        if !planned.adopting
            && target
                .observed()
                .is_some_and(|found| found.verdict != Verdict::Ours)
        {
            let now = Change {
                adopting: true,
                ..planned.clone()
            };
            let more = More::Adopts;
            let amendment = Amendment {
                planned,
                now: &now,
                more,
            };
            if !plan.approver.amendment(amendment).await {
                return Err(more.refusal(planned, &now).context(resource.id.clone()));
            }
        }
        if prior
            .is_some_and(|row| row.current().instance() == decision.instance && interrupted(row))
        {
            return Ok(None);
        }
        let generation = Attempt {
            secret_inputs: resource.secret_inputs(),
            instance: decision.instance.clone(),
            naming_id: identity.naming_id.map(str::to_owned),
            provider: resource.provider.clone(),
            destination: provider.destination().await?,
            version: provider.version(),
            inputs: inputs.clone(),
            attrs: None,
            upstream: resource.upstream().into_iter().collect(),
        };
        let intent = self.intent(action, resource, prior, generation, decision.delete_first);
        step(prior, intent)
    }

    /// Put up what a circle needs to be there before its first member is written.
    async fn stand_in(
        &self,
        plan: &CyclePlan<'_>,
        rows: &Rows<'_>,
        group: &[usize],
        waiting: &[usize],
    ) -> Result<()> {
        for &i in waiting.iter().filter(|i| group.contains(i)) {
            let resource = &plan.document.resources[i];
            let provider = self.provider(&resource.kind, &resource.provider)?;
            let adopted = plan.decisions[i].adoption.is_some();
            let Some(row) = rows.get(&resource.id).filter(|_| !adopted) else {
                continue;
            };
            let effect = self.written(
                plan.document,
                resource,
                &plan.changes[i],
                &plan.decisions[i],
            )?;
            if let Some(effect) = effect {
                rows.ledger.check(&effect)?;
            }
            let identity = Identity {
                stack: rows.stack,
                stage: rows.stage,
                id: &resource.id,
                instance: row.current().instance(),
                naming_id: row.current().naming_id(),
            };
            let props = &row.current().inputs().props;
            self.patiently(&resource.id, || provider.stand_in(identity, props))
                .await
                .with_context(|| format!("putting up {} empty", resource.id))?;
        }
        Ok(())
    }

    fn started_inputs(
        &self,
        resource: &Resource,
        known: &spelter_core::Inputs<Opaque>,
        instance: &str,
    ) -> Result<spelter_core::Inputs<spelter_core::Seal>> {
        let mut veiled = seal_inputs(known, self.runtime, &resource.id, instance)?;
        veiled
            .given
            .retain(|_, given| settled(&given.allow).is_some() && settled(&given.wiring).is_some());
        settled_inputs(&veiled).ok_or_else(|| {
            Error::invalid(format!(
                "another resource uses the name of {} before it is written, and its props are still unknown then",
                resource.id
            ))
        })
    }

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
            let reservation = &plan.reserved[&resource.id];
            let (decision, action) = if decision.expect.is_some() {
                (decision, action)
            } else {
                let known = self.known_inputs(resource, &attrs.borrow(), plan.reserved);
                let result = self
                    .plan_resource(
                        plan.document,
                        resource,
                        prior,
                        resolver,
                        &known,
                        Some(reservation),
                        &super::generations(snapshot.values(), Some(plan.document)),
                    )
                    .await
                    .with_context(|| resource.id.clone())?;
                if result.decided.instance != decision.instance
                    || result.decided.delete_first != decision.delete_first
                    || !(action == result.change.action || result.change.action == Action::Noop)
                    || result.decided.expect.is_none() && !reservation.late
                {
                    return Err(Error::conflict(format!(
                        "{}: resolved inputs changed the binding cycle. Plan again",
                        resource.id
                    )));
                }
                if result.decided.expect.is_some() {
                    let settled = resolved.entry(i).or_insert(result);
                    (&settled.decided, settled.change.action)
                } else {
                    (decision, action)
                }
            };
            let inputs = match &decision.expect {
                Some(inputs) => inputs.clone(),
                None if reservation.awaited => {
                    let known = self.known_inputs(resource, &attrs.borrow(), plan.reserved);
                    let known = resolver.inputs(&resource.inputs, &known).await?;
                    self.started_inputs(resource, &known, &decision.instance)?
                }
                None => continue,
            };
            if let Some(row) = self
                .reserve_peer(
                    (plan, i),
                    (decision, action),
                    &inputs,
                    prior,
                    &super::generations(snapshot.values(), Some(plan.document)),
                )
                .await?
            {
                snapshot.insert(resource.id.clone(), row);
                changed = true;
            }
        }
        if changed {
            rows.writer.replace_rows(&snapshot).await?;
            rows.rows.replace(snapshot);
        }
        Ok(resolved)
    }

    pub(crate) async fn execute(
        &self,
        writer: &dyn spelter_core::StateWriter,
        plan: Plan,
        approver: &dyn Approver,
        ledger: &approval::Ledger,
    ) -> Result<Deployment> {
        crate::with_pass(0, self.execute_in_pass(writer, plan, approver, ledger)).await
    }

    async fn execute_in_pass(
        &self,
        writer: &dyn spelter_core::StateWriter,
        plan: Plan,
        approver: &dyn Approver,
        ledger: &approval::Ledger,
    ) -> Result<Deployment> {
        let Plan {
            stack,
            stage,
            selection,
            changes: planned,
            work,
            ..
        } = plan;
        let document = &work.document;
        let mut graph = Graph::new(document, self.providers)?;
        let secrets = self.secrets(document).await?;
        let pins = self.pin_secrets(&secrets)?;
        if let Some(name) = pins
            .keys()
            .chain(work.secret_pins.keys())
            .find(|name| pins.get(*name) != work.secret_pins.get(*name))
        {
            return Err(Error::conflict(format!(
                "secret {name} has changed since review. Plan again"
            )));
        }
        let resolver = Resolver {
            approved: None,
            program: self.program,
            imports: &work.imports,
            secrets: &secrets,
        };
        let mut checkpoint = work.migration.is_some();
        let mut initial = work.migration.map_or(work.rows, |m| m.rows);
        let built: BTreeMap<_, _> = (initial.iter())
            .map(|(id, row)| (id.clone(), row.links().to_vec()))
            .collect();
        if Claims::collect(self, document, &initial, &work.decided).await? != work.claims {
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
        let cycles = CyclePlan {
            document,
            changes: &planned,
            decisions: &work.decided,
            reserved: &work.reserved,
            approver,
        };
        for (i, _) in self.tied(document, &initial, &planned, &work.decided)? {
            let row = &initial[&document.resources[i].id];
            if row.status() == spelter_core::Status::Live
                && let Some(row) = step(Some(row), super::rewrite(row))?
            {
                initial.insert(row.id().to_owned(), row);
                checkpoint = true;
            }
        }
        for (i, resource) in document.resources.iter().enumerate() {
            if !work.reserved.contains_key(&resource.id) || deferred.contains(&graph.group(i)[0]) {
                continue;
            }
            let decision = &work.decided[i];
            let Some(inputs) = &decision.expect else {
                continue;
            };
            if let Some(row) = self
                .reserve_peer(
                    (&cycles, i),
                    (decision, planned[i].action),
                    inputs,
                    initial.get(&resource.id),
                    &super::generations(initial.values(), Some(document)),
                )
                .await?
            {
                initial.insert(resource.id.clone(), row);
                checkpoint = true;
            }
        }
        if checkpoint {
            for row in initial
                .values_mut()
                .filter(|row| selection.as_ref().is_none_or(|s| s.contains(row.id())))
            {
                ledger.checkpoint(row)?;
            }
        }
        if self.runtime.installing {
            let key = work.key.ok_or_else(crate::keys::invalid)?;
            if checkpoint {
                let mut archive = spelter_core::StateArchive::empty(&stack, &stage);
                archive.set_key(key);
                archive.rows = initial.clone();
                archive.outputs = work.outputs.clone();
                writer.replace_stage(&archive).await?;
            } else {
                writer.put_key(&key).await?;
            }
        } else if checkpoint {
            writer.replace_rows(&initial).await?;
        }
        let rows = Rows {
            writer,
            ledger,
            engine: self,
            stack: &stack,
            stage: &stage,
            rows: RefCell::new(initial),
            claims: RefCell::new(work.claims),
            shown: shown(&planned),
            forgotten: forgotten(&planned),
            named: named(&planned),
            lost: lost(&planned),
            links: document
                .resources
                .iter()
                .map(|r| (r.id.clone(), crate::drift::links(r)))
                .collect(),
        };
        let attrs: RefCell<Attrs> = RefCell::new(Attrs::new());
        let reported: RefCell<BTreeMap<String, Value>> = RefCell::new(BTreeMap::new());
        let done: RefCell<Vec<(String, Action)>> = RefCell::new(Vec::new());
        let failures: RefCell<Vec<Error>> = RefCell::new(Vec::new());

        let opening = self.opening(document, &graph, &work.reserved, &planned)?;
        for (user, used) in opening.after {
            graph.upstream[user].push(used);
            graph.downstream[used].push(user);
        }
        let waiting: Vec<usize> = opening.empty.into_keys().collect();
        let standing = futures_util::lock::Mutex::new(BTreeSet::new());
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
                            failures.borrow_mut().push(error);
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
            let (group, cycles, waiting, standing) = (graph.group(i), &cycles, &waiting, &standing);
            Box::pin(async move {
                let stood = async {
                    let mut standing = standing.lock().await;
                    if standing.insert(group[0]) {
                        let stood = self.stand_in(cycles, rows, group, waiting).await;
                        if stood.is_err() {
                            standing.remove(&group[0]);
                        }
                        return stood;
                    }
                    Ok(())
                };
                let stood = stood.await;
                let known = self.known_inputs(resource, &attrs.borrow(), reserved);
                let reservation = reserved.get(&resource.id);
                let (planned, decided) = settled
                    .as_ref()
                    .map_or((planned, decided), |p| (&p.change, &p.decided));
                let outcome = match stood {
                    Err(error) => Err(error),
                    Ok(()) => {
                        self.apply_resource(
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
                        .await
                    }
                };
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
                        failures.borrow_mut().push(error.context(&resource.id));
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
        walk(
            &graph,
            self.options.concurrency,
            |i| work.decided[i].takes.recheck,
            visit,
            skipped,
        )
        .await;

        let declared: BTreeSet<&str> = document
            .resources
            .iter()
            .map(|resource| resource.id.as_str())
            .collect();
        let mut failures = failures.into_inner();
        let mut done = done.into_inner();
        if failures.is_empty() {
            let mut doomed = Vec::new();
            for (id, row) in rows.rows.borrow().iter() {
                let orphan = !declared.contains(id.as_str());
                if orphan && selection.is_some() {
                    continue;
                }
                if !orphan && row.retired().is_empty() {
                    continue;
                }
                let mut upstream: BTreeSet<String> = row
                    .retired()
                    .iter()
                    .flat_map(|old| old.upstream().iter().cloned())
                    .collect();
                if orphan {
                    upstream.extend(row.current().upstream().iter().cloned());
                }
                upstream.remove(id);
                let links = built.get(id).map_or(row.links(), Vec::as_slice);
                doomed.push(Doomed {
                    row: row.clone(),
                    early: self.early(links, &upstream, &rows.rows.borrow()),
                    orphan,
                    upstream,
                    circle: Vec::new(),
                });
            }
            for change in planned.iter() {
                for first in &change.after {
                    if let Some(item) = doomed.iter_mut().find(|item| item.row.id() == first) {
                        item.upstream.insert(change.id.clone());
                    }
                }
            }
            self.delete_all(&rows, doomed, &mut done, &mut failures)
                .await;
        } else if selection.is_none() {
            let pending = rows
                .rows
                .borrow()
                .keys()
                .filter(|id| !declared.contains(id.as_str()))
                .count();
            if pending > 0 {
                failures.push(Error::msg(format!(
                    "{pending} resource(s) that are no longer declared were left in place because the deploy did not finish"
                )));
            }
        }
        if !failures.is_empty() {
            let conflict = failures
                .iter()
                .any(|e| e.kind() == spelter_core::ErrorKind::Conflict);
            let message = failures
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            return Err(if conflict {
                Error::conflict(message)
            } else {
                Error::msg(message)
            });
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
        if selection.is_none() {
            let recorded = crate::seal::recorded(document, &known(&outputs), self.runtime)?
                .ok_or_else(|| Error::msg("spelter bug: a stack output is still unknown"))?;
            if serde_json::to_string(&recorded)? != serde_json::to_string(&work.outputs)? {
                ledger.may_replace_outputs(&work.outputs)?;
                writer
                    .put_outputs(recorded.as_ref())
                    .await
                    .context("saving the stack outputs")?;
            }
        }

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
}
