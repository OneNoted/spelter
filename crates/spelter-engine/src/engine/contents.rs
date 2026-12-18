//! What goes with a generation that a plan deletes: reported by its
//! provider while planning, decided here against what the plan keeps and
//! what the program said, and said under the change.
//!
//! The guarantee: what a plan shows is exactly what the deploy deletes.
//! Every object that goes is named once, under the deletion that takes it
//! most directly, and nothing else goes: just before it deletes, the
//! engine asks again and refuses what the plan did not show.
//!
//! For each object a provider reports going with a deletion, the engine
//! decides in four tiers:
//!
//! 1. The plan keeps it: it declares, retains or forgets it, or leaves it
//!    alone. Refused, always.
//! 2. It holds data, as its provider says, and no deletion in the plan
//!    that takes it carries the program's word ([`OnRemoval::Destroy`]).
//!    Refused.
//! 3. Something could not be looked into, and the deletion neither carries
//!    the word nor goes with a deletion that does. Refused, saying what
//!    and why.
//! 4. Anything else the stack does not hold. Named under the change, not
//!    refused: approving the plan is the consent.
//!
//! Whose word counts: for a replacement, the program's, since it still
//! declares the resource; for a removal and a stage destroy, state's.
//! Objects are matched by exact address at their own destination, or the
//! destination of what they go with.

use super::{Claims, Engine, naming_id};
use crate::plan::{Action, Change, Decided, Gone, Line, Stop};
use crate::{Advice, Deletion, Disposition};
use futures_util::future::join_all;
use spelter_core::{
    Contents, Document, Error, Identity, Inside, Observe, OnRemoval, ProviderConfig, Result, Row,
    Unseen,
};
use std::collections::{BTreeMap, BTreeSet};

/// An address at a destination.
type Place = (Option<String>, String);

/// What the plan keeps at an address, and how.
struct Kept {
    id: String,
    /// The program declares it.
    declared: bool,
    /// It is kept when it is removed.
    retains: bool,
}

/// A generation the plan deletes, and what its provider says goes with it.
struct Deleting {
    /// Its change, by index.
    change: usize,
    generation: String,
    /// Its destination.
    place: Option<String>,
    /// Its own address.
    own: String,
    /// The program said on the resource that it may go with whatever it
    /// holds.
    consent: bool,
    deletion: Deletion,
    holds: Option<String>,
    contents: Contents,
    /// Every place its contents name, for what lies inside what.
    reaches: BTreeSet<Place>,
}

impl Deleting {
    /// Where an object it reports is: its own destination, or this one's.
    fn at(&self, inside: &Inside) -> Place {
        (
            inside.destination.clone().or_else(|| self.place.clone()),
            inside.address.clone(),
        )
    }

    /// The object as said under this deletion: its destination only when
    /// it is not this one's.
    fn object(&self, place: &Place, loses: Option<String>) -> Inside {
        Inside {
            address: place.1.clone(),
            destination: place.0.clone().filter(|_| place.0 != self.place),
            loses,
        }
    }
}

/// Of the deletions `among`, the one that takes something most directly:
/// none of the others goes with it. The first in the plan's order where
/// two do not lie inside each other.
fn innermost(deleting: &[Deleting], places: &[Place], among: &[usize]) -> usize {
    let inside = |inner: usize, outer: usize| {
        inner != outer && deleting[outer].reaches.contains(&places[inner])
    };
    *among
        .iter()
        .find(|&&candidate| !among.iter().any(|&other| inside(other, candidate)))
        .unwrap_or(&among[0])
}

