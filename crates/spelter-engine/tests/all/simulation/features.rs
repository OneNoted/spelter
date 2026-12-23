use super::*;
use spelter_engine::{ApproveAll, SavedPlan, Selection};
use std::collections::BTreeSet;

fn app(resources: Value) -> Document {
    Document::read(&json!({"spelter":1,"stack":"sim","stage":"sim","resources":resources})).unwrap()
}

fn thing(id: &str, region: u64, size: u64) -> Value {
    json!({"id":id,"type":"Sim.Thing","props":{"region":region,"size":size}})
}

fn client(id: &str) -> Value {
    let mut r = thing("Client", 1, 1);
    r["props"]["label"] = json!({"$ref":[id,"name"]});
    r
}

fn pair(a: u64, b: u64) -> Document {
    linked("name", a, b)
}

fn chain(a: u64, b: u64) -> Document {
    linked("address", a, b)
}

fn linked(field: &str, a: u64, b: u64) -> Document {
    let node = |id, peer, field: &str, region| {
        let mut r = thing(id, region, 1);
        r["given"] = json!({"peer":{"capability":"Sim.Peer","on":[peer],"allow":[],
            "wiring":{"$ref":[peer,field]}}});
        r
    };
    app(json!([
        node("A", "B", field, a),
        node("B", "A", "name", b),
        client("A")
    ]))
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Deploy,
    Rollback,
    RenameRetired,
    Destroy,
    Repair,
    Select,
    Saved,
    Upgrade,
    Adopt,
    Retain,
    Protect,
}

struct Edit {
    name: &'static str,
    before: Document,
    after: Document,
    op: Operation,
}

fn cases() -> Vec<Edit> {
    use Operation::*;
    let mut edits = Vec::new();
    let mut add = |name, before, after, op| {
        edits.push(Edit {
            name,
            before,
            after,
            op,
        })
    };
    let empty = || Document::empty("sim", "sim");
    let old = || app(json!([thing("Old", 1, 1), client("Old")]));
    let moved = |size| {
        let mut r = thing("New", 1, size);
        r["renamedFrom"] = json!(["Old"]);
        app(json!([r, client("New")]))
    };
    add("rename", old(), moved(1), Deploy);
    let mut renamed = thing("New", 2, 1);
    renamed["renamedFrom"] = json!(["Old"]);
    add(
        "rename-retired",
        app(json!([thing("Old", 2, 1)])),
        app(json!([renamed])),
        RenameRetired,
    );
    add("rename-update", old(), moved(2), Deploy);
    add("rename-rollback", old(), moved(2), Rollback);
    add("cycle-one", pair(1, 1), pair(2, 1), Deploy);
    add("cycle-both", pair(1, 1), pair(2, 2), Deploy);
    add("cycle-rollback", pair(1, 1), pair(2, 2), Rollback);
    add("chain-one", chain(1, 1), chain(2, 1), Deploy);
    add("chain-other", chain(1, 1), chain(1, 2), Deploy);
    add("chain-rollback", chain(1, 1), chain(2, 2), Rollback);
    add("cycle-destroy", pair(1, 1), empty(), Destroy);
    add("chain-destroy", chain(1, 1), empty(), Destroy);
    add("destroy", old(), empty(), Destroy);
    add("repair", old(), old(), Repair);
    let partial = |size| {
        app(json!([
            thing("Data", 1, size),
            client("Data"),
            thing("Lone", 1, size)
        ]))
    };
    add("selection", partial(1), partial(2), Select);
    add("saved-rename", old(), moved(2), Saved);
    add("saved-cycle", pair(1, 1), pair(2, 1), Saved);
    add(
        "saved-replace-delete",
        app(json!([
            thing("Gone", 1, 1),
            thing("Data", 1, 1),
            client("Data")
        ])),
        app(json!([thing("Data", 2, 1), client("Data")])),
        Saved,
    );
    let db = |region, size| {
        let mut r = thing("Db", region, size);
        r["type"] = json!("Sim.Db");
        app(json!([r, client("Db")]))
    };
    let mut group = pair(1, 1);
    group.resources[0].kind = "Sim.Db".into();
    add("encrypted-cycle", empty(), group, Deploy);
    add("encrypted-update", db(1, 1), db(1, 2), Deploy);
    add("encrypted-replace", db(1, 1), db(2, 2), Deploy);
    add("encrypted-destroy", db(1, 1), empty(), Destroy);
    let action = |input| {
        app(json!([{"id":"Once","type":"spelter.Action","retain":true,"props":{"input":input}}]))
    };
    add("action-create", empty(), action(1), Deploy);
    add("action-update", action(1), action(2), Deploy);
    add(
        "upgrade",
        app(json!([thing("Data", 1, 2)])),
        app(json!([thing("Data", 1, 2)])),
        Upgrade,
    );
    let mut adopted = thing("Data", 1, 2);
    adopted["adopt"] = json!(true);
    add("adoption", empty(), app(json!([adopted])), Adopt);
    let mut kept = thing("Data", 1, 1);
    kept["retain"] = json!(true);
    add("retain", app(json!([kept])), empty(), Retain);
    let protected = |size| {
        let mut r = thing("Data", 1, size);
        r["protect"] = json!(true);
        app(json!([r]))
    };
    add("protect", protected(1), protected(2), Protect);
    edits
}

