//! Validate untrusted files before rendering a review or opening a provider.
use std::collections::BTreeSet;

use super::*;
use spelter_core::OnRemoval;

impl SavedPlan {
    /// Reject a changed, non-canonical or incomplete authorization at the file boundary.
    pub fn read(value: Value) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Envelope {
            sha256: String,
            review: Review,
        }
        let Envelope { sha256, review } = serde_json::from_value(value.clone())?;
        let plan = Self { sha256, review };
        if plan.review.format != FORMAT
            || fingerprint(&plan.review)? != plan.sha256
            || serde_json::to_value(&plan)? != value
        {
            return Err(Error::invalid("saved plan format or digest mismatch"));
        }
        let document = plan.document()?;
        document.check_closed()?;
        if let Some(selection) = &plan.review.selection {
            selection.check(&document)?;
            if document.resources.len() != plan.changes().len()
                || plan
                    .changes()
                    .iter()
                    .any(|change| change.renamed_from.is_some())
            {
                return Err(Error::invalid(
                    "a partial plan cannot remove or rename resources",
                ));
            }
        }
        if document.write() != plan.review.document
            || document.resources.len() != plan.review.resources.len()
            || (plan.review.destroy && !document.resources.is_empty())
        {
            return Err(Error::invalid("invalid saved declaration"));
        }
        if plan
            .review
            .sources
            .keys()
            .any(|id| !plan.review.resources.contains_key(id))
        {
            return Err(Error::invalid("invalid declaration sources"));
        }
        let moved: BTreeSet<_> = plan
            .changes()
            .iter()
            .filter_map(|change| change.renamed_from.as_deref())
            .collect();
        for (index, resource) in document.resources.iter().enumerate() {
            let pin = plan
                .review
                .resources
                .get(&resource.id)
                .ok_or_else(|| Error::invalid("missing approved resource"))?;
            let op = &pin.effect;
            let change = plan
                .review
                .changes
                .get(index)
                .ok_or_else(|| Error::invalid("missing reviewed change"))?;
            // A simultaneous rename can vacate an ID that the stack reuses.
            let prior = match &change.renamed_from {
                Some(from)
                    if resource.former.contains(from) && plan.review.base.contains_key(from) =>
                {
                    plan.review.base.get(from)
                }
                Some(_) => return Err(Error::invalid("invalid previous resource ID")),
                None if moved.contains(resource.id.as_str()) => None,
                None => plan.review.base.get(&resource.id),
            };
            let protect = (!resource.lookup
                && resource.protect != prior.is_some_and(|p| p.protect))
            .then_some(resource.protect);
            let on_removal = (!resource.lookup
                && resource.on_removal != prior.map_or(OnRemoval::Delete, |p| p.on_removal))
            .then_some(resource.on_removal);
            if change.protect != protect || change.on_removal != on_removal {
                return Err(Error::invalid(format!(
                    "inconsistent lifecycle policy for {}",
                    resource.id
                )));
            }
            if (!pin.description.unpinned.is_empty() && !resource.lookup)
                || op.id != resource.id
                || op.kind != resource.kind
                || op.provider != resource.provider
                || op.stack != document.stack
                || op.stage != document.stage
                || op.inputs != fingerprint(&pin.inputs)?
                || super::private_permission(resource, &pin.inputs).is_some()
                || op.target.is_empty()
                || op.permissions
                    != fingerprint(&AccessReport::new(resource, &pin.inputs, &pin.description))?
                || op.id != change.id
                || op.kind != change.kind
                || op.action != change.action
                || op.provider != change.provider
                || op.destination != change.destination
                || change.target.as_ref() != Some(&op.target)
                || change.conditional
                || resource.lookup != (op.action == Action::Read)
                || op.instance.is_empty()
                || op.instance.len() > 256
                || !matches!(
                    op.action,
                    Action::Create | Action::Update | Action::Replace | Action::Read | Action::Noop
                )
            {
                return Err(Error::invalid(format!(
                    "invalid authority for {}",
                    resource.id
                )));
            }
        }
        // Every destructive effect must be visible to the reviewer, including
        // earlier generations, their original accounts and replacement order.
        let mut cleanup = plan.review.cleanup.iter();
        for (i, change) in plan.changes().iter().enumerate() {
            let orphan = i >= document.resources.len();
            if change.adopting
                || orphan != matches!(change.action, Action::Delete | Action::Forget)
                || change.leftovers > change.removals.len()
                || change.removals.len() > change.leftovers + 1
            {
                return Err(Error::invalid("invalid review of removed generations"));
            }
            if orphan {
                let current = change
                    .removals
                    .last()
                    .ok_or_else(|| Error::invalid("missing removal"))?;
                let prior = plan
                    .review
                    .base
                    .get(&change.id)
                    .ok_or_else(|| Error::invalid("removal without a previous row"))?;
                if prior.protect
                    || prior.on_removal.retains() != (change.action == Action::Forget)
                    || change.renamed_from.is_some()
                    || change.protect.is_some()
                    || change.on_removal.is_some()
                    || change.leftovers + 1 != change.removals.len()
                    || current.target != change.target
                    || current.destination != change.destination
                    || current.provider != change.provider
                    || plan.review.resources.contains_key(&change.id)
                {
                    return Err(Error::invalid("invalid removal target"));
                }
            }
            let retain = document
                .resources
                .get(i)
                .map_or(change.action == Action::Forget, |r| r.on_removal.retains());
            for removal in &change.removals {
                if (removal.disposition == Disposition::Retain) != retain {
                    return Err(Error::invalid("inconsistent retention policy"));
                }
                if retain {
                    continue;
                }
                let op = cleanup
                    .next()
                    .ok_or_else(|| Error::invalid("missing cleanup authority"))?;
                if op.action != Action::Delete
                    || op.stack != document.stack
                    || op.stage != document.stage
                    || op.id != change.id
                    || op.kind != change.kind
                    || op.instance != removal.instance
                    || op.provider != removal.provider
                    || op.destination != removal.destination
                    || Some(&op.target) != removal.target.as_ref()
                    || op.delete_first != (removal.disposition == Disposition::BeforeReplacement)
                {
                    return Err(Error::invalid("invalid cleanup authority"));
                }
            }
        }
        if cleanup.next().is_some() {
            return Err(Error::invalid("cleanup outside the displayed plan"));
        }
        let effects = plan.effects();
        subset(&effects, &[])?;
        Ok(plan)
    }
}