/// What a deletion would take that needs the program's word on it.
#[derive(Default)]
struct Unconsented {
    data: Vec<Inside>,
    unseen: Vec<Unseen>,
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
        let mut asks = Vec::new();
        for (index, change) in changes.iter().enumerate() {
            let Some(row) = rows.get(&change.id) else {
                continue;
            };
            // A resource still declared says now what its old objects may
            // take. One no longer declared, or a destroyed stage, says it
            // through state.
            let declared = document.resources.get(index);
            let consent = declared.map_or(row.on_removal(), |r| r.on_removal) == OnRemoval::Destroy;
            for removal in deletions(change) {
                let deletion = match declared {
                    Some(_) => Deletion::Replaced {
                        keep: removal.disposition != Disposition::BeforeReplacement,
                    },
                    None if self.options.destroying => Deletion::Destroyed,
                    None => Deletion::Removed,
                };
                asks.push((index, row, removal, consent, deletion));
            }
        }
        // Every deletion is asked at once, so that a provider can serve
        // several from one read.
        let answers = join_all(asks.iter().map(|(_, row, removal, ..)| async move {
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
            self.ask(row, old.provider(), target).await
        }))
        .await;
        let mut deleting = Vec::new();
        for ((index, _, removal, consent, deletion), answer) in asks.into_iter().zip(answers) {
            let (holds, contents) = match answer {
                Ok(answer) => answer,
                Err(error) => {
                    problems.push(error.context(changes[index].id.clone()));
                    continue;
                }
            };
            let place = removal.destination.clone();
            let own = removal.target.clone().unwrap_or(removal.instance.clone());
            let reaches = contents
                .objects
                .iter()
                .map(|inside| {
                    (
                        inside.destination.clone().or(place.clone()),
                        inside.address.clone(),
                    )
                })
                .collect();
            deleting.push(Deleting {
                change: index,
                generation: removal.instance.clone(),
                place,
                own,
                consent,
                deletion,
                holds,
                contents,
                reaches,
            });
        }
        let places: Vec<Place> = deleting
            .iter()
            .map(|d| (d.place.clone(), d.own.clone()))
            .collect();
        let deleted: BTreeSet<Place> = places.iter().cloned().collect();
        let generations: BTreeSet<(String, String)> = deleting
            .iter()
            .map(|d| (changes[d.change].id.clone(), d.generation.clone()))
            .collect();
        let kept = kept(document, rows, claims, decided, &generations);

        // Which deletions report each object, and each thing that could
        // not be looked into, in the order first reported.
        let mut objects: Vec<(Place, Option<String>, Vec<usize>)> = Vec::new();
        let mut found: BTreeMap<Place, usize> = BTreeMap::new();
        let mut unseen: Vec<(Unseen, Vec<usize>)> = Vec::new();
        for (index, d) in deleting.iter().enumerate() {
            for inside in &d.contents.objects {
                let at = d.at(inside);
                if at == places[index] {
                    continue;
                }
                match found.get(&at) {
                    Some(&slot) => objects[slot].2.push(index),
                    None => {
                        found.insert(at.clone(), objects.len());
                        objects.push((at, inside.loses.clone(), vec![index]));
                    }
                }
            }
            for what in &d.contents.unseen {
                match unseen.iter_mut().find(|(seen, _)| seen.what == what.what) {
                    Some((_, by)) => by.push(index),
                    None => unseen.push((what.clone(), vec![index])),
                }
            }
        }

