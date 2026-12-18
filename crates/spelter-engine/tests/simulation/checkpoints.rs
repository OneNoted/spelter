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
    for (field, value) in [("protect", !row.protect()), ("retain", !row.retain())] {
        let mut changed = original.clone();
        if field == "retain" && row.on_removal() == OnRemoval::Destroy {
            continue;
        }
        changed[field] = json!(value);
        variants.push(serde_json::from_value(changed).unwrap());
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
        changed["retired"][index]["delete_first"] = json!(!old.delete_first());
        variants.push(serde_json::from_value(changed).unwrap());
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
            let multiple = changed
                .retired()
                .iter()
                .filter(|old| old.delete_first())
                .count()
                > 1;
            let valid = check(changed).is_empty();
            assert_eq!(
                valid,
                !multiple && WITNESSES.contains_key(&next),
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

async fn inspect(d: &Durable, lock_probe: bool) -> StateArchive {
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
    if !lock_probe {
        runtime.verify_archive(&archive).await.unwrap();
    }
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
            if !lock_probe {
                runtime.verify_archive(&after).await.unwrap();
            }
            writer.put(row).await.unwrap();
        }
    }
    archive
}

pub(super) fn check(d: &Durable, lock_probe: bool) {
    use futures::FutureExt;
    let archive = inspect(d, lock_probe).now_or_never().unwrap();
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
        let archive = block_on(inspect(&d, false));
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
    let archive = block_on(inspect(&state, false));
    assert!(
        Providers::default().refusals(&archive.rows, "sim")[row.id()]
            .contains("more than one generation")
    );
}

fn with_records(row: &Row, live: &Durable, private: bool) -> Durable {
    let mut stage = live.clone();
    let mut value = json!(row);
    let current = &live.rows["Item"];
    let mut record = json!(current)["current"].take();
    if row.current().attrs().is_none() {
        record["attrs"] = Value::Null;
        stage.cloud.clear();
    }
    if row.current().encrypted_attrs().is_none() {
        record["encrypted_attrs"] = Value::Null;
    }
    record["access"] = json!(row.current().access());
    value["current"] = record;
    if private {
        value["type"] = json!("Sim.Db");
    }
    for (i, old) in row.retired().iter().enumerate() {
        let instance = format!("{i:02x}{}", "00".repeat(15));
        value["retired"][i]["instance"] = json!(instance);
        value["retired"][i]["props"] = json!({"region":1,"size":1});
        if old.attrs().is_some() {
            let name = Identity {
                stack: "sim",
                stage: "sim",
                id: "Item",
                instance: &instance,
                naming_id: None,
            }
            .physical_name();
            value["retired"][i]["attrs"] = attrs(&name, 1);
            let mut object = live.cloud.values().next().unwrap().clone();
            object.instance = instance;
            stage.cloud.insert(name, object);
        }
    }
    stage
        .rows
        .insert("Item".into(), serde_json::from_value(value).unwrap());
    stage
}

#[test]
fn single_field_edits_disclose_provider_work_or_leave_a_readable_refusal() -> Result<()> {
    use spelter_engine::{ApproveAll, Line};
    let mut machine = Machine::new(
        192,
        Shape {
            naming: Naming::Engine,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
    );
    machine.runtime = machine.runtime.clone().state_key([7; 32]);
    machine.providers.insert(
        "Sim.Db",
        None,
        Arc::new(Sim {
            private: true,
            ..machine.sim.clone()
        }),
    );
    let engine = machine.engine();
    let mut accepted = 0;
    let mut refused = 0;
    for private in [false, true] {
        let kind = if private { "Sim.Db" } else { "Sim.Thing" };
        let doc = Document::read(&json!({"spelter":1,"stack":"sim","stage":"sim",
            "resources":[{"type":kind,"id":"Item","props":{"size":1,"region":1}}]}))?;
        machine.restore(&Durable::default(), None);
        block_on(engine.deploy(&doc, &ApproveAll))?;
        let live = machine.snapshot();
        for row in WITNESSES.values() {
            for edited in variants(row) {
                if !private && edited.current().encrypted_attrs().is_some() {
                    continue;
                }
                let state = with_records(&edited, &live, private);
                let before = block_on(inspect(&state, false));
                machine.restore(&state, None);
                let planned = block_on(engine.plan(&doc));
                if let Some(reason) = machine.providers.refusals(&before.rows, "sim").get("Item") {
                    for failure in [
                        planned.map(drop),
                        block_on(engine.deploy(&doc, &ApproveAll)).map(drop),
                        block_on(engine.destroy("sim", "sim", &ApproveAll)).map(drop),
                        block_on(engine.repair("sim", "sim")).map(drop),
                        block_on(engine.drift("sim", "sim")).map(drop),
                    ] {
                        let error = failure.unwrap_err().to_string();
                        assert!(
                            error.contains(reason)
                                && error.contains("state delete Item --stage sim"),
                            "{error}"
                        );
                    }
                    assert!(machine.snapshot() == state);
                    refused += 1;
                    continue;
                }
                let planned = if private
                    && edited.protect()
                    && edited.current().attrs().is_some()
                    && matches!(
                        edited.status(),
                        Status::Pending(Step::Create | Step::Replace)
                    ) {
                    let msg = planned.unwrap_err().to_string();
                    assert!(
                        msg.contains("revoke it at the provider")
                            && msg.contains("cargo spelter deploy --stage sim"),
                        "{msg}"
                    );
                    assert!(before.forget_question("Item", false, true).is_err());
                    let mut revoked = state.clone();
                    revoked
                        .cloud
                        .retain(|_, o| o.instance != state.rows["Item"].current().instance());
                    machine.restore(&revoked, None);
                    block_on(engine.plan(&doc))
                } else {
                    planned
                };
                let plan = planned.unwrap_or_else(|e| panic!("{e}: {:?}", &state.rows));
                let change = plan.change("Item").unwrap();
                let state = machine.snapshot();
                let result = block_on(engine.deploy(&doc, &spelter_engine::ApprovePlanned))
                    .unwrap_or_else(|e| panic!("{e}: {:?}, {plan}", &state.rows));
                assert!(kept(change, result.action("Item"), false));
                let done = machine.snapshot();
                let issued = private
                    && !state
                        .cloud
                        .values()
                        .any(|o| o.instance == done.rows["Item"].current().instance());
                assert_eq!(change.lines.contains(&Line::NewSecret), issued, "{plan}");
                for (key, object) in &state.cloud {
                    if !done.cloud.contains_key(key) || done.released.contains(key) {
                        assert!(
                            change
                                .removals
                                .iter()
                                .any(|r| r.instance == object.instance),
                            "{plan}"
                        );
                    }
                }
                assert!(block_on(engine.plan(&doc))?.is_noop());
                accepted += 1;
            }
        }
    }
    println!("{accepted} edits matched deployment, {refused} refusals remained inspectable");
    assert!(accepted > 1000 && refused > 1000);
    Ok(())
}
