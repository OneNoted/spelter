//! What goes with a generation that a plan deletes: reported by its
//! provider while planning, decided here against what the plan keeps and
//! what the program said, and said under the change.
//!
//! A provider only reports. The engine refuses a plan that would delete,
//! along with something it deletes, an object the plan keeps, and one that
//! would delete what the stack never declared, or what could not be read,
//! unless the program said on the resource that it may go with whatever it
//! holds ([`OnRemoval::Destroy`]). Objects are matched by exact address at
//! the destination.

use super::{Claims, Engine, naming_id};
use crate::plan::{Action, Change, Decided, Gone, Line};
use crate::{Advice, Disposition};
use spelter_core::{
    Contained, Document, Error, Identity, Observe, OnRemoval, ProviderConfig, Result, Row,
};
use std::collections::{BTreeMap, BTreeSet};

/// An address at a destination.
type Place = (Option<String>, String);

/// What the plan keeps at an address, and how.
struct Kept {
    id: String,
    declared: bool,
}

/// A generation the plan deletes, and what its provider says goes with it.
struct Deleting {
    /// Its change, by index.
    change: usize,
    generation: String,
    place: Option<String>,
    /// Its own address.
    own: String,
    /// The program said on the resource that it may go with whatever it
    /// holds.
    consent: bool,
    contained: Contained,
}

impl Engine<'_> {
    /// Ask the provider of every generation the plan deletes, and of every
    /// resource whose removal it changes, what goes with it, and decide
    /// what the plan may do. Say it under the change.
    pub(super) async fn contents(
        &self,
        document: &Document,
        rows: &BTreeMap<String, Row>,
        claims: &Claims,
        decided: &[Decided],
        changes: &mut [Change],
    ) -> Result<Vec<Error>> {
        let mut problems = Vec::new();
        // What the plan deletes now: by address, with the resource it
        // belongs to, and by generation.
        let mut deleted: BTreeMap<Place, String> = BTreeMap::new();
        let mut generations = BTreeSet::new();
        for change in changes.iter() {
            for removal in deletions(change) {
                let own = removal.target.as_ref().unwrap_or(&removal.instance);
                deleted.insert(
                    (removal.destination.clone(), own.clone()),
                    change.id.clone(),
                );
                generations.insert((change.id.clone(), removal.instance.clone()));
            }
        }
        let kept = kept(document, rows, claims, decided, &generations);

        // Every answer first: the program's word on any deletion that
        // takes an object is enough for that object.
        let mut deleting = Vec::new();
        for (index, change) in changes.iter().enumerate() {
            let Some(row) = rows.get(&change.id) else {
                continue;
            };
            let consent = match document.resources.get(index) {
                Some(resource) => resource.on_removal,
                None => row.on_removal(),
            } == OnRemoval::Destroy;
            for removal in deletions(change) {
                let old = removal.generation(row)?;
                let target = Observe {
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
                match self.ask(row, old.provider(), target).await {
                    Ok(contained) => deleting.push(Deleting {
                        change: index,
                        generation: removal.instance.clone(),
                        place: removal.destination.clone(),
                        own: removal.target.clone().unwrap_or(removal.instance.clone()),
                        consent,
                        contained,
                    }),
                    Err(error) => problems.push(error.context(change.id.clone())),
                }
            }
        }
        let consented: BTreeSet<Place> = deleting
            .iter()
            .filter(|deleting| deleting.consent)
            .flat_map(|deleting| {
                let place = &deleting.place;
                let objects = deleting.contained.objects.iter();
                objects.map(move |inside| (place.clone(), inside.address.clone()))
            })
            .collect();
        for deleting in deleting {
            let change = &mut changes[deleting.change];
            let line = |what| Line::Goes {
                generation: deleting.generation.clone(),
                what,
            };
            let Contained {
                loses,
                objects,
                unseen,
            } = deleting.contained;
            change.lines.extend(loses.map(Gone::Loses).map(line));
            let mut strays = Vec::new();
            for inside in objects.into_iter().filter(|i| i.address != deleting.own) {
                let at = (deleting.place.clone(), inside.address.clone());
                if let Some(keeper) = kept.get(&at) {
                    problems.push(keeps_inside(
                        self,
                        &change.id,
                        &deleting.own,
                        &inside.address,
                        keeper,
                    ));
                    continue;
                }
                let stack = deleted.get(&at).cloned();
                if stack.is_none() && !consented.contains(&at) {
                    strays.push(inside.address);
                    continue;
                }
                change.lines.push(line(Gone::Object {
                    address: inside.address,
                    loses: inside.loses,
                    stack,
                }));
            }
            if deleting.consent {
                change
                    .lines
                    .extend(unseen.into_iter().map(Gone::Unseen).map(line));
            } else if !strays.is_empty() || !unseen.is_empty() {
                let declared = deleting.change < document.resources.len();
                problems.push(takes_undeclared(
                    self,
                    &change.id,
                    declared,
                    &deleting.own,
                    &strays,
                    &unseen,
                ));
            }
        }

        // A removal this deploy changes: what it will take later, or that
        // it will be refused, as things stand. Nothing is refused now.
        let later = later(document, rows, claims, decided, changes);
        for (index, change) in changes.iter_mut().enumerate() {
            if change.on_removal.is_none_or(OnRemoval::retains)
                || matches!(change.action, Action::Create | Action::Replace)
            {
                continue;
            }
            let (Some(row), Some(resource), Some(decision)) = (
                rows.get(&change.id),
                document.resources.get(index),
                decided.get(index),
            ) else {
                continue;
            };
            let Some(inputs) = decision.expect.as_ref() else {
                continue;
            };
            let instance = &decision.instance;
            let target = Observe {
                identity: Identity {
                    stack: &document.stack,
                    stage: &document.stage,
                    id: &resource.id,
                    instance,
                    naming_id: naming_id(Some(row), instance),
                },
                props: &inputs.props,
                attrs: (row.current().instance() == instance)
                    .then(|| row.current().attrs())
                    .flatten(),
            };
            let contained = match self.ask(row, &resource.provider, target).await {
                Ok(contained) => contained,
                Err(error) => {
                    problems.push(error.context(change.id.clone()));
                    continue;
                }
            };
            let own = change.target.as_deref().unwrap_or(instance);
            change.lines.extend(foretold(
                contained,
                resource.on_removal == OnRemoval::Destroy,
                change.destination.as_deref(),
                own,
                &later,
            ));
        }
        Ok(problems)
    }

    /// Ask the provider of one generation what goes with it.
    async fn ask(
        &self,
        row: &Row,
        config: &ProviderConfig,
        target: Observe<'_>,
    ) -> Result<Contained> {
        let provider = self.provider_of(row, config)?;
        self.patiently(row.id(), || provider.contents(target)).await
    }
}