        for d in &deleting {
            if let Some(what) = &d.holds {
                changes[d.change].lines.push(Line::Goes {
                    generation: d.generation.clone(),
                    what: Gone::Loses(what.clone()),
                });
            }
        }
        let mut unconsented: BTreeMap<usize, Unconsented> = BTreeMap::new();
        for (at, loses, by) in objects {
            let most = innermost(&deleting, &places, &by);
            let d = &deleting[most];
            // 1. What the plan keeps.
            if let Some(keeper) = kept.get(&at) {
                problems.push(self.keeps_inside(&changes[d.change].id, d, &at, keeper));
                continue;
            }
            // What the plan deletes itself has a change of its own.
            if deleted.contains(&at) {
                continue;
            }
            // 2. What holds data, without the program's word on any
            // deletion that takes it.
            if loses.is_some() && !by.iter().any(|&i| deleting[i].consent) {
                unconsented
                    .entry(most)
                    .or_default()
                    .data
                    .push(d.object(&at, loses));
                continue;
            }
            // 4. Anything else: named.
            changes[d.change].lines.push(Line::Goes {
                generation: d.generation.clone(),
                what: Gone::Object(d.object(&at, loses)),
            });
        }
        // 3. What could not be looked into: each deletion that would take
        // it needs the word, unless it goes with one that has it, which
        // takes all it would.
        for (what, by) in unseen {
            let covered = |i: usize| {
                deleting[i].consent
                    || deleting
                        .iter()
                        .any(|outer| outer.consent && outer.reaches.contains(&places[i]))
            };
            let lacking: Vec<usize> = by.iter().copied().filter(|&i| !covered(i)).collect();
            if lacking.is_empty() {
                // Said under the innermost deletion that has the word, or,
                // where only one that goes with such a deletion reports
                // it, under that one.
                let consenting: Vec<usize> = by
                    .iter()
                    .copied()
                    .filter(|&i| deleting[i].consent)
                    .collect();
                let among = if consenting.is_empty() {
                    &by
                } else {
                    &consenting
                };
                let most = innermost(&deleting, &places, among);
                let d = &deleting[most];
                changes[d.change].lines.push(Line::Goes {
                    generation: d.generation.clone(),
                    what: Gone::Unseen(what),
                });
            } else {
                for i in lacking {
                    unconsented.entry(i).or_default().unseen.push(what.clone());
                }
            }
        }
        for (index, what) in unconsented {
            let d = &deleting[index];
            problems.push(self.takes_without_word(&changes[d.change].id, d, what));
        }

