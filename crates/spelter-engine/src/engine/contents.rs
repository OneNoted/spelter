//! What goes with a generation that a plan deletes, and with an update
//! that deletes something: reported by its provider while planning,
//! decided here against what the plan keeps and what the program said, and
//! said under the change.
//!
//! The guarantee: what a plan shows is exactly what the deploy deletes.
//! Every object that goes is named once, under the deletion that takes it
//! most directly, and nothing else goes: just before it deletes or updates,
//! the engine asks again and refuses what the plan did not show.
//!
//! For each object a provider reports going with a deletion, and that does
//! go, the engine decides in four tiers:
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
//! An object goes only if everything its provider says it goes with goes
//! too: one with two owners stays while one of them stays. A deletion that
//! waits for an object the plan does not delete would wait for ever, and
//! is refused.
//!
//! Whose word counts: for a replacement and an update, the program's,
//! since it still declares the resource; for a removal and a stage
//! destroy, state's. Objects are matched by exact address at their own
//! destination, or the destination of what they go with.
//!
//! A plan that changes a resource's removal so that it deletes says what a
//! later destroy of the stage will do to it, by the same decision.

use super::{Claims, Engine, naming_id};
use crate::plan::{Action, Change, Decided, Gone, Line, Stop};
use crate::{Advice, Deletion, Disposition};
use futures_util::future::join_all;
use spelter_core::{
    Contents, Delete, DeleteReason, Document, Error, Identity, Inside, OnRemoval, ProviderConfig,
    Result, Row, Sealed, Unseen,
};
use std::collections::{BTreeMap, BTreeSet};

/// An address at a destination.
type Place = (Option<String>, String);

/// What the plan keeps at an address, and how.
#[derive(Clone, Debug)]
struct Kept {
    id: String,
    /// The program declares it.
    declared: bool,
    /// It is kept when it is removed.
    retains: bool,
    /// It is protected: a destroy of the stage refuses to delete it.
    protected: bool,
}

/// A generation the plan deletes, or a resource whose update deletes
/// something, and what its provider says goes with it.
struct Deleting {
    /// Its change, by index.
    change: usize,
    generation: String,
    /// Its destination.
    place: Option<String>,
    /// Its own address.
    own: String,
    /// It deletes its own object: not so for an update.
    itself: bool,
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
    #[allow(clippy::too_many_arguments)]
    fn new(
        change: usize,
        generation: String,
        place: Option<String>,
        own: String,
        itself: bool,
        consent: bool,
        deletion: Deletion,
        (holds, contents): (Option<String>, Contents),
    ) -> Self {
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
        Deleting {
            change,
            generation,
            place,
            own,
            itself,
            consent,
            deletion,
            holds,
            contents,
            reaches,
        }
    }

    /// Its own place.
    fn place(&self) -> Place {
        (self.place.clone(), self.own.clone())
    }

    /// Where an object it reports is: its own destination, or this one's.
    fn at(&self, inside: &Inside) -> Place {
        (
            inside.destination.clone().or_else(|| self.place.clone()),
            inside.address.clone(),
        )
    }

    /// The object as said under this deletion: its destination only when
    /// it is not this one's.
    fn object(&self, place: &Place, found: &Found) -> Inside {
        Inside {
            address: place.1.clone(),
            destination: place.0.clone().filter(|_| place.0 != self.place),
            loses: found.loses.clone(),
            with: Vec::new(),
            kind: found.kind.clone(),
            held: found.held.clone(),
            acts: Vec::new(),
        }
    }
}

/// One object some deletions report going with them.
struct Found {
    loses: Option<String>,
    kind: Option<String>,
    held: Option<String>,
    acts: Vec<String>,
    /// What else must go for it to go.
    with: Vec<Place>,
    /// The deletions that report it, in the plan's order.
    by: Vec<usize>,
}

/// Why a deletion may not go ahead.
enum Refusal {
    /// 1. It takes an object the plan keeps.
    Kept(Place, Kept),
    /// It takes an object another stack holds.
    Held(Inside),
    /// 2. It takes an object that holds data, without the word.
    Data(Inside),
    /// 3. It takes what could not be looked into, without the word.
    Unseen(Unseen),
    /// It waits for an object the plan does not delete.
    Waits(Inside),
}

