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
        let Envelope { sha256, review } =
            serde_json::from_value(value.clone()).map_err(|error| {
                let saved = value["review"]["executable"].as_str();
                if saved.is_some_and(|saved| executable().is_ok_and(|this| this != saved)) {
                    another_build()
                } else {
                    error.into()
                }
            })?;
        let mut plan = Self {
            sha256,
            review,
            pins: BTreeMap::new(),
            effects: Vec::new(),
        };
        if plan.review.format != FORMAT
            || fingerprint(&plan.review)? != plan.sha256
            || serde_json::to_value(&plan)? != value
        {
            return Err(Error::invalid("saved plan format or digest mismatch"));
        }
        (plan.pins, plan.effects) = plan.review.derive()?;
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
            || document.resources.len() != plan.review.steps.len()
            || (plan.review.destroy && !document.resources.is_empty())
        {
            return Err(Error::invalid("invalid saved declaration"));
        }
        if plan
            .review
            .sources
            .keys()
            .any(|id| !plan.review.steps.contains_key(id))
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
                .pins
                .get(&resource.id)
                .ok_or_else(|| Error::invalid("missing approved resource"))?;
            let op = &pin.effect;
            let change = plan
                .review
                .changes
                .get(index)
                .ok_or_else(|| Error::invalid("missing reviewed change"))?;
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
            let id = &resource.id;
            let unpinned = pin.description.unpinned.join(", ");
            let refusal = if change.adopting {
                Some("needs explicit ownership transfer before saving a plan".to_owned())
            } else if let Some(field) = super::private_permission(resource, &pin.inputs) {
                Some(format!(
                    "has private permission statements in {field}. Only public permissions and named secrets can be approved"
                ))
            } else if !unpinned.is_empty() && !resource.lookup {
                Some(format!(
                    "needs pinned artifact digests for a saved plan ({unpinned})"
                ))
            } else if (change.target.as_deref()).is_none_or(|t| t.is_empty() || t == op.instance) {
                Some("needs a provider physical_key for saved plans".to_owned())
            } else {
                None
            };
            if let Some(refusal) = refusal {
                return Err(Error::invalid(format!("{id} {refusal}")));
            }
            if change.id != resource.id
                || change.kind != resource.kind
                || change.provider != resource.provider
                || change.conditional
                || resource.lookup != (op.action == Action::Read)
                || op.instance.is_empty()
                || op.instance.len() > 256
                || !matches!(
                    op.action,
                    Action::Create | Action::Update | Action::Replace | Action::Read | Action::Noop
                )
            {
                return Err(Error::invalid(format!("invalid authority for {id}")));
            }
        }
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
                let forgets =
                    prior.on_removal.retains() || current.disposition == Disposition::Replaced;
                if prior.protect
                    || forgets != (change.action == Action::Forget)
                    || change.renamed_from.is_some()
                    || change.protect.is_some()
                    || change.on_removal.is_some()
                    || change.leftovers + 1 != change.removals.len()
                    || current.target != change.target
                    || current.destination != change.destination
                    || current.provider != change.provider
                    || plan.review.steps.contains_key(&change.id)
                    || change
                        .removals
                        .iter()
                        .any(|removal| removal.disposition == Disposition::BeforeReplacement)
                {
                    return Err(Error::invalid("invalid removal target"));
                }
            }
            let retain = match document.resources.get(i) {
                Some(resource) => resource.on_removal.retains(),
                None => (plan.review.base.get(&change.id))
                    .is_some_and(|prior| prior.on_removal.retains()),
            };
            for removal in &change.removals {
                if (removal.disposition == Disposition::Retain) != retain {
                    return Err(Error::invalid("inconsistent retention policy"));
                }
                if removal.disposition.deletes()
                    && (removal.target.as_deref())
                        .is_none_or(|t| t.is_empty() || t == removal.instance)
                {
                    return Err(Error::invalid(format!(
                        "{} has no physical key for reviewed deletion",
                        change.id
                    )));
                }
            }
        }
        subset(&plan.effects, &[])?;
        Ok(plan)
    }
}
