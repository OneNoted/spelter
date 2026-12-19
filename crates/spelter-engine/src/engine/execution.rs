//! Execute the locked plan, persisting intent and confirmations around each operation.

use super::{
    Approver, Claims, Deployment, Engine, Event, Planned, approval, interrupted, known_inputs,
    naming_id, walk,
};
use crate::graph::{Graph, Reservations};
use crate::plan::{Action, Change, Decided, Disposition, Going, Plan};
use crate::resolve::{Attrs, Resolver};
use crate::seal::{known, seal, settled};
use futures_util::future::LocalBoxFuture;
use serde_json::Value;
use spelter_core::{
    Apply, Attempt, Data, Document, Error, Identity, Inputs, Observe, Provider, Resource, Result,
    ResultExt, Row, Sealed, Transition, Tree, step,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

mod cleanup;
mod resource;

/// The approved decisions that constrain a cycle when its external inputs arrive.
struct CyclePlan<'a> {
    document: &'a Document,
    changes: &'a [Change],
    decisions: &'a [Decided],
    reserved: &'a Reservations,
}

/// The rows of a stage while a deploy works on them.
struct Rows<'a> {
    repair: Option<&'a BTreeMap<String, Row>>,
    writer: &'a dyn spelter_core::StateWriter,
    guard: Option<&'a approval::Guard<'a>>,
    engine: &'a Engine<'a>,
    stack: &'a str,
    stage: &'a str,
    rows: RefCell<BTreeMap<String, Row>>,
    claims: RefCell<Claims>,
    /// What the plan showed going: every object it deletes, and every
    /// object and unseen thing it named going with one.
    shown: BTreeSet<Going>,
    /// The objects the plan named going with each generation it deletes
    /// or writes, by resource and generation.
    named: BTreeMap<(String, String), Vec<Going>>,
    lost: BTreeSet<(Going, String)>,
    links: BTreeMap<String, Vec<spelter_core::InputLink>>,
    secret_inputs: BTreeMap<String, BTreeSet<spelter_core::SecretUse>>,
}