/// What the tiers decide about a set of deletions.
#[derive(Default)]
struct Decision {
    /// What is said under each deletion, by index, in order.
    lines: BTreeMap<usize, Vec<Gone>>,
    /// Why each deletion that may not go ahead may not, by index.
    refusals: BTreeMap<usize, Vec<Refusal>>,
    /// The deletions that must be made before each, by index: each lets
    /// go of an object that this one takes, rather than take it too.
    after: BTreeMap<usize, BTreeSet<(usize, String)>>,
}

/// Of the deletions `among`, the one that takes something most directly:
/// none of the others goes with it. The first in the plan's order where
/// two do not lie inside each other.
fn innermost(deleting: &[Deleting], among: &[usize]) -> usize {
    let inside = |inner: usize, outer: usize| {
        inner != outer && deleting[outer].reaches.contains(&deleting[inner].place())
    };
    *among
        .iter()
        .find(|&&candidate| !among.iter().any(|&other| inside(other, candidate)))
        .unwrap_or(&among[0])
}

/// Decide, for every deletion at once, what goes with it and whether it
/// may: the four tiers, what another stack holds, what goes only with
/// others and in which order, and what a deletion waits for. Pure, so that
/// a plan and the later destroy it foretells are decided alike.
fn decide(deleting: &[Deleting], kept: &BTreeMap<Place, Kept>) -> Decision {
    let mut decision = Decision::default();
    let deleted: BTreeSet<Place> = deleting
        .iter()
        .filter(|d| d.itself)
        .map(Deleting::place)
        .collect();
    // Which deletions report each object, in the order first reported, and
    // what reports a deletion's own object: a loss of its own, or, for an
    // update, that the service deletes the object itself.
    let mut order: Vec<Place> = Vec::new();
    let mut found: BTreeMap<Place, Found> = BTreeMap::new();
    let mut own: Vec<(usize, &Inside)> = Vec::new();
    for (index, d) in deleting.iter().enumerate() {
        for inside in &d.contents.objects {
            let at = d.at(inside);
            if at == d.place() {
                own.push((index, inside));
                continue;
            }
            match found.get_mut(&at) {
                Some(seen) => seen.by.push(index),
                None => {
                    let with = inside
                        .with
                        .iter()
                        .map(|address| (at.0.clone(), address.clone()))
                        .collect();
                    order.push(at.clone());
                    found.insert(
                        at,
                        Found {
                            loses: inside.loses.clone(),
                            kind: inside.kind.clone(),
                            held: inside.held.clone(),
                            acts: inside.acts.clone(),
                            with,
                            by: vec![index],
                        },
                    );
                }
            }
        }
    }
    // What goes: what the plan deletes, an object an update has the
    // service delete, and each object reported once everything it goes
    // with goes.
    let mut going = deleted.clone();
    going.extend(
        own.iter()
            .filter(|(index, _)| !deleting[*index].itself)
            .map(|(index, _)| deleting[*index].place()),
    );
    loop {
        let before = going.len();
        for (at, object) in &found {
            if !going.contains(at) && object.with.iter().all(|with| going.contains(with)) {
                going.insert(at.clone());
            }
        }
        if going.len() == before {
            break;
        }
    }

    for (index, d) in deleting.iter().enumerate() {
        if let Some(what) = &d.holds {
            decision
                .lines
                .entry(index)
                .or_default()
                .push(Gone::Loses(what.clone()));
        }
        if d.itself {
            for act in &d.contents.acts {
                decision
                    .lines
                    .entry(index)
                    .or_default()
                    .push(Gone::Acts(act.clone()));
            }
        }
    }
    for (index, inside) in own {
        let d = &deleting[index];
        let at = d.place();
        if !d.itself {
            // 1. An update that has the service delete the object itself,
            // which the plan declares.
            if let Some(keeper) = kept.get(&at) {
                decision
                    .refusals
                    .entry(index)
                    .or_default()
                    .push(Refusal::Kept(at, keeper.clone()));
            }
            continue;
        }
        // 2. A deletion whose own object holds data.
        let Some(loses) = &inside.loses else {
            continue;
        };
        if d.consent {
            decision
                .lines
                .entry(index)
                .or_default()
                .push(Gone::Loses(loses.clone()));
        } else {
            decision
                .refusals
                .entry(index)
                .or_default()
                .push(Refusal::Data(Inside {
                    loses: Some(loses.clone()),
                    ..Inside::at(at.1.clone())
                }));
        }
    }
    // What could not be looked into, with the deletions that would take
    // it: what each provider says, and what acts on an object that goes
    // with a deletion rather than being deleted by the plan itself.
    let mut unseen: Vec<(Unseen, Vec<usize>)> = Vec::new();
    let mut could_not = |what: Unseen, index: usize| match unseen
        .iter_mut()
        .find(|(seen, _)| seen.what == what.what)
    {
        Some((_, by)) => {
            if !by.contains(&index) {
                by.push(index);
            }
        }
        None => unseen.push((what, vec![index])),
    };
    for (index, d) in deleting.iter().enumerate() {
        for what in &d.contents.unseen {
            could_not(what.clone(), index);
        }
    }
    for at in &order {
        let object = &found[at];
        // What stays while something it goes with stays, and what the plan
        // deletes itself, which has a change of its own.
        if !going.contains(at) || deleted.contains(at) {
            continue;
        }
        let most = innermost(deleting, &object.by);
        let d = &deleting[most];
        // What lets this object go, rather than take it, goes first: were
        // it last, the object would stay.
        for with in &object.with {
            let Some(release) = deleting
                .iter()
                .position(|other| other.itself && other.place() == *with)
            else {
                continue;
            };
            if object.by.contains(&release) {
                continue;
            }
            for &taker in object.by.iter().filter(|&&i| deleting[i].itself) {
                if taker != release {
                    decision
                        .after
                        .entry(taker)
                        .or_default()
                        .insert((release, at.1.clone()));
                }
            }
        }
        // 1. What the plan keeps.
        if let Some(keeper) = kept.get(at) {
            decision
                .refusals
                .entry(most)
                .or_default()
                .push(Refusal::Kept(at.clone(), keeper.clone()));
            continue;
        }
        // What another stack holds: never, with the word or without.
        if object.held.is_some() {
            decision
                .refusals
                .entry(most)
                .or_default()
                .push(Refusal::Held(d.object(at, object)));
            continue;
        }
        // 2. What holds data, without the program's word on any deletion
        // that takes it.
        if object.loses.is_some() && !object.by.iter().any(|&i| deleting[i].consent) {
            decision
                .refusals
                .entry(most)
                .or_default()
                .push(Refusal::Data(d.object(at, object)));
            continue;
        }
        // 4. Anything else: named.
        decision
            .lines
            .entry(most)
            .or_default()
            .push(Gone::Object(d.object(at, object)));
        // 3. What acts on it as it goes could not be looked into.
        for act in &object.acts {
            for &index in &object.by {
                could_not(Unseen::acting(act, &at.1), index);
            }
        }
    }
    // 3. What could not be looked into: each deletion that would take it
    // needs the word, unless it goes with one that has it, which takes all
    // it would.
    let covered = |i: usize| {
        deleting[i].consent
            || deleting
                .iter()
                .any(|outer| outer.consent && outer.reaches.contains(&deleting[i].place()))
    };
    for (what, by) in unseen {
        let lacking: Vec<usize> = by.iter().copied().filter(|&i| !covered(i)).collect();
        if lacking.is_empty() {
            // Said under the innermost deletion that has the word, or,
            // where only one that goes with such a deletion reports it,
            // under that one.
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
            let most = innermost(deleting, among);
            decision
                .lines
                .entry(most)
                .or_default()
                .push(Gone::Unseen(what));
        } else {
            for i in lacking {
                decision
                    .refusals
                    .entry(i)
                    .or_default()
                    .push(Refusal::Unseen(what.clone()));
            }
        }
    }
    for (index, d) in deleting.iter().enumerate() {
        // What it leaves where it is, because it could not see it.
        for what in &d.contents.spared {
            decision
                .lines
                .entry(index)
                .or_default()
                .push(Gone::Spared(what.clone()));
        }
        // What it waits for must go in the same plan.
        for waited in &d.contents.waits {
            if !going.contains(&d.at(waited)) {
                decision
                    .refusals
                    .entry(index)
                    .or_default()
                    .push(Refusal::Waits(waited.clone()));
            }
        }
    }
    decision
}

