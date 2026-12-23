use super::{Claims, Engine, naming_id};
use crate::plan::{Action, Change, Decided, Gone, Line, Stop, placed as address};
use crate::{Advice, Deletion, Disposition};
use futures_util::future::join_all;
use spelter_core::{
    Contents, Delete, DeleteReason, Document, Error, Identity, Inside, OnRemoval, ProviderConfig,
    Result, Row, Sealed, Unseen,
};
use std::collections::{BTreeMap, BTreeSet};

type Place = (Option<String>, String);

fn location(inside: &Inside, place: &Option<String>) -> Place {
    (
        inside.destination.clone().or_else(|| place.clone()),
        inside.address.clone(),
    )
}

#[derive(Clone, Debug)]
struct Kept {
    id: String,
    declared: bool,
    retains: bool,
    protected: bool,
}

struct Deleting {
    change: usize,
    generation: String,
    place: Option<String>,
    own: String,
    itself: bool,
    consent: bool,
    deletion: Deletion,
    holds: Option<String>,
    contents: Contents,
    reaches: BTreeSet<Place>,
}

impl Deleting {
    fn new(
        change: usize,
        generation: String,
        (place, own): Place,
        consent: bool,
        deletion: Deletion,
        (holds, contents): (Option<String>, Contents),
    ) -> Self {
        let reaches = contents
            .objects
            .iter()
            .map(|inside| location(inside, &place))
            .collect();
        Deleting {
            change,
            generation,
            place,
            own,
            itself: deletion != Deletion::Updated,
            consent,
            deletion,
            holds,
            contents,
            reaches,
        }
    }

    fn place(&self) -> Place {
        (self.place.clone(), self.own.clone())
    }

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

#[derive(Default)]
struct Found {
    loses: Option<String>,
    kind: Option<String>,
    held: Option<String>,
    acts: Vec<String>,
    with: Vec<Place>,
    by: Vec<usize>,
}

enum Refusal {
    Kept(Place, Kept),
    Held(Inside),
    Data(Inside),
    Unseen(Unseen),
    Waits(Inside),
}

#[derive(Default)]
struct Decision {
    lines: BTreeMap<usize, Vec<Gone>>,
    refusals: BTreeMap<usize, Vec<Refusal>>,
    after: BTreeMap<usize, BTreeSet<(usize, String)>>,
}

impl Decision {
    fn say(&mut self, index: usize, loss: Gone) {
        self.lines.entry(index).or_default().push(loss);
    }