/// The generations a change deletes, rather than keeps.
fn deletions(change: &Change) -> impl Iterator<Item = &crate::Removal> {
    change
        .removals
        .iter()
        .filter(|removal| removal.disposition != Disposition::Retain)
}

/// Every address the plan keeps, with the resource that keeps it: what the
/// program declares, and every recorded generation the plan does not
/// delete, whether it retains it, forgets it or leaves it alone.
fn kept(
    document: &Document,
    rows: &BTreeMap<String, Row>,
    claims: &Claims,
    decided: &[Decided],
    deleted: &BTreeSet<(String, String)>,
) -> BTreeMap<Place, Kept> {
    let mut kept = BTreeMap::new();
    for (resource, decision) in document.resources.iter().zip(decided) {
        if resource.lookup || resource.kind == spelter_core::ACTION || decision.expect.is_none() {
            continue;
        }
        let key = claims
            .planned
            .get(&resource.id)
            .cloned()
            .unwrap_or_else(|| decision.instance.clone());
        let place = claims.destination(&resource.kind, &resource.provider);
        kept.insert(
            (place, key),
            Kept {
                id: resource.id.clone(),
                declared: true,
            },
        );
    }
    for row in rows.values() {
        let current = std::iter::once((
            row.current().instance(),
            row.current().provider(),
            row.current().destination(),
        ));
        let retired = row
            .retired()
            .iter()
            .map(|old| (old.instance(), old.provider(), old.destination()));
        for (instance, config, place) in current.chain(retired) {
            if deleted.contains(&(row.id().to_owned(), instance.to_owned())) {
                continue;
            }
            let key = claims
                .address(row, instance)
                .unwrap_or_else(|| instance.to_owned());
            let place = place
                .map(str::to_owned)
                .or_else(|| claims.destination(row.kind(), config));
            kept.entry((place, key)).or_insert_with(|| Kept {
                id: row.id().to_owned(),
                declared: false,
            });
        }
    }
    kept
}