impl Engine<'_> {
    /// Ask the provider of every generation the plan deletes, and of every
    /// resource whose update takes something or whose removal the plan
    /// changes, what goes with it, and decide what the plan may do. Say it
    /// under the change.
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
                let (deletion, reason) = match declared {
                    Some(_) => (
                        Deletion::Replaced {
                            keep: removal.disposition != Disposition::BeforeReplacement,
                        },
                        if removal.disposition == Disposition::BeforeReplacement {
                            DeleteReason::MakingWay
                        } else {
                            DeleteReason::Replaced
                        },
                    ),
                    None if self.options.destroying => (Deletion::Destroyed, DeleteReason::Removed),
                    None => (Deletion::Removed, DeleteReason::Removed),
                };
                asks.push((index, row, removal, consent, deletion, reason));
            }
        }
        // Every deletion is asked at once, so that a provider can serve
        // several from one read.
        let answers = join_all(asks.iter().map(|(_, row, removal, _, _, reason)| {
            let reason = *reason;
            async move {
                let old = removal.generation(row)?;
                let request = Delete {
                    reason,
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
                self.ask(row, old.provider(), request).await
            }
        }))
        .await;
        let mut deleting = Vec::new();
        for ((index, _, removal, consent, deletion, _), answer) in asks.into_iter().zip(answers) {
            match answer {
                Ok(answer) => deleting.push(Deleting::new(
                    index,
                    removal.instance.clone(),
                    removal.destination.clone(),
                    removal.target.clone().unwrap_or(removal.instance.clone()),
                    true,
                    consent,
                    deletion,
                    answer,
                )),
                Err(error) => problems.push(error.context(changes[index].id.clone())),
            }
        }
        // What a write takes, as its provider foresaw it, by the word the
        // program says now: an update, and a create or an adoption that
        // lands on an object already there or has the service act on
        // another.
        for (index, change) in changes.iter().enumerate() {
            let (Some(resource), Some(decision)) =
                (document.resources.get(index), decided.get(index))
            else {
                continue;
            };
            if !takes_anything(change.action) || decision.takes.is_empty() {
                continue;
            }
            deleting.push(Deleting::new(
                index,
                decision.instance.clone(),
                change.destination.clone(),
                change
                    .target
                    .clone()
                    .unwrap_or_else(|| decision.instance.clone()),
                false,
                resource.on_removal == OnRemoval::Destroy,
                Deletion::Updated,
                (None, decision.takes.clone()),
            ));
        }
        let generations: BTreeSet<(String, String)> = deleting
            .iter()
            .filter(|d| d.itself)
            .map(|d| (changes[d.change].id.clone(), d.generation.clone()))
            .collect();
        let kept = kept(document, rows, claims, decided, &generations);
        let decision = decide(&deleting, &kept);
        for (index, said) in decision.lines {
            let d = &deleting[index];
            for what in said {
                changes[d.change].lines.push(Line::Goes {
                    generation: d.generation.clone(),
                    what,
                });
            }
        }
        for (index, refusals) in decision.refusals {
            let d = &deleting[index];
            let change = &changes[d.change];
            let mut errors = self.refused(&change.id, d, refusals);
            if !d.itself {
                let reasons: Vec<_> = change
                    .lines
                    .iter()
                    .filter_map(|line| match line {
                        Line::Note(reason) => Some(reason.as_str()),
                        _ => None,
                    })
                    .collect();
                if !reasons.is_empty() {
                    let mut cause = reasons.join(". ");
                    let companions: Vec<_> = change
                        .lines
                        .iter()
                        .filter_map(|line| match line {
                            Line::Goes {
                                generation,
                                what: Gone::Object(object),
                            } if generation == &d.generation => Some(address(object)),
                            _ => None,
                        })
                        .collect();
                    if !companions.is_empty() {
                        cause.push_str(&format!(
                            ". This also deletes {}",
                            super::planning::list(&companions)
                        ));
                    }
                    errors = errors
                        .into_iter()
                        .map(|error| error.context(cause.clone()))
                        .collect();
                }
            }
            problems.extend(errors);
        }
        for (index, first) in decision.after {
            let id = changes[deleting[index].change].id.clone();
            for (other, address) in first {
                let owner = changes[deleting[other].change].id.clone();
                if owner != id {
                    let change = &mut changes[deleting[index].change];
                    change.after.push(owner.clone());
                    change.lines.push(Line::Note(format!(
                        "{address} can be deleted only after {owner} no longer owns it"
                    )));
                }
            }
            let change = &mut changes[deleting[index].change];
            change.after.sort();
            change.after.dedup();
        }

        self.foretell(document, rows, claims, decided, changes, &deleting)
            .await
            .map_err(|error| problems.push(error))
            .ok();
        Ok(problems)
    }

    /// For each resource whose removal this deploy changes so that it
    /// deletes, say what a later destroy of the stage will take with it,
    /// or that it will be refused and why, as things stand after this
    /// deploy. Nothing is refused now.
    ///
    /// The later destroy is decided as a real one would be: every resource
    /// the stack then holds and lets go is deleted with its own word,
    /// what is retained or protected stays, what this deploy deletes is
    /// gone already, and each object is said under the deletion that
    /// takes it most directly.
    async fn foretell(
        &self,
        document: &Document,
        rows: &BTreeMap<String, Row>,
        claims: &Claims,
        decided: &[Decided],
        changes: &mut [Change],
        now: &[Deleting],
    ) -> Result<()> {
        let candidates: BTreeSet<usize> = changes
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
            return Ok(());
        }
        let later = later(document, rows, claims, decided, changes);
        // What goes with this deploy is gone by then.
        let gone: BTreeSet<Place> = now
            .iter()
            .filter(|d| d.itself)
            .flat_map(|d| d.reaches.iter().cloned().chain(std::iter::once(d.place())))
            .collect();
        let kept: BTreeMap<Place, Kept> = later
            .iter()
            .filter(|(_, at)| at.kept.retains || at.kept.protected)
            .map(|(place, at)| (place.clone(), at.kept.clone()))
            .collect();
        // Every resource the destroy deletes is asked, at once.
        let deleted: Vec<(&Place, &Later)> = later
            .iter()
            .filter(|(_, at)| !at.kept.retains && !at.kept.protected)
            .collect();
        let answers = join_all(deleted.iter().map(|(_, at)| async move {
            let row = &rows[&at.kept.id];
            let request = Delete {
                reason: DeleteReason::Removed,
                identity: Identity {
                    stack: &document.stack,
                    stage: &document.stage,
                    id: &at.kept.id,
                    instance: &at.instance,
                    naming_id: naming_id(Some(row), &at.instance),
                },
                props: &at.props,
                attrs: (row.current().instance() == at.instance)
                    .then(|| row.current().attrs())
                    .flatten(),
            };
            self.ask(row, &at.provider, request).await
        }))
        .await;
        let mut deleting = Vec::new();
        for ((place, at), answer) in deleted.into_iter().zip(answers) {
            let (holds, mut contents) = answer.map_err(|error| error.context(&at.kept.id))?;
            contents.objects.retain(|inside| {
                let found = (
                    inside.destination.clone().or(place.0.clone()),
                    inside.address.clone(),
                );
                !gone.contains(&found)
            });
            deleting.push(Deleting::new(
                at.change.unwrap_or(usize::MAX),
                at.instance.clone(),
                place.0.clone(),
                place.1.clone(),
                true,
                at.consent,
                Deletion::Destroyed,
                (holds, contents),
            ));
        }
        let decision = decide(&deleting, &kept);
        for &candidate in &candidates {
            let change = &mut changes[candidate];
            // A protected resource is not deleted at all.
            if let Some(at) = later.values().find(|at| at.change == Some(candidate))
                && at.kept.protected
            {
                change.lines.push(Line::Stops(Stop::Protected {
                    by: change.id.clone(),
                }));
                continue;
            }
            let Some(index) = deleting.iter().position(|d| d.change == candidate) else {
                continue;
            };
            let stops: Vec<Line> = decision
                .refusals
                .get(&index)
                .into_iter()
                .flatten()
                .map(|refusal| {
                    Line::Stops(match refusal {
                        Refusal::Kept(at, keeper) => {
                            let object = deleting[index].object(
                                at,
                                &Found {
                                    loses: None,
                                    kind: None,
                                    held: None,
                                    acts: Vec::new(),
                                    with: Vec::new(),
                                    by: Vec::new(),
                                },
                            );
                            if keeper.protected {
                                Stop::Protected {
                                    by: keeper.id.clone(),
                                }
                            } else {
                                Stop::Kept {
                                    object,
                                    by: keeper.id.clone(),
                                }
                            }
                        }
                        Refusal::Data(object) => Stop::Data(object.clone()),
                        Refusal::Held(object) => Stop::Held(object.clone()),
                        Refusal::Unseen(what) => Stop::Unseen(what.clone()),
                        Refusal::Waits(object) => Stop::Waits(object.clone()),
                    })
                })
                .collect();
            // A removal that would be refused is said as a refusal, not as
            // what it would delete.
            if stops.is_empty() {
                for what in decision.lines.get(&index).into_iter().flatten() {
                    change.lines.push(Line::OnRemoval(what.clone()));
                }
            } else {
                change.lines.extend(stops);
            }
        }
        Ok(())
    }

    /// Ask the provider of one generation what it holds and what goes with
    /// it.
    async fn ask(
        &self,
        row: &Row,
        config: &ProviderConfig,
        request: Delete<'_>,
    ) -> Result<(Option<String>, Contents)> {
        let provider = self.provider_of(row, config)?;
        let holds = provider.holds(request.identity, request.props)?;
        let contents = self
            .patiently(row.id(), || provider.contents(request))
            .await?;
        Ok((holds, contents))
    }

    /// The errors that say why the deletion `d`, of the resource `id`, may
    /// not go ahead.
    fn refused(&self, id: &str, d: &Deleting, refusals: Vec<Refusal>) -> Vec<Error> {
        let mut errors = Vec::new();
        let mut data = Vec::new();
        let mut unseen = Vec::new();
        let mut waits = Vec::new();
        for refusal in refusals {
            match refusal {
                Refusal::Kept(at, keeper) => errors.push(self.keeps_inside(id, d, &at, &keeper)),
                Refusal::Held(object) => errors.push(
                    Error::conflict(format!(
                        "this plan {} {}, which takes {} with it, and that object is held by {}: Spelter deletes nothing another stack holds, with the program's word or without. Delete it from that stack first, or keep {id}",
                        if d.itself { "deletes" } else { "updates" },
                        d.own,
                        address(&object),
                        object.held.as_deref().unwrap_or("another stack"),
                    ))
                    .context(id.to_owned()),
                ),
                Refusal::Data(object) => data.push(object),
                Refusal::Unseen(what) => unseen.push(what),
                Refusal::Waits(object) => waits.push(object),
            }
        }
        if !data.is_empty() || !unseen.is_empty() {
            errors.push(self.takes_without_word(id, d, &data, &unseen));
        }
        if !waits.is_empty() {
            let objects: Vec<String> = waits.iter().map(address).collect();
            errors.push(
                Error::conflict(format!(
                    "{} cannot be deleted while {} {} still there. Delete {} in the same plan, or keep {id}",
                    d.own,
                    super::planning::list(&objects),
                    if objects.len() == 1 { "is" } else { "are" },
                    if objects.len() == 1 { "it" } else { "them" },
                ))
                .context(id.to_owned()),
            );
        }
        errors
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
        if !d.itself && *at == d.place() {
            return Error::conflict(format!(
                "updating {} would delete the object this plan {how} as {}. {advice}",
                d.own, keeper.id
            ))
            .context(container.to_owned());
        }
        let verb = if d.itself {
            format!("deletes {}", d.own)
        } else {
            format!("updates {}", d.own)
        };
        Error::conflict(format!(
            "this plan {verb}, which takes {address} with it, and the plan {how} that object as {}. {advice}",
            keeper.id
        ))
        .context(container.to_owned())
    }

    /// The plan deletes or updates `d`, of the resource `id`, which takes
    /// with it what holds data or what could not be looked into, and the
    /// program has not said that `id` may take it.
    fn takes_without_word(
        &self,
        id: &str,
        d: &Deleting,
        data: &[Inside],
        unseen: &[Unseen],
    ) -> Error {
        let mut parts = Vec::new();
        let (itself, data): (Vec<&Inside>, Vec<&Inside>) =
            data.iter().partition(|object| object.address == d.own);
        for object in itself {
            parts.extend(object.loses.clone());
        }
        if !data.is_empty() {
            let objects: Vec<String> = data
                .iter()
                .map(|object| {
                    let mut words = address(object);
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
        if !unseen.is_empty() {
            let unseen: Vec<String> = unseen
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
        let verb = if d.itself { "deletes" } else { "updates" };
        Error::conflict(format!(
            "this plan {verb} {}, which takes with it {}. {advice}",
            d.own,
            parts.join(", and ")
        ))
        .context(id.to_owned())
    }
}

/// An object's address, and where it is when that is elsewhere.
fn address(object: &Inside) -> String {
    match &object.destination {
        Some(place) => format!("{} at {place}", object.address),
        None => object.address.clone(),
    }
}

/// Whether a change of this action writes to an object that may be there
/// already, so that the service may delete something because of it.
pub(super) fn takes_anything(action: Action) -> bool {
    matches!(action, Action::Update | Action::Create | Action::Adopt)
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
        // Unresolved inputs have no address to keep yet.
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
                protected: resource.protect,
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
                protected: row.protect(),
            });
        }
    }
    kept
}