    fn refuse(&mut self, index: usize, why: Refusal) {
        self.refusals.entry(index).or_default().push(why);
    }
}

fn innermost(deleting: &[Deleting], among: &[usize]) -> usize {
    let inside = |inner: usize, outer: usize| {
        inner != outer && deleting[outer].reaches.contains(&deleting[inner].place())
    };
    *among
        .iter()
        .find(|&&candidate| !among.iter().any(|&other| inside(other, candidate)))
        .unwrap_or(&among[0])
}

fn decide(deleting: &[Deleting], kept: &BTreeMap<Place, Kept>) -> Decision {
    let mut decision = Decision::default();
    let deleted: BTreeSet<Place> = deleting
        .iter()
        .filter(|d| d.itself)
        .map(Deleting::place)
        .collect();
    let mut order: Vec<Place> = Vec::new();
    let mut found: BTreeMap<Place, Found> = BTreeMap::new();
    let mut own: Vec<(usize, &Inside)> = Vec::new();
    for (index, d) in deleting.iter().enumerate() {
        for inside in &d.contents.objects {
            let at = location(inside, &d.place);
            if at == d.place() {
                own.push((index, inside));
                continue;
            }
            let object = found.entry(at.clone()).or_insert_with(|| {
                let with = inside
                    .with
                    .iter()
                    .map(|address| (at.0.clone(), address.clone()))
                    .collect();
                order.push(at);
                Found {
                    loses: inside.loses.clone(),
                    kind: inside.kind.clone(),
                    held: inside.held.clone(),
                    acts: inside.acts.clone(),
                    with,
                    by: Vec::new(),
                }
            });
            object.by.push(index);
        }
    }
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
            decision.say(index, Gone::Loses(what.clone()));
        }
        if d.itself {
            for act in &d.contents.acts {
                decision.say(index, Gone::Acts(act.clone()));
            }
        }
    }
    for (index, inside) in own {
        let d = &deleting[index];
        let at = d.place();
        if !d.itself {
            if let Some(keeper) = kept.get(&at) {
                decision.refuse(index, Refusal::Kept(at, keeper.clone()));
            }
            continue;
        }
        let Some(loses) = &inside.loses else {
            continue;
        };
        if d.consent {
            decision.say(index, Gone::Loses(loses.clone()));
        } else {
            let mut loss = Inside::at(at.1);
            loss.loses = inside.loses.clone();
            decision.refuse(index, Refusal::Data(loss));
        }
    }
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
        if !going.contains(at) || deleted.contains(at) {
            continue;
        }
        let most = innermost(deleting, &object.by);
        let d = &deleting[most];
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
                decision
                    .after
                    .entry(taker)
                    .or_default()
                    .insert((release, at.1.clone()));
            }
        }
        if let Some(keeper) = kept.get(at) {
            decision.refuse(most, Refusal::Kept(at.clone(), keeper.clone()));
            continue;
        }
        if object.held.is_some() {
            decision.refuse(most, Refusal::Held(d.object(at, object)));
            continue;
        }
        if object.loses.is_some() && !object.by.iter().any(|&i| deleting[i].consent) {
            decision.refuse(most, Refusal::Data(d.object(at, object)));
            continue;
        }
        decision.say(most, Gone::Object(d.object(at, object)));
        for act in &object.acts {
            for &index in &object.by {
                could_not(Unseen::acting(act, &at.1), index);
            }
        }
    }
    let covered = |i: usize| {
        deleting[i].consent
            || deleting
                .iter()
                .any(|outer| outer.consent && outer.reaches.contains(&deleting[i].place()))
    };
    for (what, by) in unseen {
        let lacking: Vec<usize> = by.iter().copied().filter(|&i| !covered(i)).collect();
        if lacking.is_empty() {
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
            decision.say(most, Gone::Unseen(what));
        } else {
            for i in lacking {
                decision.refuse(i, Refusal::Unseen(what.clone()));
            }
        }
    }
    for (index, d) in deleting.iter().enumerate() {
        for what in &d.contents.spared {
            decision.say(index, Gone::Spared(what.clone()));
        }
        for waited in &d.contents.waits {
            let at = location(waited, &d.place);
            if !going.contains(&at)
                && waited
                    .with
                    .iter()
                    .all(|key| going.contains(&(at.0.clone(), key.clone())))
            {
                decision.refuse(index, Refusal::Waits(waited.clone()));
            }
        }
    }
    decision
}

