use super::*;
use spelter_core::{Attempt, Inputs, OnRemoval, StateArchive, Step, Transition, step};
use std::collections::VecDeque;
use std::sync::LazyLock;

const STATUSES: [Status; 5] = [
    Status::Live,
    Status::Pending(Step::Create),
    Status::Pending(Step::Replace),
    Status::Pending(Step::Update),
    Status::Pending(Step::Delete),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Checkpoint {
    status: usize,
    attrs: bool,
    encrypted: bool,
    access: bool,
    protected: bool,
    retained: bool,
    recreating: bool,
    retired_observed: bool,
    retired_unobserved: bool,
    delete_first: Option<bool>,
}

impl From<&Row> for Checkpoint {
    fn from(row: &Row) -> Self {
        Self {
            status: STATUSES.iter().position(|&s| s == row.status()).unwrap(),
            attrs: row.current().attrs().is_some(),
            encrypted: row.current().encrypted_attrs().is_some(),
            access: row.current().access().is_some(),
            protected: row.protect(),
            retained: row.retain(),
            recreating: row.recreating(),
            retired_observed: row
                .retired()
                .iter()
                .any(|old| !old.delete_first() && old.attrs().is_some()),
            retired_unobserved: row
                .retired()
                .iter()
                .any(|old| !old.delete_first() && old.attrs().is_none()),
            delete_first: row
                .retired()
                .iter()
                .find(|old| old.delete_first())
                .map(|old| old.attrs().is_some()),
        }
    }
}

fn attempt(instance: &str, observed: bool) -> Attempt {
    Attempt {
        instance: instance.into(),
        naming_id: None,
        version: 0,
        provider: Default::default(),
        destination: None,
        secret_inputs: Default::default(),
        inputs: Inputs::default(),
        attrs: observed.then(|| json!({})),
        upstream: vec![],
    }
}

fn explore() -> BTreeMap<Checkpoint, Row> {
    let mut witnesses = BTreeMap::new();
    let mut queue = VecDeque::from([None]);
    while let Some(previous) = queue.pop_front() {
        let mut visit = |transition| {
            if let Ok(Some(row)) = step(previous.as_ref(), transition)
                && let std::collections::btree_map::Entry::Vacant(slot) =
                    witnesses.entry(Checkpoint::from(&row))
            {
                slot.insert(row.clone());
                queue.push_back(Some(row));
            }
        };
        let boolean = [false, true];
        for on_removal in [OnRemoval::Delete, OnRemoval::Retain] {
            for protect in boolean {
                let Some(row) = &previous else {
                    for observed in boolean {
                        visit(Transition::Create {
                            id: "Item".into(),
                            kind: "Sim.Thing".into(),
                            origin: None,
                            default_provider: false,
                            on_removal,
                            protect,
                            generation: attempt("0", observed),
                        });
                    }
                    continue;
                };
                let current = row.current().instance();
                let next = format!("{current}x");
                visit(Transition::Update {
                    upstream: vec![],
                    protect,
                });
                visit(Transition::Recreate {
                    generation: attempt(current, false),
                    on_removal,
                    protect,
                });
                for observed in boolean {
                    for instance in [current, &next] {
                        visit(Transition::Resume {
                            generation: attempt(instance, observed),
                            on_removal,
                            protect,
                        });
                    }
                    for delete_first in boolean {
                        visit(Transition::Replace {
                            generation: attempt(&next, observed),
                            delete_first,
                            on_removal,
                        });
                    }
                }
                if !row.retired().iter().any(|old| old.delete_first()) {
                    for encrypted in boolean {
                        for access in boolean {
                            visit(Transition::Confirm {
                                recorded: Default::default(),
                                inputs: Inputs::default(),
                                attrs: json!({}),
                                upstream: vec![],
                                access: access.then(|| json!({})),
                                encrypted_attrs: encrypted.then(|| vec![3]),
                                on_removal,
                                protect,
                            });
                        }
                    }
                }
            }
        }
        if let Some(row) = &previous {
            if !row.retain() {
                visit(Transition::Delete);
            }
            for old in row.retired() {
                if old.delete_first()
                    || row.retain()
                    || matches!(row.status(), Status::Live | Status::Pending(Step::Delete))
                {
                    visit(Transition::Drop {
                        instance: old.instance().into(),
                    });
                }
            }
        }
    }
    witnesses
}

static WITNESSES: LazyLock<BTreeMap<Checkpoint, Row>> = LazyLock::new(explore);

fn variants(row: &Row) -> Vec<Row> {
    let original = serde_json::to_value(row).unwrap();
    let mut variants = vec![];
    for status in STATUSES {
        if row.status() != status {
            let mut changed = original.clone();
            changed["status"] = json!(status);
            variants.push(serde_json::from_value(changed).unwrap());
        }
    }
    for (field, value) in [
        ("attrs", json!({})),
        ("access", json!({})),
        ("encrypted_attrs", json!([3])),
    ] {
        let mut changed = original.clone();
        let slot = &mut changed["current"][field];
        *slot = if slot.is_null() { value } else { Value::Null };
        variants.push(serde_json::from_value(changed).unwrap());
    }
    for (index, old) in row.retired().iter().enumerate() {
        let mut changed = original.clone();
        changed["retired"][index]["attrs"] = if old.attrs().is_some() {
            Value::Null
        } else {
            json!({})
        };
        variants.push(serde_json::from_value(changed).unwrap());
    }
    let mut changed = original;
    changed["recreating"] = json!(!row.recreating());
    variants.push(serde_json::from_value(changed).unwrap());
    variants
}

#[test]
fn every_status_and_record_edit_is_rejected_or_has_a_lifecycle_witness() {
    let mut refused = 0;
    let mut accepted = 0;
    for (class, row) in WITNESSES.iter() {
        let check = |r: Row| StateArchive::check_rows(&BTreeMap::from([(r.id().to_owned(), r)]));
        check(row.clone()).unwrap_or_else(|e| panic!("{class:?}: {e}"));
        for changed in variants(row) {
            let next = Checkpoint::from(&changed);
            let valid = check(changed).is_ok();
            assert_eq!(
                valid,
                WITNESSES.contains_key(&next),
                "{class:?} -> {next:?}"
            );
            if valid { accepted += 1 } else { refused += 1 }
        }
    }
    println!(
        "{} lifecycle checkpoints, {accepted} reachable edits, {refused} refusals",
        WITNESSES.len()
    );
    assert!(WITNESSES.len() > 50 && refused > 100 && accepted > 100);
}

fn outside_consumer(row: &Row, rows: &BTreeMap<String, Row>) -> bool {
    let mut peers = BTreeSet::from([row.id()]);
    loop {
        let before = peers.len();
        for r in rows.values() {
            if peers.contains(r.id()) {
                peers.extend(r.current().upstream().iter().map(String::as_str));
            }
        }
        if before == peers.len() {
            break;
        }
    }
    rows.values().filter(|r| !peers.contains(r.id())).any(|r| {
        let points = |edges: &[String]| edges.iter().any(|id| id == row.id());
        r.links().iter().any(|l| l.source.resource == row.id())
            || (r.current().attrs().is_some() && points(r.current().upstream()))
            || r.retired()
                .iter()
                .any(|old| old.attrs().is_some() && points(old.upstream()))
    })
}

pub(super) fn check(rows: &BTreeMap<String, Row>) {
    StateArchive::check_rows(rows).unwrap();
    let mut edited = rows.clone();
    for row in rows.values() {
        let class = Checkpoint::from(row);
        assert!(WITNESSES.contains_key(&class), "{class:?}");
        let used = outside_consumer(row, rows);
        for changed in variants(row) {
            let next = Checkpoint::from(&changed);
            let first = changed.status() == Status::Pending(Step::Create)
                && !next.recreating
                && changed.retired().is_empty();
            edited.insert(row.id().into(), changed);
            if StateArchive::check_rows(&edited).is_ok() {
                assert!(WITNESSES.contains_key(&next), "{class:?} -> {next:?}");
                assert!(
                    !(first && used),
                    "a consumer already confirmed {}",
                    row.id()
                );
            }
        }
        edited.insert(row.id().into(), row.clone());
    }
}