/// One resource as a later destroy of the stage finds it.
struct Later {
    kept: Kept,
    /// Its change in this plan, if it has one.
    change: Option<usize>,
    instance: String,
    props: Sealed,
    provider: ProviderConfig,
    /// The word its later removal reads from state.
    consent: bool,
}

/// What a later destroy of the stage will find, as things stand after this
/// deploy: each address the stack will hold, with its resource, and
/// whether that resource keeps its object, by retention or protection.
/// What the program declares goes by what it says now; what a partial
/// deploy leaves alone goes by what state records.
fn later(
    document: &Document,
    rows: &BTreeMap<String, Row>,
    claims: &Claims,
    decided: &[Decided],
    changes: &[Change],
) -> BTreeMap<Place, Later> {
    let mut later = BTreeMap::new();
    for (index, (resource, decision)) in document.resources.iter().zip(decided).enumerate() {
        let Some(inputs) = decision.expect.as_ref() else {
            continue;
        };
        if resource.lookup || resource.kind == spelter_core::ACTION {
            continue;
        }
        let key = claims
            .planned
            .get(&resource.id)
            .cloned()
            .unwrap_or_else(|| decision.instance.clone());
        let place = claims.destination(&resource.kind, &resource.provider);
        later.insert(
            (place, key),
            Later {
                kept: Kept {
                    id: resource.id.clone(),
                    declared: false,
                    retains: resource.on_removal.retains(),
                    protected: resource.protect,
                },
                change: Some(index),
                instance: decision.instance.clone(),
                props: inputs.props.clone(),
                provider: resource.provider.clone(),
                consent: resource.on_removal == OnRemoval::Destroy,
            },
        );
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
        later.entry((place, key)).or_insert_with(|| Later {
            kept: Kept {
                id: row.id().to_owned(),
                declared: false,
                retains: row.retain(),
                protected: row.protect(),
            },
            change: None,
            instance: instance.to_owned(),
            props: row.current().inputs().props.clone(),
            provider: row.current().provider().clone(),
            consent: row.on_removal() == OnRemoval::Destroy,
        });
    }
    later
}