impl Engine<'_> {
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
                    expected: None,
                    circle: &[],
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
                    changes[index].generation(&removal.instance),
                    consent,
                    deletion,
                    answer,
                )),
                Err(error) => problems.push(error.context(changes[index].id.clone())),
            }
        }
        for (index, (resource, decision)) in document.resources.iter().zip(decided).enumerate() {
            let change = &changes[index];
            if decision.takes.is_empty() {
                continue;
            }
            deleting.push(Deleting::new(
                index,
                decision.instance.clone(),
                change.generation(&decision.instance),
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
        let mut decision = decide(&deleting, &kept);
        let updated: BTreeMap<Place, String> = changes
            .iter()
            .filter(|change| change.action == Action::Update)
            .filter_map(|change| rows.get(&change.id))
            .map(|row| (recorded(claims, row, None).0, row.id().to_owned()))
            .collect();
        for (index, refusals) in &mut decision.refusals {
            let d = &deleting[*index];
            if matches!(
                d.deletion,
                Deletion::Updated | Deletion::Replaced { keep: false }
            ) {
                continue;
            }
            refusals.retain(|refusal| {
                let Refusal::Waits(object) = refusal else {
                    return true;
                };
                let Some(id) = updated.get(&location(object, &d.place)) else {
                    return true;
                };
                changes[d.change].after.push(id.clone());
                false
            });
            changes[d.change].after.sort();
            changes[d.change].after.dedup();
        }
        decision.refusals.retain(|_, refusals| !refusals.is_empty());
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
            let errors = self.refused(change, d, refusals);
            let mut reasons = Vec::new();
            let mut companions = Vec::new();
            if !d.itself {
                for line in &change.lines {
                    match line {
                        Line::Note(reason) => reasons.push(reason.clone()),
                        Line::Goes {
                            generation,
                            what: Gone::Object(object),
                        } if generation == &d.generation => companions.push(address(object)),
                        _ => (),
                    }
                }
            }
            if reasons.is_empty() {
                problems.extend(errors);
            } else {
                if !companions.is_empty() {
                    reasons.push(format!(
                        "This also deletes {}",
                        super::planning::list(&companions)
                    ));
                }
                let cause = reasons.join(". ");
                problems.extend(errors.into_iter().map(|error| error.context(cause.clone())));
            }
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
        let gone: BTreeSet<Place> = now
            .iter()
            .flat_map(|d| {
                let objects = d.contents.objects.iter();
                let sure = objects.filter(|inside| d.itself || inside.with.is_empty());
                sure.map(|inside| location(inside, &d.place))
                    .chain(d.itself.then(|| d.place()))
            })
            .collect();
        let mut kept = BTreeMap::new();
        let mut deleted = Vec::new();
        for (place, at) in &later {
            if at.kept.retains || at.kept.protected {
                kept.insert(place.clone(), at.kept.clone());
            } else {
                deleted.push((place, at));
            }
        }
        let answers = join_all(deleted.iter().map(|(_, at)| async move {
            let Some(row) = rows.get(&at.kept.id) else {
                return Ok(Default::default());
            };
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
                expected: None,
                circle: &[],
            };
            self.ask(row, &at.provider, request).await
        }))
        .await;
        let mut deleting = Vec::new();
        for ((place, at), answer) in deleted.into_iter().zip(answers) {
            let (holds, mut contents) = answer.map_err(|error| error.context(&at.kept.id))?;
            contents
                .objects
                .retain(|inside| !gone.contains(&location(inside, &place.0)));
            deleting.push(Deleting::new(
                at.change.unwrap_or(usize::MAX),
                at.instance.clone(),
                place.clone(),
                at.consent,
                Deletion::Destroyed,
                (holds, contents),
            ));
        }
        let mut decision = decide(&deleting, &kept);
        for candidate in candidates {
            let change = &mut changes[candidate];
            if later
                .values()
                .any(|at| at.change == Some(candidate) && at.kept.protected)
            {
                change.lines.push(Line::Stops(Stop::Protected {
                    by: change.id.clone(),
                }));
                continue;
            }
            let Some(index) = deleting.iter().position(|d| d.change == candidate) else {
                continue;
            };
            if let Some(stops) = decision.refusals.remove(&index) {
                for refusal in stops {
                    change.lines.push(Line::Stops(match refusal {
                        Refusal::Kept(_, keeper) if keeper.protected => {
                            Stop::Protected { by: keeper.id }
                        }
                        Refusal::Kept(at, keeper) => Stop::Kept {
                            object: deleting[index].object(&at, &Found::default()),
                            by: keeper.id,
                        },
                        Refusal::Data(object) => Stop::Data(object),
                        Refusal::Held(object) => Stop::Held(object),
                        Refusal::Unseen(what) => Stop::Unseen(what),
                        Refusal::Waits(object) => Stop::Waits(object),
                    }));
                }
            } else if let Some(lines) = decision.lines.remove(&index) {
                change.lines.extend(lines.into_iter().map(Line::OnRemoval));
            }
        }
        Ok(())
    }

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

    fn refused(&self, change: &Change, d: &Deleting, refusals: Vec<Refusal>) -> Vec<Error> {
        let id = change.id.as_str();
        let verb = match change.action {
            _ if d.itself => "deletes",
            Action::Create => "creates",
            Action::Adopt => "adopts",
            _ => "updates",
        };
        let mut errors = Vec::new();
        let mut data = Vec::new();
        let mut unseen = Vec::new();
        let mut waits = BTreeMap::new();
        for refusal in refusals {
            match refusal {
                Refusal::Kept(at, keeper) => errors.push(self.keeps_inside(id, verb, d, &at, &keeper)),
                Refusal::Held(object) => errors.push(
                    Error::conflict(format!(
                        "this plan {} {}, which takes {} with it, and that object is held by {}: Spelter deletes nothing another stack holds, with the program's word or without. Delete it from that stack first, or keep {id}",
                        verb,
                        d.own,
                        address(&object),
                        object.held.as_deref().unwrap_or("another stack"),
                    ))
                    .context(id.to_owned()),
                ),
                Refusal::Data(object) => data.push(object),
                Refusal::Unseen(what) => unseen.push(what),
                Refusal::Waits(object) => {
                    let blocked = object.with.first().unwrap_or(&d.own);
                    waits.entry(blocked.clone()).or_insert_with(Vec::new).push(address(&object));
                }
            }
        }
        if !data.is_empty() || !unseen.is_empty() {
            errors.push(self.takes_without_word(id, verb, d, &data, &unseen));
        }
        for (blocked, objects) in waits {
            errors.push(
                Error::conflict(format!(
                    "{blocked} cannot be deleted while {} {} still there. Delete {} in the same plan, or {}",
                    super::planning::list(&objects),
                    if objects.len() == 1 { "is" } else { "are" },
                    if objects.len() == 1 { "it" } else { "them" },
                    if d.itself { format!("keep {id}") } else { format!("change {id} so it keeps {blocked}") },
                ))
                .context(id.to_owned()),
            );
        }
        errors
    }

    fn keeps_inside(
        &self,
        container: &str,
        verb: &str,
        d: &Deleting,
        at: &Place,
        keeper: &Kept,
    ) -> Error {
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
                "this plan {verb} {} but would delete the object it {how} as {}. {advice}",
                d.own, keeper.id
            ))
            .context(container.to_owned());
        }
        Error::conflict(format!(
            "this plan {} {}, which takes {address} with it, and the plan {how} that object as {}. {advice}",
            verb, d.own, keeper.id
        ))
        .context(container.to_owned())
    }

    fn takes_without_word(
        &self,
        id: &str,
        verb: &str,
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
        Error::conflict(format!(
            "this plan {verb} {}, which takes with it {}. {advice}",
            d.own,
            parts.join(", and ")
        ))
        .context(id.to_owned())
    }
}