/// What a later removal will find, as things stand after this deploy: each
/// address the stack will hold, with its resource and whether that
/// resource keeps its object. What the program declares and lets go, goes
/// with its stage; what it keeps, or what this plan does not touch, stays.
fn later(
    document: &Document,
    rows: &BTreeMap<String, Row>,
    claims: &Claims,
    decided: &[Decided],
    changes: &[Change],
) -> BTreeMap<Place, (String, bool)> {
    let mut later = BTreeMap::new();
    for (resource, decision) in document.resources.iter().zip(decided) {
        if resource.lookup || resource.kind == spelter_core::ACTION {
            continue;
        }
        let key = claims
            .planned
            .get(&resource.id)
            .cloned()
            .unwrap_or_else(|| decision.instance.clone());
        let place = claims.destination(&resource.kind, &resource.provider);
        let keeps = resource.on_removal.retains() || resource.protect;
        later.insert((place, key), (resource.id.clone(), keeps));
    }
    // A partial deployment leaves the rest of the stage as it is.
    let planned: BTreeSet<&str> = changes.iter().map(|change| change.id.as_str()).collect();
    for row in rows.values().filter(|row| !planned.contains(row.id())) {
        let instance = row.current().instance();
        let key = claims
            .address(row, instance)
            .unwrap_or_else(|| instance.to_owned());
        let place = row
            .current()
            .destination()
            .map(str::to_owned)
            .or_else(|| claims.destination(row.kind(), row.current().provider()));
        later
            .entry((place, key))
            .or_insert_with(|| (row.id().to_owned(), true));
    }
    later
}

/// What a later removal of a resource will delete along with it, or why it
/// will be refused, as things stand. A removal that would be refused is
/// said as a refusal, not as what it would delete.
fn foretold(
    contained: Contained,
    consent: bool,
    place: Option<&str>,
    own: &str,
    later: &BTreeMap<Place, (String, bool)>,
) -> Vec<Line> {
    let (mut goes, mut stops) = (Vec::new(), Vec::new());
    goes.extend(contained.loses.map(Gone::Loses).map(Line::OnRemoval));
    for inside in contained.objects.into_iter().filter(|i| i.address != own) {
        let at = (place.map(str::to_owned), inside.address.clone());
        let object = |stack| Gone::Object {
            address: inside.address,
            loses: inside.loses,
            stack,
        };
        match later.get(&at) {
            Some((id, true)) => stops.push(Line::Stops(object(Some(id.clone())))),
            Some((id, false)) => goes.push(Line::OnRemoval(object(Some(id.clone())))),
            None if consent => goes.push(Line::OnRemoval(object(None))),
            None => stops.push(Line::Stops(object(None))),
        }
    }
    for what in contained.unseen {
        if consent {
            goes.push(Line::OnRemoval(Gone::Unseen(what)));
        } else {
            stops.push(Line::Stops(Gone::Unseen(what)));
        }
    }
    if stops.is_empty() { goes } else { stops }
}

/// A plan that deletes `container` deletes `address` with it, and keeps
/// that object as `keeper`.
fn keeps_inside(
    engine: &Engine<'_>,
    container: &str,
    target: &str,
    address: &str,
    keeper: &Kept,
) -> Error {
    let how = if keeper.declared { "declares" } else { "keeps" };
    let advice = (engine.options.advise)(&Advice::KeepOrLetGo {
        container: container.to_owned(),
        contained: keeper.id.clone(),
    });
    Error::conflict(format!(
        "this plan deletes {target}, which takes {address} with it, and the plan {how} that object as {}: it would call kept what it deletes. {advice}",
        keeper.id
    ))
    .context(container.to_owned())
}

/// A plan that deletes `own`, of the resource `id`, deletes with it what
/// the stack does not declare, or what could not be read, and the program
/// has not said that `id` may take it.
fn takes_undeclared(
    engine: &Engine<'_>,
    id: &str,
    declared: bool,
    own: &str,
    strays: &[String],
    unseen: &[String],
) -> Error {
    let mut what = Vec::new();
    if !strays.is_empty() {
        what.push(format!(
            "{}, which this stack does not declare",
            super::planning::list(strays)
        ));
    }
    if !unseen.is_empty() {
        what.push(format!(
            "whatever is in what could not be read: {}",
            unseen.join("; ")
        ));
    }
    let advice = (engine.options.advise)(&Advice::TakeOrKeep {
        id: id.to_owned(),
        declared,
    });
    Error::conflict(format!(
        "this plan deletes {own}, which takes with it {}. {advice}",
        what.join(", and ")
    ))
    .context(id.to_owned())
}