#[cfg(test)]
mod tests {
    use super::*;

    fn widget(address: &str) -> Inside {
        Inside::at(address)
    }

    fn deleting(change: usize, own: &str, consent: bool, objects: Vec<Inside>) -> Deleting {
        Deleting::new(
            change,
            format!("g{change}"),
            None,
            own.into(),
            true,
            consent,
            Deletion::Removed,
            (
                None,
                Contents {
                    objects,
                    ..Contents::default()
                },
            ),
        )
    }

    fn named(decision: &Decision, index: usize) -> Vec<String> {
        decision
            .lines
            .get(&index)
            .into_iter()
            .flatten()
            .filter_map(|said| match said {
                Gone::Object(object) => Some(object.address.clone()),
                _ => None,
            })
            .collect()
    }

    /// An object that two owners hold goes only when both go: one that
    /// another object still owns stays, and is neither named nor refused.
    #[test]
    fn what_goes_with_two_goes_only_when_both_go() {
        let mut shared = widget("shared");
        shared.with = vec!["a".into(), "b".into()];
        let mut under = widget("under");
        under.with = vec!["shared".into()];
        let one = decide(
            &[deleting(0, "a", false, vec![shared.clone(), under.clone()])],
            &BTreeMap::new(),
        );
        assert!(named(&one, 0).is_empty() && one.refusals.is_empty());
        let both = decide(
            &[
                deleting(0, "a", false, vec![shared.clone(), under.clone()]),
                deleting(1, "b", false, vec![shared, under]),
            ],
            &BTreeMap::new(),
        );
        assert_eq!(named(&both, 0), ["shared", "under"]);
        assert!(named(&both, 1).is_empty());
    }

