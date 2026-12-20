use spelter::{Evidence, Identity, Mark, Marks};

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

pub(crate) fn evidence<'a>(tag: impl Fn(&str) -> Option<&'a str>) -> Evidence {
    let read = |key| tag(key).map(str::to_owned);
    Evidence {
        mark: Mark {
            stack: read(STACK),
            stage: read(STAGE),
            id: read(ID),
            instance: read(INSTANCE),
            written_by_spelter: false,
        },
        writes: Marks::ALL,
        ..Evidence::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spelter::{Verdict, judge};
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
        let check = |id, confirmed, current: &BTreeMap<String, String>| {
            let evidence = evidence(|key| current.get(key).map(String::as_str));
            judge(&evidence, id, confirmed, None).verdict == Verdict::Ours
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
}
