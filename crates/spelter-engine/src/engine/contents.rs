//! What goes with a generation that a plan deletes: asked of its provider
//! while planning, said under the change, and held to what the plan keeps.

use super::{Claims, Engine, naming_id};
use crate::plan::{Action, Change, Decided, Fact, Line, When};
use crate::{Advice, Disposition};
use spelter_core::{
    Contained, Contents, DeleteReason, Document, Error, Identity, Observe, Result, Row,
};
use std::collections::{BTreeMap, BTreeSet};

/// An address at a destination.
type Place = (Option<String>, String);

/// What the plan keeps at an address, and how.
struct Kept {
    id: String,
    declared: bool,
}

impl Engine<'_> {
    /// Ask the provider of every generation the plan deletes, and of every
    /// resource whose retention it turns off, what goes with it. Say it
    /// under the change. Refuse a plan that would delete, with something it
    /// deletes, an object it keeps: one it retains, forgets or declares.
    pub(super) async fn contents(
        &self,
        document: &Document,
        rows: &BTreeMap<String, Row>,
        claims: &Claims,
        decided: &[Decided],
        changes: &mut [Change],
    ) -> Result<Vec<Error>> {
        let deleted: BTreeSet<(String, String)> = changes
            .iter()
            .flat_map(|change| {
                change
                    .removals
                    .iter()
                    .filter(|removal| removal.disposition != Disposition::Retain)
                    .map(|removal| (change.id.clone(), removal.instance.clone()))
            })
            .collect();
        let kept = kept(document, rows, claims, decided, &deleted);
        let mut problems = Vec::new();
        for (index, change) in changes.iter_mut().enumerate() {
            let Some(row) = rows.get(&change.id) else {
                continue;
            };
            let mut lines = Vec::new();
            for removal in change
                .removals
                .iter()
                .filter(|removal| removal.disposition != Disposition::Retain)
            {
                let reason = if removal.disposition == Disposition::BeforeReplacement {
                    DeleteReason::MakingWay
                } else if change.action == Action::Delete
                    && removal.instance == row.current().instance()
                {
                    DeleteReason::Removed
                } else {
                    DeleteReason::Replaced
                };
                let old = removal.generation(row)?;
                let identity = Identity {
                    stack: &document.stack,
                    stage: &document.stage,
                    id: row.id(),
                    instance: old.instance(),
                    naming_id: old.naming_id(),
                };
                let target = Observe {
                    identity,
                    props: old.props(),
                    attrs: old.attrs(),
                };
                let place = removal.destination.as_deref();
                let own = removal.target.as_deref().unwrap_or(&removal.instance);
                let answer = self
                    .ask(
                        row,
                        old.provider(),
                        target,
                        Some(reason),
                        place,
                        own,
                        claims,
                    )
                    .await;
                let contained = match answer {
                    Ok(contained) => contained,
                    Err(error) => {
                        problems.push(error.context(change.id.clone()));
                        continue;
                    }
                };
                for inside in &contained.objects {
                    let at = (place.map(str::to_owned), inside.address.clone());
                    if let Some(keeper) = kept.get(&at) {
                        problems.push(keeps_inside(self, &change.id, own, &inside.address, keeper));
                    }
                }
                lines.extend(said(contained, When::Now, &removal.instance, place, claims));
            }
            // Opting out of keeping it says what its removal will take.
            if change
                .on_removal
                .is_some_and(|on_removal| !on_removal.retains())
                && let Some(resource) = document.resources.get(index)
                && let Some(inputs) = decided.get(index).and_then(|d| d.expect.as_ref())
            {
                let instance = &decided[index].instance;
                let identity = Identity {
                    stack: &document.stack,
                    stage: &document.stage,
                    id: &resource.id,
                    instance,
                    naming_id: naming_id(Some(row), instance),
                };
                let attrs = (row.current().instance() == instance)
                    .then(|| row.current().attrs())
                    .flatten();
                let target = Observe {
                    identity,
                    props: &inputs.props,
                    attrs,
                };
                let place = change.destination.as_deref();
                let own = change.target.as_deref().unwrap_or(instance);
                match self
                    .ask(row, &resource.provider, target, None, place, own, claims)
                    .await
                {
                    Ok(contained) => {
                        lines.extend(said(contained, When::OnRemoval, instance, place, claims))
                    }
                    Err(error) => problems.push(error.context(change.id.clone())),
                }
            }
            change.lines.extend(lines);
        }
        Ok(problems)
    }

    /// Ask the provider of one generation what goes with it.
    #[allow(clippy::too_many_arguments)]
    async fn ask(
        &self,
        row: &Row,
        config: &spelter_core::ProviderConfig,
        target: Observe<'_>,
        reason: Option<DeleteReason>,
        place: Option<&str>,
        own: &str,
        claims: &Claims,
    ) -> Result<Contained> {
        let provider = self.provider_of(row, config)?;
        let known: Vec<String> = claims
            .known(place)
            .into_iter()
            .filter(|key| key != own)
            .collect();
        self.patiently(row.id(), || {
            provider.contents(Contents {
                target,
                reason,
                known: &known,
            })
        })
        .await
    }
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

/// The lines that say what goes with one generation.
fn said(
    contained: Contained,
    when: When,
    generation: &str,
    place: Option<&str>,
    claims: &Claims,
) -> Vec<Line> {
    let line = |fact| Line {
        when,
        generation: Some(generation.to_owned()),
        fact,
    };
    let mut lines: Vec<Line> = contained
        .loses
        .map(Fact::Loses)
        .map(line)
        .into_iter()
        .collect();
    for inside in contained.objects {
        let declared = claims.owner(place, &inside.address).map(str::to_owned);
        lines.push(line(Fact::Contains {
            address: inside.address,
            declared,
            loses: inside.loses,
        }));
    }
    lines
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