    /// A deletion that waits for something the plan leaves is refused; one
    /// that waits for what the plan deletes is not.
    #[test]
    fn a_deletion_that_waits_for_what_stays_is_refused() {
        let mut volume = deleting(0, "volume", true, vec![]);
        volume.contents.waits = vec![widget("claim")];
        let alone = decide(&[volume], &BTreeMap::new());
        assert!(matches!(
            alone.refusals.get(&0).map(Vec::as_slice),
            Some([Refusal::Waits(_)])
        ));
        let mut volume = deleting(0, "volume", true, vec![]);
        volume.contents.waits = vec![widget("claim")];
        let together = decide(
            &[volume, deleting(1, "claim", true, vec![])],
            &BTreeMap::new(),
        );
        assert!(together.refusals.is_empty());
    }

    /// An update does not delete its own object: another deletion's
    /// contents that reach its address do not count it as gone. One that
    /// reports its own address has the service delete the object itself,
    /// which the plan keeps, and is refused for it, not named.
    #[test]
    fn an_update_that_takes_its_own_object_is_refused() {
        let mut update = deleting(0, "set", true, vec![widget("set"), widget("claim")]);
        update.itself = false;
        let mut owned = widget("owned");
        owned.with = vec!["set".into()];
        let set = (None, "set".to_owned());
        let kept = BTreeMap::from([(
            set.clone(),
            Kept {
                id: "Set".into(),
                declared: true,
                retains: false,
                protected: false,
            },
        )]);
        let decision = decide(
            &[update, deleting(1, "other", false, vec![owned.clone()])],
            &kept,
        );
        assert_eq!(named(&decision, 0), ["claim"]);
        assert!(matches!(
            decision.refusals.get(&0).map(Vec::as_slice),
            Some([Refusal::Kept(at, _)]) if *at == set
        ));
        let mut update = deleting(0, "set", true, vec![widget("claim")]);
        update.itself = false;
        let decision = decide(&[update, deleting(1, "other", false, vec![owned])], &kept);
        assert!(decision.refusals.is_empty());
        assert!(named(&decision, 1).is_empty());
    }
}
