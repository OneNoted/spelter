use std::collections::{BTreeMap, BTreeSet};

use futures_util::{StreamExt, TryStreamExt};
use spelter_core::{ACTION, ByHand, Error, Identity, Observe, Result, ResultExt, Row};

use super::Engine;
use super::contents::deletions;
use crate::plan::Change;

pub(crate) type Findings = BTreeMap<String, Vec<ByHand>>;

pub(crate) fn sentence(found: &ByHand) -> String {
    match found {
        ByHand::Found { what, undo, .. } => {
            format!("{what} Spelter leaves it as it is. To undo it: `{undo}`")
        }
        ByHand::Unseen(unseen) => format!("Nobody looked for {}: {}.", unseen.what, unseen.why),
    }
}

pub(crate) struct Asked {
    id: String,
    instance: String,
    found: Vec<ByHand>,
}

impl Engine<'_> {
    pub(crate) async fn by_hand(
        &self,
        (stack, stage): (&str, &str),
        rows: &BTreeMap<String, Row>,
        wanted: impl Fn(&Row) -> bool,
    ) -> Result<Vec<Asked>> {
        let mut ours = BTreeSet::new();
        let mut asking = Vec::new();
        for row in rows.values().filter(|row| row.kind() != ACTION) {
            let wanted = wanted(row);
            let current = row.current();
            let current = (
                current.provider(),
                current.instance(),
                current.naming_id(),
                &current.inputs().props,
                current.attrs(),
            );
            let retired = row.retired().iter().map(|old| {
                (
                    old.provider(),
                    old.instance(),
                    old.naming_id(),
                    old.props(),
                    old.attrs(),
                )
            });
            for (config, instance, naming_id, props, attrs) in
                std::iter::once(current).chain(retired)
            {
                let Some(provider) = self.providers.select(row.kind(), config) else {
                    continue;
                };
                let identity = Identity {
                    stack,
                    stage,
                    id: row.id(),
                    instance,
                    naming_id,
                };
                ours.extend(provider.physical_key(identity, props));
                if wanted {
                    let request = Observe {
                        identity,
                        props,
                        attrs,
                    };
                    asking.push((provider, request));
                }
            }
        }
        let ours = &ours;
        let asked = asking.into_iter().map(|(provider, request)| async move {
            let Identity { id, instance, .. } = request.identity;
            let found = self.patiently(id, || provider.by_hand(request, ours)).await;
            Ok(Asked {
                id: id.to_owned(),
                instance: instance.to_owned(),
                found: found.with_context(|| format!("checking {id}"))?,
            })
        });
        futures_util::stream::iter(asked)
            .buffered(self.options.concurrency.max(1))
            .try_collect()
            .await
    }
}

pub(crate) fn findings(asked: Vec<Asked>) -> Findings {
    let mut findings = Findings::new();
    for asked in asked.into_iter().filter(|asked| !asked.found.is_empty()) {
        findings.entry(asked.id).or_default().extend(asked.found);
    }
    findings
}

pub(super) fn blocked(asked: &[Asked], changes: &[Change]) -> Vec<Error> {
    let going: BTreeSet<_> = changes
        .iter()
        .flat_map(|change| {
            deletions(change).map(|removal| (change.id.as_str(), removal.instance.as_str()))
        })
        .collect();
    let going = |asked: &&Asked| going.contains(&(asked.id.as_str(), asked.instance.as_str()));
    let mut problems = Vec::new();
    for asked in asked.iter().filter(going) {
        for found in &asked.found {
            if let ByHand::Found {
                what,
                undo,
                blocks: true,
            } = found
            {
                let refusal = format!(
                    "{what} Spelter does not remove it, and the object cannot be deleted while it is there. To undo it: `{undo}`"
                );
                problems.push(Error::conflict(refusal).context(asked.id.clone()));
            }
        }
    }
    problems
}