pub(super) fn takes_anything(action: Action) -> bool {
    matches!(action, Action::Update | Action::Create | Action::Adopt)
}

pub(super) fn deletions(change: &Change) -> impl Iterator<Item = &crate::Removal> {
    change
        .removals
        .iter()
        .filter(|removal| removal.disposition.deletes())
}

fn planned<'a>(
    claims: &Claims,
    resource: &spelter_core::Resource,
    decision: &'a Decided,
    declared: bool,
) -> Option<(Place, Kept, &'a Sealed)> {
    let inputs = decision.expect.as_ref()?;
    if resource.lookup || resource.kind == spelter_core::ACTION {
        return None;
    }
    let key = claims
        .planned
        .get(&resource.id)
        .cloned()
        .unwrap_or_else(|| decision.instance.clone());
    let place = claims.destination(&resource.kind, &resource.provider);
    let kept = Kept {
        id: resource.id.clone(),
        declared,
        retains: resource.on_removal.retains(),
        protected: resource.protect,
    };
    Some(((place, key), kept, &inputs.props))
}

fn recorded(claims: &Claims, row: &Row, old: Option<&spelter_core::Retired>) -> (Place, Kept) {
    let now = row.current();
    let (instance, config, place) = match old {
        Some(g) => (g.instance(), g.provider(), g.destination()),
        None => (now.instance(), now.provider(), now.destination()),
    };
    let key = claims
        .address(row, instance)
        .unwrap_or_else(|| instance.to_owned());
    let place = place
        .map(str::to_owned)
        .or_else(|| claims.destination(row.kind(), config));
    let kept = Kept {
        id: row.id().to_owned(),
        declared: false,
        retains: row.retain(),
        protected: row.protect(),
    };
    ((place, key), kept)
}