        self.foretell(
            document,
            rows,
            claims,
            decided,
            changes,
            &deleting,
            &mut problems,
        )
        .await;
        Ok(problems)
    }

    /// For each resource whose removal this deploy changes so that it
    /// deletes, say what a later removal will take, or that it will be
    /// refused, as things stand after this deploy. Nothing is refused now.
    ///
    /// A later removal is read as the stage's destroy: what the stack then
    /// holds and lets go goes too, with the program's word where state
    /// will have it, and what this deploy deletes is gone already.
    #[allow(clippy::too_many_arguments)]
    async fn foretell(
        &self,
        document: &Document,
        rows: &BTreeMap<String, Row>,
        claims: &Claims,
        decided: &[Decided],
        changes: &mut [Change],
        now: &[Deleting],
        problems: &mut Vec<Error>,
    ) {
        let candidates: Vec<usize> = changes
            .iter()
            .enumerate()
            .filter(|(index, change)| {
                change.on_removal.is_some_and(|word| !word.retains())
                    && !matches!(change.action, Action::Create | Action::Replace)
                    && rows.contains_key(&change.id)
                    && document.resources.get(*index).is_some()
                    && decided
                        .get(*index)
                        .is_some_and(|decision| decision.expect.is_some())
            })
            .map(|(index, _)| index)
            .collect();
        if candidates.is_empty() {
            return;
        }
        let later = later(document, rows, claims, decided, changes);
        // What goes with this deploy is gone by then.
        let gone: BTreeSet<Place> = now
            .iter()
            .flat_map(|d| {
                let own = (d.place.clone(), d.own.clone());
                d.reaches.iter().cloned().chain(std::iter::once(own))
            })
            .collect();
        // Ask, at once, each candidate and each resource whose later
        // removal carries the word, for what goes with it now.
        let mut asked: Vec<usize> = candidates.clone();
        for (index, resource) in document.resources.iter().enumerate() {
            if resource.on_removal == OnRemoval::Destroy
                && !resource.protect
                && !asked.contains(&index)
                && rows.contains_key(&resource.id)
                && decided.get(index).is_some_and(|d| d.expect.is_some())
            {
                asked.push(index);
            }
        }
        let answers = join_all(asked.iter().map(|&index| {
            let resource = &document.resources[index];
            let row = &rows[&resource.id];
            let decision = &decided[index];
            async move {
                let instance = &decision.instance;
                let inputs = decision.expect.as_ref().expect("asked only with inputs");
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
                self.ask(row, &resource.provider, target).await
            }
        }))
        .await;
        struct Later {
            change: usize,
            place: Option<String>,
            own: String,
            consent: bool,
            holds: Option<String>,
            contents: Contents,
            reaches: BTreeSet<Place>,
        }
        let mut reports = Vec::new();
        for (index, answer) in asked.into_iter().zip(answers) {
            let change = &changes[index];
            let (holds, contents) = match answer {
                Ok(answer) => answer,
                Err(error) => {
                    problems.push(error.context(change.id.clone()));
                    continue;
                }
            };
            let place = change.destination.clone();
            let own = change
                .target
                .clone()
                .unwrap_or_else(|| decided[index].instance.clone());
            let reaches = contents
                .objects
                .iter()
                .map(|inside| {
                    (
                        inside.destination.clone().or(place.clone()),
                        inside.address.clone(),
                    )
                })
                .collect();
            reports.push(Later {
                change: index,
                place,
                own,
                consent: document.resources[index].on_removal == OnRemoval::Destroy,
                holds,
                contents,
                reaches,
            });
        }
        let consenting: Vec<&Later> = reports.iter().filter(|r| r.consent).collect();
        // Each object once, under the innermost candidate that reports it.
        let candidates: Vec<&Later> = reports
            .iter()
            .filter(|r| candidates.contains(&r.change))
            .collect();
        let own: Vec<Place> = candidates
            .iter()
            .map(|r| (r.place.clone(), r.own.clone()))
            .collect();
        let mut said: BTreeSet<Place> = BTreeSet::new();
        let mut lines: BTreeMap<usize, (Vec<Line>, Vec<Line>)> = BTreeMap::new();
        for (at_index, report) in candidates.iter().enumerate() {
            let (goes, stops) = lines.entry(report.change).or_default();
            goes.extend(report.holds.clone().map(Gone::Loses).map(Line::OnRemoval));
            for inside in &report.contents.objects {
                let at = (
                    inside.destination.clone().or(report.place.clone()),
                    inside.address.clone(),
                );
                if at == own[at_index] || gone.contains(&at) || said.contains(&at) {
                    continue;
                }
                // Said under the innermost candidate that reports it.
                let reporting: Vec<usize> = (0..candidates.len())
                    .filter(|&i| candidates[i].reaches.contains(&at))
                    .collect();
                let most = reporting
                    .iter()
                    .copied()
                    .find(|&i| {
                        !reporting
                            .iter()
                            .any(|&o| o != i && candidates[i].reaches.contains(&own[o]))
                    })
                    .unwrap_or(at_index);
                if most != at_index {
                    continue;
                }
                said.insert(at.clone());
                let object = Inside {
                    address: at.1.clone(),
                    destination: at.0.clone().filter(|_| at.0 != report.place),
                    loses: inside.loses.clone(),
                };
                match later.get(&at) {
                    Some((by, true)) => stops.push(Line::Stops(Stop::Kept {
                        object,
                        by: by.clone(),
                    })),
                    // It goes later as a change of its own.
                    Some((_, false)) => {}
                    None if inside.loses.is_some()
                        && !consenting.iter().any(|r| r.reaches.contains(&at)) =>
                    {
                        stops.push(Line::Stops(Stop::Data(object)));
                    }
                    None => goes.push(Line::OnRemoval(Gone::Object(object))),
                }
            }
            let place = &own[at_index];
            let covered =
                report.consent || consenting.iter().any(|outer| outer.reaches.contains(place));
            for what in &report.contents.unseen {
                if covered {
                    goes.push(Line::OnRemoval(Gone::Unseen(what.clone())));
                } else {
                    stops.push(Line::Stops(Stop::Unseen(what.clone())));
                }
            }
        }
        // A removal that would be refused is said as a refusal, not as
        // what it would delete.
        for (index, (goes, stops)) in lines {
            changes[index]
                .lines
                .extend(if stops.is_empty() { goes } else { stops });
        }
    }

    /// Ask the provider of one generation what it holds and what goes with
    /// it.
    async fn ask(
        &self,
        row: &Row,
        config: &ProviderConfig,
        target: Observe<'_>,
    ) -> Result<(Option<String>, Contents)> {
        let provider = self.provider_of(row, config)?;
        let holds = provider.holds(target.identity, target.props)?;
        let contents = self
            .patiently(row.id(), || provider.contents(target))
            .await?;
        Ok((holds, contents))
    }

    /// The plan deletes `d`, of the resource `container`, which takes the
    /// object at `at` with it, and keeps that object as `keeper`.
    fn keeps_inside(&self, container: &str, d: &Deleting, at: &Place, keeper: &Kept) -> Error {
        let how = if keeper.declared { "declares" } else { "keeps" };
        let advice = (self.options.advise)(&Advice::KeepOrLetGo {
            container: container.to_owned(),
            deletion: d.deletion,
            contained: keeper.id.clone(),
            declared: keeper.declared,
            retains: keeper.retains,
        });
        let address = match &at.0 {
            Some(place) if at.0 != d.place => format!("{} at {place}", at.1),
            _ => at.1.clone(),
        };
        Error::conflict(format!(
            "this plan deletes {}, which takes {address} with it, and the plan {how} that object as {}: it would call kept what it deletes. {advice}",
            d.own, keeper.id
        ))
        .context(container.to_owned())
    }

    /// The plan deletes `d`, of the resource `id`, which takes with it what
    /// holds data or what could not be looked into, and the program has
    /// not said that `id` may take it.
    fn takes_without_word(&self, id: &str, d: &Deleting, what: Unconsented) -> Error {
        let mut parts = Vec::new();
        if !what.data.is_empty() {
            let objects: Vec<String> = what
                .data
                .iter()
                .map(|object| {
                    let mut words = object.address.clone();
                    if let Some(place) = &object.destination {
                        words.push_str(&format!(" at {place}"));
                    }
                    if let Some(loses) = &object.loses {
                        words.push_str(&format!(" ({loses})"));
                    }
                    words
                })
                .collect();
            parts.push(format!(
                "{}, which this stack does not declare",
                super::planning::list(&objects)
            ));
        }
        if !what.unseen.is_empty() {
            let unseen: Vec<String> = what
                .unseen
                .iter()
                .map(|unseen| format!("{} ({})", unseen.what, unseen.why))
                .collect();
            parts.push(format!(
                "what could not be looked into: {}",
                unseen.join("; ")
            ));
        }
        let advice = (self.options.advise)(&Advice::TakeOrKeep {
            id: id.to_owned(),
            deletion: d.deletion,
        });
        Error::conflict(format!(
            "this plan deletes {}, which takes with it {}. {advice}",
            d.own,
            parts.join(", and ")
        ))
        .context(id.to_owned())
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
                retains: resource.on_removal.retains(),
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
                retains: row.retain(),
            });
        }
    }
    kept
}

/// What a later destroy of the stage will find, as things stand after this
/// deploy: each address the stack will hold, with its resource and whether
/// that resource keeps its object. What the program declares and lets go
/// goes with the stage, and so does what a partial deploy leaves alone,
/// each by its own word; what is retained or protected stays.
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
    // A partial deployment leaves the rest of the stage as it is, to go
    // with the stage by what state records.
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
            .or_insert_with(|| (row.id().to_owned(), row.retain() || row.protect()));
    }
    later
}