impl Review {
    /// Before the first checkpoint we can compare the explanatory diffs
    /// directly. After a partial apply, the baseline has changed. Check the
    /// remaining work against the original pins and confirmed rows instead.
    pub(super) fn check_display(&self, candidate: &Self) -> Result<()> {
        if candidate.base != self.base {
            return Ok(());
        }
        if candidate.changes.len() != self.changes.len() {
            return Err(Error::conflict(
                "the locked plan has a different set of changes",
            ));
        }
        for (new, old) in candidate.changes.iter().zip(&self.changes) {
            // An operator may have repaired drift between review and apply.
            let repaired = new.action == Action::Noop
                && old.action != Action::Noop
                && new.id == old.id
                && new.renamed_from == old.renamed_from
                && new.protect == old.protect
                && new.on_removal == old.on_removal
                && new.removals == old.removals;
            if !fewer(new, old) && !repaired {
                return Err(Error::conflict(format!(
                    "{} differs from the displayed review. Plan again",
                    new.id
                )));
            }
        }
        Ok(())
    }
}

/// Whether `new` is the change `old` showed, or the same with less going:
/// an object the review named going, or what could not be looked into,
/// is gone already. A plan may take less than its review showed, never
/// more and never anything else.
fn fewer(new: &Change, old: &Change) -> bool {
    use crate::plan::{Gone, Line};
    let (mut new, mut old) = (new.compared(), old.compared());
    let (lines, shown) = (
        std::mem::take(&mut new.lines),
        std::mem::take(&mut old.lines),
    );
    if new != old {
        return false;
    }
    let mut shown = shown.into_iter();
    'lines: for line in lines {
        for was in shown.by_ref() {
            if was == line {
                continue 'lines;
            }
            let less = matches!(
                was,
                Line::Goes {
                    what: Gone::Object(_) | Gone::Unseen(_),
                    ..
                } | Line::OnRemoval(Gone::Object(_) | Gone::Unseen(_))
            );
            if !less {
                return false;
            }
        }
        return false;
    }
    shown.all(|was| {
        matches!(
            was,
            Line::Goes {
                what: Gone::Object(_) | Gone::Unseen(_),
                ..
            } | Line::OnRemoval(Gone::Object(_) | Gone::Unseen(_))
        )
    })
}
