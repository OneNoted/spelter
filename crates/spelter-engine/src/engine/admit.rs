use super::wording;
use crate::plan::{Action, Change, Decided};
use spelter_core::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum More {
    Adopts,
    Action,
    DeletesFirst,
    Inputs,
    Target,
}

pub(crate) fn admit(approved: (&Change, &Decided), now: (&Change, &Decided)) -> Option<More> {
    let ((was, planned), (is, doing)) = (approved, now);
    if matches!(is.action, Action::Noop | Action::Read) {
        return None;
    }
    let may_update = was.conditional && was.action == Action::Noop && is.action.weight() == 1;
    if is.adopting && !was.adopting {
        Some(More::Adopts)
    } else if is.action != was.action && !may_update {
        Some(More::Action)
    } else if doing.delete_first && !planned.delete_first {
        Some(More::DeletesFirst)
    } else if doing.instance != planned.instance {
        Some(More::Target)
    } else if !was.conditional
        && planned
            .expect
            .as_ref()
            .is_some_and(|inputs| Some(inputs) != doing.expect.as_ref())
    {
        Some(More::Inputs)
    } else {
        None
    }
}

impl More {
    pub(crate) fn refusal(self, planned: &Change, now: &Change) -> Error {
        let reason = match self {
            More::Adopts => {
                return Error::conflict(
                    "stopped before taking ownership of an existing target. Deploy again to review the adoption",
                );
            }
            More::DeletesFirst => {
                return Error::conflict(
                    "stopped before changing it: it must delete before replacement. Deploy again to review this order",
                );
            }
            More::Action => format!(
                "it needs {}, and the plan showed {}",
                wording(now.action),
                wording(planned.action)
            ),
            More::Inputs => "its actual inputs differ from the approved inputs".into(),
            More::Target => "its target changed since the plan".into(),
        };
        Error::conflict(format!(
            "stopped before changing it: {reason}. Deploy again to see the new plan"
        ))
    }
}
