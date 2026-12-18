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
    variants
}

#[test]
fn every_status_and_record_edit_is_rejected_or_has_a_lifecycle_witness() {
    let mut refused = 0;
    let mut accepted = 0;
    for (class, row) in WITNESSES.iter() {
        let check = |r: Row| {
            let rows = BTreeMap::from([(r.id().to_owned(), r)]);
            StateArchive::refusals(&rows, |_| false)
        };
        assert!(check(row.clone()).is_empty(), "{class:?}");
        for changed in variants(row) {
            let next = Checkpoint::from(&changed);
            let valid = check(changed).is_empty();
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

async fn inspect(d: &Durable) -> StateArchive {
    let store = spelter_core::MemoryState::new();
    let mut snapshot = StateArchive::empty("sim", "sim");
    let mut runtime = Runtime::instant();
    snapshot.rows = d.rows.clone();
    snapshot.outputs = d.outputs.clone();
    if let Some(key) = &d.envelope {
        snapshot.set_key(key.clone());
        runtime = runtime.state_key([7; 32]);
    }
    let writer = store.lock("sim", "sim").await.unwrap();
    writer.restore(&snapshot).await.unwrap();
    let archive = StateArchive::read(&store, "sim", "sim").await.unwrap();
    assert_eq!(snapshot, archive);
    runtime.verify_archive(&archive).await.unwrap();
    let bytes = serde_json::to_vec(&archive).unwrap();
    assert_eq!(
        serde_json::from_slice::<StateArchive>(&bytes).unwrap(),
        archive
    );
    let problems = StateArchive::refusals(&archive.rows, |r| r.kind() == "Sim.Db");
    for (id, row) in &archive.rows {
        let refused = problems.contains_key(id);
        let guarded = row.protect()
            || row.status() != Status::Live
            || !row.retired().is_empty()
            || archive
                .rows
                .values()
                .any(|r| r.id() != id && r.references().any(|name| name == id));
        assert_eq!(
            archive
                .forget_question(id, refused, row.kind() == "Sim.Db")
                .is_err(),
            !refused && guarded
        );
        if refused || !guarded {
            writer.remove(id).await.unwrap();
            let after = StateArchive::read(&store, "sim", "sim").await.unwrap();
            assert!(!after.rows.contains_key(id));
            runtime.verify_archive(&after).await.unwrap();
            writer.put(row).await.unwrap();
        }
    }
    archive
}

pub(super) fn check(d: &Durable) {
    use futures::FutureExt;
    let archive = inspect(d).now_or_never().unwrap();
    let rows = &archive.rows;
    let problems = StateArchive::refusals(rows, |r| r.kind() == "Sim.Db");
    assert!(problems.is_empty(), "{problems:?}");
    let mut edited = rows.clone();
    for row in rows.values() {
        let class = Checkpoint::from(row);
        assert!(WITNESSES.contains_key(&class), "{class:?}");
        let used = outside_consumer(row, rows);
        for changed in variants(row) {
            let next = Checkpoint::from(&changed);
            let first =
                changed.status() == Status::Pending(Step::Create) && changed.retired().is_empty();
            edited.insert(row.id().into(), changed);
            let issues = StateArchive::refusals(&edited, |r| r.id() == row.id());
            if !issues.contains_key(row.id()) {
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

#[test]
fn older_writers_leave_readable_stages_including_referenced_creates() {
    let extra = std::env::var("SIM_OLD_STAGES")
        .ok()
        .map(|name| std::fs::read_to_string(name).unwrap());
    let data = extra.as_deref().unwrap_or(include_str!("older.jsonl"));
    let mut formerly_refused = 0;
    for (index, line) in data.lines().enumerate() {
        let (rows, doc, naming, cloud): (Vec<Row>, Value, String, BTreeMap<String, Object>) =
            serde_json::from_str(line).unwrap();
        let naming = match naming.as_str() {
            "Engine" => Naming::Engine,
            "Cloud" => Naming::Cloud,
            "Region" => Naming::Region,
            "Fixed" => Naming::Fixed,
            _ => panic!(),
        };
        let machine = Machine::new(
            9000 + index as u64,
            Shape {
                naming,
                forecast: if naming == Naming::Cloud {
                    Forecast::Nothing
                } else {
                    Forecast::Exact
                },
                faults: false,
                delete_first: naming == Naming::Fixed || naming == Naming::Cloud,
            },
        );
        let d = Durable {
            rows: Row::index(rows).unwrap(),
            cloud,
            keys: 1000,
            ..Default::default()
        };
        let archive = block_on(inspect(&d));
        assert!(machine.providers.refusals(&archive.rows, "sim").is_empty());
        if !archive.rows.values().any(|r| {
            r.status() == Status::Pending(Step::Create)
                && r.retired().is_empty()
                && outside_consumer(r, &archive.rows)
        }) {
            continue;
        }
        formerly_refused += 1;
        let doc = Document::read(&doc).unwrap();
        machine.restore(&d, None);
        let mut engine = machine.engine();
        engine.options.force = extra.is_none();
        let plan = block_on(engine.plan(&doc)).unwrap_or_else(|e| panic!("case {index}: {e}"));
        if extra.is_none() {
            let result = block_on(engine.deploy(&doc, &spelter_engine::ApproveAll)).unwrap();
            for c in &plan.changes {
                if c.action == Action::Create {
                    assert_eq!(result.action(&c.id), Some(Action::Create));
                }
            }
            assert!(block_on(engine.plan(&doc)).unwrap().is_noop());
            let next = machine.snapshot();
            assert_eq!(next.cloud.len(), next.rows.len(), "case {index}: {line}");
            for object in next.cloud.values() {
                assert_eq!(
                    next.rows[&object.owner].current().instance(),
                    object.instance
                );
            }
        }
    }
    assert!(formerly_refused > 0);
    println!(
        "{} older stages read, {formerly_refused} referenced creates planned",
        data.lines().count()
    );
}

#[test]
fn two_deletions_before_replacement_have_no_witness() {
    let row = WITNESSES
        .values()
        .find(|r| r.retired().iter().any(|old| old.delete_first()))
        .unwrap();
    let mut v = serde_json::to_value(row).unwrap();
    let mut other = v["retired"][0].clone();
    other["instance"] = json!("another");
    v["retired"].as_array_mut().unwrap().push(other);
    let mut state = Durable::default();
    state
        .rows
        .insert(row.id().into(), serde_json::from_value(v).unwrap());
    let archive = block_on(inspect(&state));
    assert!(
        Providers::default().refusals(&archive.rows, "sim")[row.id()]
            .contains("more than one generation")
    );
}
