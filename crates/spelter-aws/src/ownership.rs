//! Ownership metadata shared by the AWS resources. A move changes the
//! logical ID, while the instance and its original naming ID stay put.

use spelter::Identity;

pub(crate) const INSTANCE: &str = "spelter:instance";
const STACK: &str = "spelter:stack";
const STAGE: &str = "spelter:stage";
const ID: &str = "spelter:id";
pub(crate) const KEYS: [&str; 4] = [STACK, STAGE, ID, INSTANCE];

pub(crate) fn tags(id: Identity<'_>) -> impl Iterator<Item = (String, String)> {
    [
        (STACK, id.stack),
        (STAGE, id.stage),
        (ID, id.naming_id.unwrap_or(id.id)),
        (INSTANCE, id.instance),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
}

/// Whether the tags are those of an object that the stack and stage of
/// `id` deployed, whichever resource and instance of theirs it is.
pub(crate) fn of_stage<'a>(id: Identity<'_>, tag: impl Fn(&str) -> Option<&'a str>) -> bool {
    tag(STACK) == Some(id.stack) && tag(STAGE) == Some(id.stage) && tag(INSTANCE).is_some()
}

/// Buckets and queues deployed before the instance tag was added had
/// three logical labels. Honor those only with a recorded generation.
/// A matching logical name must never override a different instance.
pub(crate) fn owns<'a>(
    id: Identity<'_>,
    recorded: bool,
    tag: impl Fn(&str) -> Option<&'a str>,
) -> bool {
    tag(STACK) == Some(id.stack)
        && tag(STAGE) == Some(id.stage)
        && (tag(ID) == Some(id.id) || tag(ID).is_some_and(|v| Some(v) == id.naming_id))
        && tag(INSTANCE).map_or(recorded, |value| value == id.instance)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn moves_do_not_transfer_ownership_between_instances() {
        let first = Identity {
            stack: "notes",
            stage: "test",
            id: "data",
            instance: "a",
            naming_id: None,
        };
        let moved = Identity {
            id: "storage",
            naming_id: Some(first.id),
            ..first
        };
        let mut current: BTreeMap<_, _> = tags(first).collect();
        let check = |id, recorded, current: &BTreeMap<String, String>| {
            owns(id, recorded, |key| current.get(key).map(String::as_str))
        };
        assert!(check(moved, false, &current));
        assert!(!check(
            Identity {
                instance: "b",
                ..moved
            },
            true,
            &current
        ));
        current.remove(INSTANCE);
        assert!(check(moved, true, &current));
        assert!(!check(moved, false, &current));
        current.remove(ID);
        assert!(!check(first, true, &current));
    }

    #[test]
    fn an_object_is_of_a_stage_only_with_its_stack_its_stage_and_an_instance() {
        let function = Identity {
            stack: "notes",
            stage: "test",
            id: "Api",
            instance: "a",
            naming_id: None,
        };
        let group = Identity {
            id: "ApiLogs",
            instance: "b",
            ..function
        };
        let mut current: BTreeMap<_, _> = tags(function).collect();
        let check = |id, current: &BTreeMap<String, String>| {
            of_stage(id, |key| current.get(key).map(String::as_str))
        };
        // Another resource of the same stack and stage.
        assert!(check(group, &current));
        assert!(!check(
            Identity {
                stage: "prod",
                ..group
            },
            &current
        ));
        assert!(!check(
            Identity {
                stack: "billing",
                ..group
            },
            &current
        ));
        current.remove(INSTANCE);
        assert!(!check(group, &current));
    }
}