fn kept(
    document: &Document,
    rows: &BTreeMap<String, Row>,
    claims: &Claims,
    decided: &[Decided],
    deleted: &BTreeSet<(String, String)>,
) -> BTreeMap<Place, Kept> {
    let mut kept = BTreeMap::new();
    for (resource, decision) in document.resources.iter().zip(decided) {
        if let Some((place, holder, _)) = planned(claims, resource, decision, true) {
            kept.insert(place, holder);
        }
    }
    for row in rows.values() {
        for old in std::iter::once(None).chain(row.retired().iter().map(Some)) {
            let instance = old.map_or_else(|| row.current().instance(), |g| g.instance());
            if deleted.contains(&(row.id().to_owned(), instance.to_owned())) {
                continue;
            }
            let (place, holder) = recorded(claims, row, old);
            kept.entry(place).or_insert(holder);
        }
    }
    kept
}

struct Later {
    kept: Kept,
    change: Option<usize>,
    instance: String,
    props: Sealed,
    provider: ProviderConfig,
    consent: bool,
}

fn later(
    document: &Document,
    rows: &BTreeMap<String, Row>,
    claims: &Claims,
    decided: &[Decided],
    changes: &[Change],
) -> BTreeMap<Place, Later> {
    let mut later = BTreeMap::new();
    for (index, (resource, decision)) in document.resources.iter().zip(decided).enumerate() {
        let Some((place, kept, props)) = planned(claims, resource, decision, false) else {
            continue;
        };
        later.insert(
            place,
            Later {
                kept,
                change: Some(index),
                instance: decision.instance.clone(),
                props: props.clone(),
                provider: resource.provider.clone(),
                consent: resource.on_removal == OnRemoval::Destroy,
            },
        );
    }
    let planned: BTreeSet<&str> = changes.iter().map(|change| change.id.as_str()).collect();
    for row in rows.values().filter(|row| !planned.contains(row.id())) {
        let current = row.current();
        let (place, kept) = recorded(claims, row, None);
        later.entry(place).or_insert_with(|| Later {
            kept,
            change: None,
            instance: current.instance().to_owned(),
            props: current.inputs().props.clone(),
            provider: current.provider().clone(),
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
            (None, own.into()),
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

        let mut claim = widget("claim");
        claim.with = vec!["a".into(), "b".into()];
        let mut owner = deleting(0, "a", true, vec![claim]);
        let mut mount = widget("reader");
        mount.with.push("claim".into());
        owner.contents.waits.push(mount);
        let mut owners = vec![owner];
        assert!(decide(&owners, &BTreeMap::new()).refusals.is_empty());
        owners.push(deleting(1, "b", true, vec![]));
        assert!(matches!(
            decide(&owners, &BTreeMap::new()).refusals[&0].as_slice(),
            [Refusal::Waits(_)]
        ));
    }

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