/// What a plan showed going: each generation it deletes, at its address,
/// and what it named going with any of them. A deletion may take an object
/// that another deletion of the plan names, or that the plan deletes
/// itself, since it is said once, under the deletion that takes it most
/// directly.
fn shown(changes: &[Change]) -> BTreeSet<Going> {
    let mut shown = BTreeSet::new();
    for change in changes {
        for removal in &change.removals {
            if removal.disposition != Disposition::Retain {
                let own = removal.target.clone().unwrap_or(removal.instance.clone());
                shown.insert(Going::Object(removal.destination.clone(), own));
            }
        }
        shown.extend(change.going());
    }
    shown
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

/// The objects a plan named going with each generation, by resource and
/// generation.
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
    /// The only dispatch path for provider writes. Re-project the call on every
    /// retry, including its destination, physical key and sealed permissions.
    async fn dispatch(
        &self,
        provider: &dyn Provider,
        resource: &Resource,
        action: Action,
        delete_first: bool,
        inputs: &Inputs<spelter_core::Seal>,
        request: Apply<'_>,
    ) -> Result<Data> {
        // A target can disappear between the locked preflight and its
        // individual write, including while another resource is in flight.
        if action == Action::Update
            && let Some(previous) = request.prior
            && provider.observation() != spelter_core::Observation::StateOnly
        {
            let current = provider
                .observe(Observe {
                    identity: request.identity,
                    props: &previous.inputs.props,
                    attrs: Some(previous.attrs),
                })
                .await?;
            if !current.is_some_and(|object| object.is_ours()) {
                return Err(Error::conflict(
                    "the update lost its target or ownership. Plan again",
                ));
            }
        }
        let Some(guard) = self.guard else {
            return provider.apply(request).await;
        };
        let (effect, _) = approval::AuthorizedEffect::write(
            provider,
            provider.destination().await?,
            request.identity,
            resource,
            action,
            inputs,
            delete_first,
        )?;
        guard.check(&effect)?;
        let result = provider.apply(request).await?;
        guard.record(effect);
        Ok(result)
    }

    /// Refuse what `doing` would now delete, as `contents` reports it for
    /// the generation `generation` of the resource `id`, at `own` and its
    /// destination `place`, that the plan did not show: an object that
    /// goes only with others goes only if the plan showed each of them
    /// going, and the object at `own` is the one deleted or written
    /// itself when `deleting`. Refuse too what the plan named going with it
    /// that it no longer takes and that is still there: less than the plan
    /// showed only ever means gone already.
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
                // A deletion takes its own object; a write must not.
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
            secret_inputs: self.secret_inputs[&resource.id].clone(),
            permission_text: self.repair.map_or_else(
                || crate::inspection::joined_in_permissions(resource),
                |rows| rows[&resource.id].current().permission_text().clone(),
            ),
            destination: self
                .claims
                .borrow()
                .destination(&resource.kind, &resource.provider),
            default_provider: self.engine.default_provider(resource),
        }
    }

    /// Take one step in a resource's lifecycle and save the result. The
    /// caller does what the step stands for only after this returns.
    async fn record(&self, id: &str, transition: Transition) -> Result<Option<Row>> {
        // A consumer cannot look safe to replay if a repair changes its
        // source and crashes before the consumer is rewired.
        if let Some(before) = self.repair
            && let Transition::Confirm { attrs, .. } = &transition
        {
            for (consumer, links) in &self.links {
                if links.iter().any(|link| {
                    link.source.resource == id
                        && crate::drift::changed_value(link, &before[id], attrs).is_some()
                }) && let Some(row) = self.get(consumer)
                    && row.status() == spelter_core::Status::Live
                {
                    self.save(
                        consumer,
                        Transition::Update {
                            upstream: row.current().upstream().to_vec(),
                            protect: row.protect(),
                        },
                    )
                    .await?;
                }
            }
        }
        self.save(id, transition).await
    }

    async fn save(&self, id: &str, transition: Transition) -> Result<Option<Row>> {
        let mut next = step(self.rows.borrow().get(id), transition)?;
        if let (Some(guard), Some(row)) = (self.guard, &mut next) {
            guard.checkpoint(row)?;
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

/// A resource that must leave the cloud: one that is no longer declared,
/// or the replaced generations of one that is.
struct Doomed {
    row: Row,
    /// True for a resource that is no longer declared.
    orphan: bool,
    upstream: BTreeSet<String>,
}

impl Engine<'_> {
    fn default_provider(&self, resource: &Resource) -> bool {
        resource.provider == Default::default() && self.providers.is_default(&resource.kind)
    }

    /// Reservations and ordinary execution must persist the same intent.
    /// In particular, recreating a missing object keeps its name and drops
    /// its stale identity attributes before the service can return a new UID.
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

    /// Probe a peer before any member changes its wiring or deletes a generation.
    /// The caller checkpoints the entire group together before the first write.
    async fn reserve_peer(
        &self,
        document: &Document,
        resource: &Resource,
        decision: &Decided,
        action: Action,
        prior: Option<&Row>,
        generations: &super::Generations,
    ) -> Result<Option<Row>> {
        if !matches!(action, Action::Create | Action::Adopt | Action::Replace) {
            return Ok(None);
        }
        let identity = Identity {
            stack: &document.stack,
            stage: &document.stage,
            id: &resource.id,
            instance: &decision.instance,
            naming_id: naming_id(prior, &decision.instance),
        };
        let inputs = decision
            .expect
            .as_ref()
            .ok_or_else(|| Error::invalid("unknown inputs in binding cycle"))?;
        let provider = self.provider(&resource.kind, &resource.provider)?;
        // Probe every target before even one peer can change its wiring
        // or delete an old generation. Keep the per-write check as well.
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

    /// Re-evaluate only decisions that depended on late outputs. A change of
    /// identity would invalidate the other peers' plans, so stop the whole
    /// group before recording even one intent in that case.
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
            let (decision, action) = if decision.expect.is_some() {
                (decision, action)
            } else {
                let known = known_inputs(resource, &attrs.borrow(), plan.reserved);
                let result = self
                    .plan_resource(
                        plan.document,
                        resource,
                        prior,
                        resolver,
                        &known,
                        plan.reserved.get(&resource.id),
                        &super::generations(snapshot.values(), plan.document),
                    )
                    .await
                    .with_context(|| resource.id.clone())?;
                if result.decided.instance != decision.instance
                    || result.decided.delete_first != decision.delete_first
                    || !(action == result.change.action || result.change.action == Action::Noop)
                    || result.decided.expect.is_none()
                {
                    return Err(Error::conflict(format!(
                        "{}: resolved inputs changed the binding cycle. Plan again",
                        resource.id
                    )));
                }
                let settled = resolved.entry(i).or_insert(result);
                (&settled.decided, settled.change.action)
            };
            if let Some(row) = self
                .reserve_peer(
                    plan.document,
                    resource,
                    decision,
                    action,
                    prior,
                    &super::generations(snapshot.values(), plan.document),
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
        guard: Option<&approval::Guard<'_>>,
    ) -> Result<Deployment> {
        let Plan {
            stack,
            stage,
            selection,
            changes: planned,
            work,
            ..
        } = plan;
        if self.options.selection != selection {
            return Err(Error::conflict(
                "the resource selection changed since planning",
            ));
        }
        let document = &work.document;
        let repair = work.repair.then(|| work.rows.clone());
        let mut graph = if let Some(before) = &repair {
            Graph::recorded(document, before)?
        } else {
            Graph::new(document)?
        };
        let secrets = self.secrets(document).await?;
        self.pin_secrets(&secrets, Some(&work.secret_pins))?;
        let resolver = Resolver {
            approval: None,
            program: self.program,
            imports: &work.imports,
            secrets: &secrets,
        };
        let mut checkpoint = work.migration.is_some();
        let mut initial = work.migration.map_or(work.rows, |m| m.rows);
        // A provider can resolve identical props differently, for example
        // after changing directories. Check before even a migration writes.
        if Claims::collect(self, document, &initial, &work.decided).await? != work.claims {
            return Err(Error::conflict(
                "physical targets changed since planning. Plan again before applying",
            ));
        }
        // An in-memory plan may have waited for approval since observing
        // the retiring objects. A saved approval just replanned under lock.
        if guard.is_none() {
            self.check_removals(document, &initial, &planned).await?;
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
        for (i, resource) in document.resources.iter().enumerate() {
            if !work.reserved.contains_key(&resource.id) || deferred.contains(&graph.group(i)[0]) {
                continue;
            }
            if let Some(row) = self
                .reserve_peer(
                    document,
                    resource,
                    &work.decided[i],
                    planned[i].action,
                    initial.get(&resource.id),
                    &super::generations(initial.values(), document),
                )
                .await?
            {
                initial.insert(resource.id.clone(), row);
                checkpoint = true;
            }
        }
        if checkpoint && let Some(guard) = guard {
            for row in initial
                .values_mut()
                .filter(|row| selection.as_ref().is_none_or(|s| s.contains(row.id())))
            {
                guard.checkpoint(row)?;
            }
        }
        // A reservation or rename must commit with its reviewed key.
        if self.runtime.installing && !self.options.destroying {
            let key = work.key.ok_or_else(crate::keys::invalid)?;
            if checkpoint {
                let mut archive = spelter_core::StateArchive::empty(&stack, &stage);
                archive.set_key(key);
                archive.rows = initial.clone();
                archive.outputs = self.state.outputs(&stack, &stage).await?;
                writer.replace_stage(&archive).await?;
            } else {
                writer.put_key(&key).await?;
            }
        } else if checkpoint {
            writer.replace_rows(&initial).await?;
        }
        let rows = Rows {
            repair: repair.as_ref(),
            writer,
            guard,
            engine: self,
            stack: &stack,
            stage: &stage,
            rows: RefCell::new(initial),
            claims: RefCell::new(work.claims),
            shown: shown(&planned),
            named: named(&planned),
            lost: lost(&planned),
            secret_inputs: document
                .resources
                .iter()
                .map(|r| {
                    (
                        r.id.clone(),
                        repair.as_ref().map_or_else(
                            || r.secret_inputs(),
                            |rows| rows[&r.id].current().secret_inputs().clone(),
                        ),
                    )
                })
                .collect(),
            links: document
                .resources
                .iter()
                .map(|r| {
                    (
                        r.id.clone(),
                        repair.as_ref().map_or_else(
                            || crate::drift::links(r),
                            |rows| rows[&r.id].links().to_owned(),
                        ),
                    )
                })
                .collect(),
        };
        let attrs: RefCell<Attrs> = RefCell::new(Attrs::new());
        let reported: RefCell<BTreeMap<String, Value>> = RefCell::new(BTreeMap::new());
        let done: RefCell<Vec<(String, Action)>> = RefCell::new(Vec::new());
        let failures: RefCell<Vec<Error>> = RefCell::new(Vec::new());

        let cycles = CyclePlan {
            document,
            changes: &planned,
            decisions: &work.decided,
            reserved: &work.reserved,
        };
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
            Box::pin(async move {
                let known = known_inputs(resource, &attrs.borrow(), reserved);
                let reservation = reserved.get(&resource.id);
                let (planned, decided) = settled
                    .as_ref()
                    .map_or((planned, decided), |p| (&p.change, &p.decided));
                let outcome = self
                    .apply_resource(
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
                    .await;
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
        // Deletes come last, and only once everything declared is in
        // place: until then something may still point at what is doomed.
        if failures.is_empty() {
            let mut doomed = Vec::new();
            for (id, row) in rows.rows.borrow().iter() {
                let orphan = !declared.contains(id.as_str());
                if orphan && (selection.is_some() || work.repair) {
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
                doomed.push(Doomed {
                    row: row.clone(),
                    orphan,
                    upstream,
                });
            }
            // What lets go of an object another deletion takes goes first,
            // as if it depended on the one that takes it.
            for change in planned.iter() {
                for first in &change.after {
                    if let Some(item) = doomed.iter_mut().find(|item| item.row.id() == first) {
                        item.upstream.insert(change.id.clone());
                    }
                }
            }
            self.delete_all(&rows, doomed, &mut done, &mut failures)
                .await;
        } else if selection.is_none() && !work.repair {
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
            // Preserve a lost lock through concurrent resource diagnostics.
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
        // An output may be a secret. The record of it is sealed like
        // everything else in state; the caller still gets the value.
        if selection.is_none() && !work.repair {
            let recorded: Option<Sealed> = settled(&seal(&known(&outputs), self.runtime)?);
            writer
                .put_outputs(
                    recorded
                        .as_ref()
                        .filter(|_| !document.resources.is_empty() || !document.outputs.is_empty()),
                )
                .await
                .context("saving the stack outputs")?;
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