impl Edit {
    fn prepare(&self) -> (Machine, Durable, Option<Value>) {
        let mut machine = Machine::new(
            72,
            Shape {
                naming: if self.op == Operation::Adopt {
                    Naming::Region
                } else {
                    Naming::Engine
                },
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
        if self.op == Operation::RenameRetired {
            let initial = app(json!([thing("Old", 1, 1)]));
            block_on(machine.engine().deploy(&initial, &ApproveAll)).unwrap();
            let original = machine.snapshot();
            machine.restore(&original, None);
            block_on(machine.engine().deploy(&self.before, &ApproveAll)).unwrap();
            let delete = machine
                .sim
                .world()
                .trace
                .iter()
                .position(|&e| e == "delete")
                .unwrap();
            machine.restore(&original, Some(delete));
            assert!(block_on(machine.engine().deploy(&self.before, &ApproveAll)).is_err());
            let state = machine.snapshot();
            assert_eq!(state.rows["Old"].status(), Status::Live);
            assert_eq!(state.rows["Old"].retired().len(), 1);
            assert_eq!(state.cloud.len(), 2);
            machine.revive();
        } else {
            block_on(machine.engine().deploy(&self.before, &ApproveAll)).unwrap();
        }
        match self.op {
            Operation::Upgrade => machine.providers.insert(
                "Sim.Thing",
                None,
                Arc::new(Sim {
                    version: 1,
                    ..machine.sim.clone()
                }),
            ),
            Operation::Repair => {
                let mut world = machine.sim.world();
                world.durable.cloud.retain(|_, o| o.owner != "Client");
                world.durable.cloud.values_mut().next().unwrap().size = 99;
            }
            Operation::Adopt => {
                machine.sim.world().durable.cloud.insert(
                    "Data-1".into(),
                    Object {
                        instance: "foreign".into(),
                        region: 1,
                        size: 9,
                        ..Object::default()
                    },
                );
            }
            _ => {}
        }
        let saved = (self.op == Operation::Saved).then(|| {
            let (_, saved) = block_on(machine.engine().save(&self.after)).unwrap();
            serde_json::to_value(saved).unwrap()
        });
        let base = machine.snapshot();
        (machine, base, saved)
    }

    async fn run(&self, m: &Machine, saved: Option<&Value>) -> Result<()> {
        let mut engine = m.engine();
        match self.op {
            Operation::Saved => {
                let plan = SavedPlan::read(saved.unwrap().clone())?;
                let (_, receipt) = engine.apply_saved(&plan, plan.digest(), false).await?;
                plan.verify_receipt(&receipt)?;
            }
            Operation::Repair => {
                engine
                    .repair("sim", "sim", &spelter_engine::ApprovePlanned)
                    .await?;
            }
            Operation::Destroy => {
                engine.destroy("sim", "sim", &ApproveAll).await?;
            }
            Operation::Select => {
                let mut doc = self.after.clone();
                engine.options.selection = Selection::project(&mut doc, &["Client".into()], &[])?;
                engine.deploy(&doc, &ApproveAll).await?;
            }
            _ => {
                m.deploy_document(&engine, &self.after, &ApproveAll).await?;
            }
        }
        Ok(())
    }

    fn check(&self, m: &Machine, base: &Durable, doc: &Document) -> Result<()> {
        let plan = block_on(m.engine().plan(doc))?;
        if !plan.is_noop() {
            return Err(Error::msg(format!("next plan: {plan}")));
        }
        let world = m.sim.world();
        if !world.violations.is_empty() {
            return Err(Error::msg(world.violations.join(", ")));
        }
        let state = &world.durable;
        check_public(state)?;
        let mut names = BTreeSet::new();
        if state.rows.len() != doc.resources.len() {
            return Err(Error::msg("wrong row count"));
        }
        for r in &doc.resources {
            let row = &state.rows[&r.id];
            let g = &row.current();
            if row.status() != Status::Live
                || !row.retired().is_empty()
                || row.protect() != r.protect
                || row.on_removal() != r.on_removal
                || row
                    .links()
                    .iter()
                    .map(|link| link.source.resource.clone())
                    .collect::<BTreeSet<_>>()
                    != r.upstream()
            {
                return Err(Error::msg(format!("{} is not settled", row.id())));
            }
            let attrs = g.attrs().unwrap();
            if r.kind == spelter_core::ACTION {
                if Some(&attrs["result"]) != state.action.as_ref()
                    || attrs["result"] != r.inputs.props.get("input").unwrap().write()
                {
                    return Err(Error::msg("wrong action result"));
                }
                continue;
            }
            let name = attrs["name"].as_str().unwrap();
            let object = state
                .cloud
                .get(name)
                .ok_or_else(|| Error::msg("missing object"))?;
            let props = &g.inputs().props;
            let peer = g
                .inputs()
                .given
                .get("peer")
                .and_then(|given| given.wiring.as_str());
            if !names.insert(name)
                || object.owner != row.id()
                || g.instance() != object.instance
                || Some(object.region) != number(props.get("region"))
                || Some(object.size) != number(props.get("size"))
                || attrs["size"] != object.size
                || object.label
                    != props
                        .get("label")
                        .and_then(Tree::as_str)
                        .unwrap_or_default()
                || object.peer.as_deref() != peer
                || (r.kind == "Sim.Db") != g.encrypted_attrs().is_some()
                || (self.op == Operation::Upgrade && g.version() != 1)
            {
                return Err(Error::msg(format!("cloud and state disagree on {}", r.id)));
            }
            for link in row.links() {
                let source = &state.rows[&link.source.resource].current();
                if g.inputs().write().pointer(&link.pointer)
                    != Some(&source.attrs().unwrap()[&link.source.path[0]])
                {
                    return Err(Error::msg("stale reference"));
                }
            }
        }
        if self.op == Operation::Retain {
            let kept: BTreeMap<_, _> = state
                .cloud
                .iter()
                .filter(|(name, _)| !names.contains(name.as_str()))
                .map(|(name, object)| (name.clone(), object.clone()))
                .collect();
            let data = base.rows["Data"].current();
            let name = data.attrs().unwrap()["name"].as_str().unwrap();
            if kept != base.cloud
                || kept.len() != 1
                || kept.get(name).is_none_or(|object| {
                    object.owner != "Data"
                        || object.instance != data.instance()
                        || object.region != 1
                        || object.size != 1
                })
            {
                return Err(Error::msg(
                    "the original retained object was lost or changed",
                ));
            }
        } else if names.len() != state.cloud.len() {
            return Err(Error::msg("orphaned object"));
        }
        Ok(())
    }

    fn recover(&self, m: &Machine, base: &Durable, saved: Option<&Value>) -> Result<()> {
        let doc = if self.op == Operation::Rollback {
            &self.before
        } else {
            &self.after
        };
        match self.op {
            Operation::Saved => block_on(self.run(m, saved))?,
            Operation::Repair => {
                let mut engine = m.engine();
                engine.options.force = true;
                block_on(engine.deploy(doc, &ApproveAll))?;
            }
            Operation::Select => {
                block_on(self.run(m, saved))?;
                self.check_selection(m, base)?;
                block_on(m.deploy_document(&m.engine(), doc, &ApproveAll))?;
            }
            _ => {
                block_on(m.deploy_document(&m.engine(), doc, &ApproveAll))?;
            }
        }
        self.check(m, base, doc)
    }

    fn check_selection(&self, m: &Machine, base: &Durable) -> Result<()> {
        let state = m.snapshot();
        if state.rows["Lone"] != base.rows["Lone"]
            || state.outputs != base.outputs
            || state.rows["Data"].current().attrs().unwrap()["size"] != 2
        {
            return Err(Error::msg(
                "partial deployment crossed or missed its selection",
            ));
        }
        Ok(())
    }

    async fn takeover(
        &self,
        m: &Machine,
        saved: Option<&Value>,
        point: usize,
    ) -> Result<(Durable, Document)> {
        use futures::FutureExt;
        let (resume, wait) = futures::channel::oneshot::channel();
        {
            let mut world = m.sim.world();
            world.lose_at = Some(point);
            world.resume = Some(wait.shared());
        }
        let mut stale = std::pin::pin!(self.run(m, saved));
        if let std::task::Poll::Ready(result) = futures::poll!(stale.as_mut()) {
            return Err(Error::msg(format!("deployer did not pause: {result:?}")));
        }
        let checkpoint = {
            let world = m.sim.world();
            let taken = world
                .takeover
                .as_ref()
                .ok_or_else(|| Error::msg("missed takeover"))?;
            if world.owner.is_some()
                || world.durable.rows != taken.rows
                || world.durable.outputs != taken.outputs
            {
                return Err(Error::msg("stale writer changed the takeover checkpoint"));
            }
            world.durable.clone()
        };

        let mut next = self.after.clone();
        next.resources
            .extend(app(json!([thing("Successor", 7, 42)])).resources);
        next.outputs.insert("owner".into(), Tree::from("successor"));
        let mut engine = m.engine();
        engine.options.force = self.op == Operation::Repair;
        m.deploy_document(&engine, &next, &ApproveAll).await?;
        let completed = m.snapshot();
        if !completed.rows.contains_key("Successor")
            || completed
                .outputs
                .as_ref()
                .and_then(|o| o.get("owner"))
                .and_then(Tree::as_str)
                != Some("successor")
        {
            return Err(Error::msg("successor did not commit its edit"));
        }
        let _held = m.sim.lock_probe().lock("sim", "sim").await?;
        let owner = m.sim.world().owner.clone();
        resume
            .send(())
            .map_err(|_| Error::msg("stale deployer disappeared"))?;
        let result = stale.await;
        let world = m.sim.world();
        if !result.is_err_and(|e| e.kind() == spelter_core::ErrorKind::Conflict)
            || !world.refused
            || world.owner != owner
            || world.durable != completed
        {
            return Err(Error::msg("stale writer escaped fence"));
        }
        Ok((checkpoint, next))
    }

    fn interrupt(
        &self,
        m: &Machine,
        base: &Durable,
        saved: Option<&Value>,
        point: usize,
        lost: bool,
    ) -> Result<()> {
        m.restore(base, (!lost).then_some(point));
        let successor = if lost {
            let (checkpoint, next) = block_on(self.takeover(m, saved, point))?;
            self.check(m, base, &next)?;
            let completed = m.snapshot();
            m.restore(&checkpoint, None);
            Some(completed)
        } else {
            if block_on(self.run(m, saved)).is_ok() || !m.sim.world().dead {
                return Err(Error::msg("missed crash"));
            }
            None
        };
        {
            let world = m.sim.world();
            check_public(&world.durable)?;
            if self.op == Operation::Repair
                && let Some(row) = world.durable.rows.get("Client")
                && matches!(row.status(), Status::Pending(_))
                && (row.status() != Status::Pending(spelter_core::Step::Create)
                    || row.current().attrs().is_some())
            {
                return Err(Error::msg("recreation kept the lost object"));
            }
        }
        m.revive();
        if self.op == Operation::Protect
            && block_on(m.engine().destroy("sim", "sim", &ApproveAll)).is_ok()
        {
            return Err(Error::msg("protection was lost"));
        }
        self.recover(m, base, saved)?;
        if let Some(completed) = successor {
            m.restore(&completed, None);
        }
        Ok(())
    }
}

fn check_public(state: &Durable) -> Result<()> {
    let wire = serde_json::to_string(&(&state.rows, &state.outputs))?;
    if wire.contains(PASSWORD) {
        return Err(Error::msg("secret in state"));
    }
    Ok(())
}

#[test]
fn feature_crashes_and_takeovers() {
    let mut failures = Vec::new();
    for edit in cases() {
        let (m, base, saved) = edit.prepare();
        m.restore(&base, None);
        block_on(edit.run(&m, saved.as_ref())).unwrap_or_else(|e| panic!("{}: {e}", edit.name));
        let trace = m.sim.world().trace.clone();
        let writes = trace.iter().filter(|&&kind| kind == "write").count();
        assert!(writes > 0);
        let clean = if edit.op == Operation::Select {
            edit.check_selection(&m, &base)
        } else {
            edit.check(&m, &base, &edit.after)
        };
        if let Err(e) = clean {
            failures.push(format!("{} clean: {e}", edit.name));
        }
        let start = failures.len();
        for (point, kind) in trace.iter().enumerate() {
            for lost in [false, true] {
                if let Err(e) = edit.interrupt(&m, &base, saved.as_ref(), point, lost) {
                    failures.push(format!("{} {kind} {point} lost={lost}: {e}", edit.name));
                }
            }
        }
        println!(
            "{}: {writes} writes, {} calls, {} crashes, {} takeovers, {} failures",
            edit.name,
            trace.len() - writes,
            trace.len(),
            trace.len(),
            failures.len() - start
        );
    }
    assert!(
        failures.is_empty(),
        "{} problems:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn a_missing_client_is_recreated_even_when_its_late_input_is_unchanged() -> Result<()> {
    let m = Machine::new(
        73,
        Shape {
            naming: Naming::Service,
            forecast: Forecast::Nothing,
            faults: false,
            delete_first: false,
        },
    );
    let engine = m.engine();
    let service = |n| app(json!([thing("Source", 1, n), client("Source")]));
    block_on(m.deploy_document(&engine, &service(1), &ApproveAll))?;
    let mut broken = m.snapshot();
    let old = broken.cloud.remove("Client").unwrap();
    m.restore(&broken, None);
    let next = service(2);
    let plan = block_on(engine.plan(&next))?;
    assert_eq!(plan.change("Client").unwrap().action, Action::Create);
    block_on(m.deploy_document(&engine, &next, &ApproveAll))?;
    let after = m.snapshot();
    assert_ne!(after.cloud["Client"].uid, old.uid);
    assert_eq!(after.cloud["Client"].instance, old.instance);
    assert!(block_on(engine.plan(&next))?.is_noop());
    Ok(())
}

#[test]
fn a_service_key_distinguishes_a_missing_object_from_the_next_occupant() -> Result<()> {
    let m = Machine::new(
        72,
        Shape {
            naming: Naming::Service,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
    );
    let doc = app(json!([thing("Data", 1, 1)]));
    let mut engine = m.engine();
    engine.options.force = true;
    block_on(m.deploy_document(&engine, &doc, &ApproveAll))?;
    let mut empty = m.snapshot();
    let mut next = empty.cloud.remove("Data").unwrap();
    m.restore(&empty, None);
    let (plan, saved) = block_on(engine.save(&doc))?;
    assert_eq!(plan.change("Data").unwrap().action, Action::Create);
    assert!(!plan.change("Data").unwrap().adopting);
    let mut adopt = engine.clone();
    adopt.options.adopt = true;

    let mut occupied = empty.clone();
    occupied.keys += 1;
    next.uid = occupied.keys;
    next.by_hand = true;
    occupied.cloud.insert("Data".into(), next.clone());
    m.restore(&occupied, None);
    let error = block_on(engine.plan(&doc)).unwrap_err().to_string();
    assert!(
        error.contains("its recorded object is gone and another is in its place")
            && error.contains("adoption to take it over"),
        "{error}"
    );
    let plan = block_on(adopt.plan(&doc))?;
    assert_eq!(plan.change("Data").unwrap().action, Action::Create);
    assert!(plan.change("Data").unwrap().adopting);

    next.owner.clear();
    next.instance = "foreign".into();
    next.size = 9;
    occupied.cloud.insert("Data".into(), next);
    m.restore(&occupied, None);
    for error in [
        block_on(engine.plan(&doc)).unwrap_err(),
        block_on(m.deploy_document(&engine, &doc, &ApproveAll)).unwrap_err(),
        block_on(engine.repair("sim", "sim", &spelter_engine::ApprovePlanned)).unwrap_err(),
    ] {
        assert!(
            error
                .to_string()
                .contains("its recorded object is gone and another is in its place"),
            "{error}"
        );
    }
    let error = block_on(adopt.repair("sim", "sim", &spelter_engine::ApprovePlanned)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("it already exists and has no ownership record in this state"),
        "{error}"
    );
    assert!(block_on(engine.apply_saved(&saved, saved.digest(), false)).is_err());
    assert!(block_on(adopt.save(&doc)).is_err());
    assert!(m.snapshot() == occupied);
    assert_eq!(m.sim.world().effects, 0);
    let plan = block_on(adopt.plan(&doc))?;
    assert_eq!(plan.change("Data").unwrap().action, Action::Create);
    assert!(plan.change("Data").unwrap().adopting);

    for op in [
        Operation::Adopt,
        Operation::Repair,
        Operation::Saved,
        Operation::Deploy,
    ] {
        let base = if op == Operation::Adopt {
            &occupied
        } else {
            &empty
        };
        let run = || -> Result<()> {
            match op {
                Operation::Saved => {
                    let (_, receipt) = block_on(engine.apply_saved(&saved, saved.digest(), false))?;
                    saved.verify_receipt(&receipt)?;
                }
                Operation::Repair => {
                    block_on(engine.repair("sim", "sim", &spelter_engine::ApprovePlanned))?;
                }
                _ => {
                    block_on(m.deploy_document(
                        if op == Operation::Adopt {
                            &adopt
                        } else {
                            &engine
                        },
                        &doc,
                        &ApproveAll,
                    ))?;
                }
            }
            Ok(())
        };
        m.restore(base, None);
        run()?;
        let done = m.snapshot();
        let effects = m.sim.world().effects;
        assert!(effects >= 3);
        assert!(block_on(engine.plan(&doc))?.is_noop());
        assert_eq!(done.cloud.len(), 1);
        assert_eq!(done.cloud["Data"].uid, occupied.keys);
        assert_eq!(done.cloud["Data"].size, 1);
        assert_eq!(
            done.rows["Data"].current().instance(),
            done.cloud["Data"].instance
        );
        for stop in 0..effects {
            m.restore(base, Some(stop));
            assert!(run().is_err() && m.sim.world().dead);
            m.revive();
            let stopped = m.snapshot();
            if op == Operation::Adopt && stopped.cloud["Data"].owner.is_empty() {
                assert!(block_on(engine.plan(&doc)).is_err());
                assert!(m.snapshot() == stopped);
            }
            if op == Operation::Repair {
                block_on(m.deploy_document(&engine, &doc, &ApproveAll))?;
            } else {
                run()?;
            }
            assert!(m.sim.world().violations.is_empty());
            assert_eq!(m.snapshot().cloud, done.cloud);
            assert_eq!(m.snapshot().rows, done.rows);
            assert!(block_on(engine.plan(&doc))?.is_noop());
        }
    }
    Ok(())
}

#[test]
fn a_generator_amendment_names_the_new_secret_exactly_once() -> Result<()> {
    #[derive(Default)]
    struct Review(Mutex<Vec<(Action, Change)>>);
    impl Approver for Review {
        fn plan<'a>(&'a self, _: &'a Plan) -> BoxFuture<'a, bool> {
            Box::pin(async { true })
        }
        fn amendment<'a>(&'a self, a: Amendment<'a>) -> BoxFuture<'a, bool> {
            self.0
                .lock()
                .unwrap()
                .push((a.planned.action, a.now.clone()));
            Box::pin(async { true })
        }
    }
    for (field, expected) in [("region", Action::Update), ("deleteFirst", Action::Replace)] {
        let case = cases()
            .into_iter()
            .find(|c| c.name == "encrypted-update")
            .unwrap();
        let (mut machine, _, _) = case.prepare();
        machine.providers.insert(
            "Sim.Thing",
            None,
            Arc::new(Sim {
                shape: Shape {
                    forecast: Forecast::Nothing,
                    ..machine.sim.shape
                },
                ..machine.sim.clone()
            }),
        );
        let mut db = thing("Db", 2, 1);
        db["type"] = json!("Sim.Db");
        db["props"][field] = json!({"$ref":["Source","size"]});
        let doc = app(json!([
            thing("Source", 1, if field == "region" { 2 } else { 1 }),
            db,
            client("Db")
        ]));
        let review = Review::default();
        block_on(machine.deploy_document(&machine.engine(), &doc, &review))?;
        let asked = review.0.lock().unwrap();
        let (earlier, now) = asked.iter().find(|(_, c)| c.id == "Db").expect("amendment");
        assert_eq!(*earlier, expected);
        assert_eq!(now.action, Action::Replace);
        assert_eq!(
            now.lines
                .iter()
                .filter(|l| matches!(l, spelter_engine::Line::NewSecret))
                .count(),
            1
        );
        assert_eq!(
            now.render(false).matches("Generate a new secret.").count(),
            1
        );
        assert!(block_on(machine.engine().plan(&doc))?.is_noop());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Occupant {
    Foreign,
    Copy,
    Kept,
    Claimed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Next {
    Declared,
    Adopted,
    Removed,
    Destroyed,
}

fn made_by_hand(durable: &mut Durable, occupant: Occupant) -> Object {
    let ours = durable.cloud["Data"].clone();
    durable.keys += 1;
    let made = Object {
        uid: durable.keys,
        by_hand: occupant != Occupant::Kept,
        ..ours.clone()
    };
    let made = match occupant {
        Occupant::Foreign => Object {
            owner: String::new(),
            instance: "foreign".into(),
            size: 9,
            ..made
        },
        Occupant::Copy => made,
        Occupant::Kept => {
            durable.released.insert("Data".into());
            Object {
                instance: "kept".into(),
                ..made
            }
        }
        Occupant::Claimed => Object {
            stack: "other".into(),
            ..made
        },
    };
    durable.cloud.insert("Data".into(), made.clone());
    made
}

#[test]
fn an_object_made_in_place_of_a_recorded_one_is_adopted_or_forgotten_and_never_deleted()
-> Result<()> {
    let shape = Shape {
        naming: Naming::Service,
        forecast: Forecast::Exact,
        faults: false,
        delete_first: false,
    };
    let mut crashes = 0;
    for occupant in [
        Occupant::Foreign,
        Occupant::Copy,
        Occupant::Kept,
        Occupant::Claimed,
    ] {
        for protect in [false, true] {
            for next in [
                Next::Declared,
                Next::Adopted,
                Next::Removed,
                Next::Destroyed,
            ] {
                let m = Machine::new(73, shape);
                let declared = |size: u64| {
                    let mut data = thing("Data", 1, size);
                    data["protect"] = json!(protect);
                    app(json!([data, thing("Other", 1, 1)]))
                };
                let (doc, resized) = (declared(1), declared(2));
                let remaining = app(json!([thing("Other", 1, 1)]));
                let mut engine = m.engine();
                block_on(m.deploy_document(&engine, &doc, &ApproveAll))?;
                let saved = if protect {
                    None
                } else {
                    Some(block_on(engine.save(&remaining))?.1)
                };
                let mut durable = m.snapshot();
                let made = made_by_hand(&mut durable, occupant);
                m.restore(&durable, None);
                if let Some(saved) = &saved {
                    assert!(block_on(engine.apply_saved(saved, saved.digest(), false)).is_err());
                    assert!(m.snapshot() == durable);
                }
                engine.options.adopt = next == Next::Adopted;
                let run = || -> Result<()> {
                    match next {
                        Next::Declared | Next::Adopted => {
                            block_on(m.deploy_document(&engine, &resized, &ApproveAll)).map(drop)
                        }
                        Next::Removed => {
                            block_on(m.deploy_document(&engine, &remaining, &ApproveAll)).map(drop)
                        }
                        Next::Destroyed => {
                            block_on(engine.destroy("sim", "sim", &ApproveAll)).map(drop)
                        }
                    }
                };
                let taken = next == Next::Adopted && occupant != Occupant::Claimed;
                let forgotten = matches!(next, Next::Removed | Next::Destroyed) && !protect;
                let case = format!("{occupant:?}, protected {protect}, {next:?}");
                assert_eq!(run().is_ok(), taken || forgotten, "{case}");
                let done = m.snapshot();
                let effects = m.sim.world().effects;
                assert!(m.sim.world().violations.is_empty(), "{case}");
                if taken {
                    let object = &done.cloud["Data"];
                    assert_eq!((object.uid, object.by_hand), (made.uid, false), "{case}");
                    assert_eq!((object.owner.as_str(), object.size), ("Data", 2), "{case}");
                } else if forgotten {
                    assert_eq!(done.cloud.get("Data"), Some(&made), "{case}");
                    assert!(!done.rows.contains_key("Data"), "{case}");
                } else {
                    assert!(done == durable, "{case}");
                }
                for stop in 0..effects {
                    crashes += 1;
                    m.restore(&durable, Some(stop));
                    assert!(run().is_err(), "{case}");
                    m.revive();
                    run()?;
                    assert!(m.sim.world().violations.is_empty(), "{case}");
                    assert_eq!(m.snapshot().cloud, done.cloud, "{case}");
                    assert_eq!(m.snapshot().rows, done.rows, "{case}");
                }
            }
        }
    }
    assert!(crashes > 0);
    Ok(())
}

fn kid(parent: &str) -> Value {
    json!({"id":"Kid","type":"Sim.Child","props":{"parent":parent}})
}

fn kid_by_hand(m: &Machine, parent: &str) {
    let mut durable = m.snapshot();
    durable.keys += 1;
    let made = Object {
        uid: durable.keys,
        by_hand: true,
        instance: "hand".into(),
        parent: parent.into(),
        ..Object::default()
    };
    durable.cloud.insert("Kid".into(), made);
    m.restore(&durable, None);
}

#[test]
fn a_child_is_this_stacks_through_its_parent_and_nobodys_through_anyone_elses() -> Result<()> {
    let shape = Shape {
        naming: Naming::Service,
        forecast: Forecast::Exact,
        faults: false,
        delete_first: false,
    };
    let data = app(json!([thing("Data", 1, 1)]));
    let ours = app(json!([thing("Data", 1, 1), kid("Data")]));
    let m = Machine::new(74, shape);
    let engine = m.engine();
    block_on(m.deploy_document(&engine, &ours, &ApproveAll))?;
    assert!(block_on(engine.plan(&ours))?.is_noop());
    kid_by_hand(&m, "Data");
    block_on(m.deploy_document(&engine, &data, &ApproveAll))?;
    assert!(!m.snapshot().cloud.contains_key("Kid"));
    kid_by_hand(&m, "Data");
    block_on(m.deploy_document(&engine, &ours, &ApproveAll))?;
    let taken = m.snapshot().cloud["Kid"].clone();
    assert_eq!((taken.by_hand, taken.owner.as_str()), (false, "Kid"));
    assert!(m.sim.world().violations.is_empty());

    let m = Machine::new(75, shape);
    let mut engine = m.engine();
    block_on(m.deploy_document(&engine, &data, &ApproveAll))?;
    let mut durable = m.snapshot();
    let theirs = Object {
        instance: "foreign".into(),
        region: 1,
        ..Object::default()
    };
    durable.cloud.insert("Else".into(), theirs);
    m.restore(&durable, None);
    kid_by_hand(&m, "Else");
    let before = m.snapshot();
    let elsewhere = app(json!([thing("Data", 1, 1), kid("Else")]));
    let error = block_on(m.deploy_document(&engine, &elsewhere, &ApproveAll)).unwrap_err();
    assert!(error.to_string().contains("adoption"), "{error}");
    assert!(m.snapshot() == before);
    engine.options.adopt = true;
    block_on(m.deploy_document(&engine, &elsewhere, &ApproveAll))?;
    assert_eq!(m.snapshot().cloud["Kid"].owner, "Kid");
    assert!(m.sim.world().violations.is_empty());
    Ok(())
}
