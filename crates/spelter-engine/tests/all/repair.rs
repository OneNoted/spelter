use crate::common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use common::{Cloud, World, document, reference, widget};
use futures::executor::block_on;
use serde_json::{Value, json};
use spelter_core::{BoxFuture, Data, Document, ErrorKind, Result, Row, StateStore, Tree};
use spelter_engine::{
    Apply, ApproveAll, Delete, Drift, DriftReport, Effect, Identity, Observe, Observed, Opaque,
    PlanRequest, Planned, Provider, Selection,
};

#[derive(Clone, Default)]
struct Shaped {
    cloud: Cloud,
    version: u32,
    secrets: bool,
    replaces: bool,
    guarded: bool,
    forecast_moves: bool,
    write_moves: bool,
}

fn moved<L>(attrs: &mut Tree<L>) {
    if let Tree::Map(map) = attrs
        && let Some(Tree::String(arn)) = map.get_mut("arn")
    {
        arn.push_str("-moved");
    }
}

impl Provider for Shaped {
    fn version(&self) -> u32 {
        self.version
    }

    fn generates_secrets(&self) -> bool {
        self.secrets
    }

    fn describe(&self, request: &spelter_core::Inspection<'_>) -> spelter_core::Description {
        spelter_core::Description {
            access: self.guarded.then(
                || json!({ "allow": request.props.get("scope").cloned().unwrap_or(Value::Null) }),
            ),
            ..Default::default()
        }
    }

    fn physical_key(&self, identity: Identity<'_>, props: &spelter_core::Sealed) -> Result<String> {
        self.cloud.physical_key(identity, props)
    }

    fn observe<'a>(&'a self, request: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        self.cloud.observe(request)
    }

    fn plan<'a>(&'a self, request: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
        let replaces = self.replaces && request.prior.is_some();
        let moves = self.forecast_moves && request.prior.is_some();
        let planned = self.cloud.plan(request);
        Box::pin(async move {
            let mut planned = planned.await?;
            if replaces {
                planned.effect = Effect::Replace {
                    delete_first: false,
                };
            }
            if moves {
                moved(&mut planned.attrs);
            }
            Ok(planned)
        })
    }

    fn apply<'a>(&'a self, request: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        let moves = self.write_moves && request.prior.is_some();
        let applied = self.cloud.apply(request);
        Box::pin(async move {
            let mut attrs = applied.await?;
            if moves {
                moved(&mut attrs);
            }
            Ok(attrs)
        })
    }

    fn delete<'a>(&'a self, request: Delete<'a>) -> BoxFuture<'a, Result<()>> {
        self.cloud.delete(request)
    }
}

#[derive(Clone, Default)]
struct Net(Arc<Mutex<(u64, bool)>>);

impl Net {
    fn lose(&self) {
        self.0.lock().unwrap().1 = false;
    }
}

impl Provider for Net {
    fn observe<'a>(&'a self, _: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        let (serial, exists) = *self.0.lock().unwrap();
        Box::pin(async move {
            Ok(exists.then(|| Observed {
                notes: Vec::new(),
                attrs: json!({ "serial": serial, "address": format!("net-{serial}") }),
                evidence: spelter_engine::Evidence {
                    named_for_instance: true,
                    ..Default::default()
                },
            }))
        })
    }

    fn plan<'a>(&'a self, _: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
        Box::pin(async move {
            Ok(Planned {
                effect: Effect::Update,
                attrs: Tree::Leaf(Opaque::Unknown),
                notes: Vec::new(),
                takes: Default::default(),
            })
        })
    }

    fn apply<'a>(&'a self, _: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        let mut state = self.0.lock().unwrap();
        state.0 += 1;
        state.1 = true;
        let serial = state.0;
        Box::pin(async move {
            Ok(Tree::from(
                json!({ "serial": serial, "address": format!("net-{serial}") }),
            ))
        })
    }

    fn delete<'a>(&'a self, _: Delete<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

fn shaped(world: &mut World, kind: &str, shape: Shaped) {
    let shape = Shaped {
        cloud: world.cloud.clone(),
        ..shape
    };
    world.providers.insert(kind, None, Arc::new(shape));
}

fn net(world: &mut World) -> Net {
    let net = Net::default();
    world
        .providers
        .insert("Test.Net", None, Arc::new(net.clone()));
    net
}

fn of(kind: &str, id: &str, props: Value) -> Value {
    json!({ "id": id, "type": kind, "props": props })
}

fn computed(id: &str, attribute: &str) -> Value {
    json!({ "$call": { "closure": 1, "args": [reference(id, attribute)] } })
}

fn repair(world: &World) -> Result<DriftReport> {
    block_on(
        world
            .engine()
            .repair("test", "unit", &spelter_engine::ApprovePlanned),
    )
}

fn resize(world: &World, name: &str, size: u64) {
    world.cloud.state().widgets.get_mut(name).unwrap().size = size;
}

fn snapshot(world: &World) -> (Vec<Row>, Vec<(String, u64, String)>) {
    let cloud = world
        .cloud
        .state()
        .widgets
        .iter()
        .map(|(name, widget)| (name.clone(), widget.size, widget.label.clone()))
        .collect();
    (world.rows("unit"), cloud)
}

fn put(world: &World, row: &Row) {
    block_on(block_on(world.state.lock("test", "unit")).unwrap().put(row)).unwrap();
}

#[test]
fn a_consumer_behind_its_source_keeps_the_value_it_recorded() {
    let mut world = World::new();
    let app = |size| {
        document(json!([
            widget("Source", json!({ "name": "source", "size": size })),
            widget(
                "User",
                json!({ "name": "user", "size": reference("Source", "size") })
            ),
        ]))
    };
    world.deploy(&app(1)).unwrap();
    let mut doc = Document::read(&app(2)).unwrap();
    world.options.selection = Selection::project(&mut doc, &["Source".into()], &[]).unwrap();
    block_on(world.engine().deploy(&doc, &ApproveAll)).unwrap();
    world.options.selection = None;
    assert_eq!(world.cloud.get("source").unwrap().size, 2);
    assert_eq!(world.cloud.get("user").unwrap().size, 1);
    let recorded = world.row("User").unwrap();
    resize(&world, "user", 9);

    let report = repair(&world).unwrap();
    assert_eq!(report.resources["User"], Drift::Repaired);
    assert_eq!(world.cloud.get("user").unwrap().size, 1);
    assert_eq!(
        world.row("User").unwrap().current().inputs(),
        recorded.current().inputs()
    );
}

#[test]
fn a_repaired_row_keeps_its_links_upstream_and_inputs() {
    for missing in [false, true] {
        let world = World::new();
        let app = document(json!([
            widget("Source", json!({ "name": "source", "size": 2 })),
            widget("Other", json!({ "name": "other", "size": 4 })),
            {
                "id": "User",
                "type": "Test.Widget",
                "props": {
                    "name": "user",
                    "label": reference("Source", "arn"),
                    "tag": computed("Source", "size"),
                },
                "given": { "use": {
                    "capability": "Test.Use",
                    "on": ["Other", "Source"],
                    "allow": [],
                    "wiring": reference("Other", "name"),
                } },
            },
        ]));
        world.deploy(&app).unwrap();
        let before = world.rows("unit");
        resize(&world, "user", 9);
        if missing {
            world.cloud.state().widgets.remove("source");
        }

        repair(&world).unwrap();
        for (old, new) in before.iter().zip(world.rows("unit")) {
            assert_eq!(old.id(), new.id());
            assert_eq!(old.links(), new.links(), "{}", old.id());
            assert_eq!(old.current().upstream(), new.current().upstream());
            assert_eq!(old.current().inputs(), new.current().inputs());
            assert_eq!(old.current().instance(), new.current().instance());
        }
        let user = world.row("User").unwrap();
        assert!(user.links().iter().any(|link| link.computed));
        assert!(user.links().iter().any(|link| !link.computed));
        assert!(world.plan(&app).unwrap().is_noop());
    }
}

#[test]
fn a_repair_whose_update_would_take_contents_writes_nothing() {
    for holds in [None, Some("orders")] {
        let world = World::new();
        let app = document(json!([
            widget("Main", json!({ "name": "main", "size": 3 })),
            widget("Other", json!({ "name": "other", "size": 3 })),
        ]));
        world.deploy(&app).unwrap();
        world.cloud.insert_foreign("main/inner");
        {
            let mut cloud = world.cloud.state();
            cloud.widgets.get_mut("main/inner").unwrap().holds = holds.map(str::to_owned);
            cloud.takes.insert("main".into(), vec!["main/inner".into()]);
        }
        resize(&world, "main", 8);
        resize(&world, "other", 8);
        world.cloud.clear_log();
        let main = world.row("Main").unwrap();

        let before = snapshot(&world);
        assert!(repair(&world).is_err());
        assert_eq!(snapshot(&world), before);
        assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
        assert_eq!(world.row("Main").unwrap(), main);
        assert_eq!(world.cloud.get("main").unwrap().size, 8);
        assert!(world.cloud.get("main/inner").is_some());
        assert!(!world.cloud.log().contains(&"update Main".to_owned()));
    }
}

#[test]
fn a_repair_that_would_change_permissions_is_refused_and_the_same_permissions_are_repaired() {
    for changes in [true, false] {
        let mut world = World::new();
        let net = net(&mut world);
        shaped(
            &mut world,
            "Test.Guarded",
            Shaped {
                guarded: true,
                ..Shaped::default()
            },
        );
        let scope = if changes {
            reference("Net", "address")
        } else {
            json!("everything")
        };
        let app = document(json!([
            of("Test.Net", "Net", json!({})),
            of(
                "Test.Guarded",
                "User",
                json!({ "name": "user", "label": reference("Net", "address"), "scope": scope }),
            ),
        ]));
        world.deploy(&app).unwrap();
        assert!(world.row("User").unwrap().current().access().is_some());
        let user = world.row("User").unwrap();
        net.lose();
        world.cloud.clear_log();

        let repaired = repair(&world);
        if changes {
            let error = repaired.unwrap_err();
            assert!(error.to_string().contains("permissions"), "{error}");
            assert_eq!(error.kind(), ErrorKind::Conflict);
            assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
            assert_eq!(
                world.row("User").unwrap().current().inputs(),
                user.current().inputs()
            );
        } else {
            repaired.unwrap();
            assert_eq!(world.cloud.get("user").unwrap().label, "net-2");
            assert_eq!(world.cloud.log(), ["update User"]);
        }
    }
}

#[test]
fn a_provider_upgrade_outside_the_drift_does_not_stop_a_repair() {
    let mut world = World::new();
    shaped(&mut world, "Test.Other", Shaped::default());
    let app = document(json!([
        widget("Main", json!({ "name": "main", "size": 3 })),
        of("Test.Other", "Other", json!({ "name": "other", "size": 3 })),
    ]));
    world.deploy(&app).unwrap();
    shaped(
        &mut world,
        "Test.Other",
        Shaped {
            version: 1,
            ..Shaped::default()
        },
    );
    let other = world.row("Other").unwrap();
    resize(&world, "main", 8);

    let report = repair(&world).unwrap();
    assert_eq!(report.resources["Main"], Drift::Repaired);
    assert_eq!(world.cloud.get("main").unwrap().size, 3);
    assert_eq!(world.row("Other").unwrap(), other);
}

#[test]
fn a_drifted_row_that_needs_a_provider_upgrade_is_refused_before_any_write() {
    let mut world = World::new();
    shaped(&mut world, "Test.Other", Shaped::default());
    let app = document(json!([
        widget("Main", json!({ "name": "main", "size": 3 })),
        of("Test.Other", "Other", json!({ "name": "other", "size": 3 })),
    ]));
    world.deploy(&app).unwrap();
    shaped(
        &mut world,
        "Test.Other",
        Shaped {
            version: 1,
            ..Shaped::default()
        },
    );
    resize(&world, "main", 8);
    resize(&world, "other", 8);
    world.cloud.clear_log();
    let before = snapshot(&world);

    let error = repair(&world).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Other needs a provider upgrade. Run deploy"
    );
    assert_eq!(error.kind(), ErrorKind::Conflict);
    assert_eq!(snapshot(&world), before);
    assert!(world.cloud.log().is_empty());
}

#[test]
fn a_repair_that_needs_a_replacement_is_refused_before_any_write() {
    let mut world = World::new();
    shaped(
        &mut world,
        "Test.Fragile",
        Shaped {
            replaces: true,
            ..Shaped::default()
        },
    );
    let app = document(json!([
        widget("Main", json!({ "name": "main", "size": 3 })),
        of(
            "Test.Fragile",
            "Fragile",
            json!({ "name": "fragile", "size": 3 })
        ),
    ]));
    world.deploy(&app).unwrap();
    resize(&world, "main", 8);
    resize(&world, "fragile", 8);
    world.cloud.clear_log();
    let before = snapshot(&world);

    let error = repair(&world).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Fragile: repairing it needs a replacement. Run deploy"),
        "{error}"
    );
    assert_eq!(error.kind(), ErrorKind::Conflict);
    assert_eq!(snapshot(&world), before);
    assert!(world.cloud.log().is_empty());
}

#[test]
fn a_consumer_with_private_attributes_is_refused_before_any_write() {
    let mut world = World::keyed();
    shaped(
        &mut world,
        "Test.Secretive",
        Shaped {
            secrets: true,
            ..Shaped::default()
        },
    );
    let app = document(json!([
        widget("Main", json!({ "name": "main", "size": 3 })),
        of(
            "Test.Secretive",
            "Keeper",
            json!({ "name": "keeper", "label": reference("Main", "name") }),
        ),
    ]));
    world.deploy(&app).unwrap();
    resize(&world, "main", 8);
    world.cloud.clear_log();
    let before = snapshot(&world);

    let error = repair(&world).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("Keeper has private attributes."),
        "{error}"
    );
    assert_eq!(error.kind(), ErrorKind::Conflict);
    assert_eq!(snapshot(&world), before);
    assert!(world.cloud.log().is_empty());
}

#[test]
fn a_drifted_row_with_a_secret_is_repaired_with_the_deployed_value_and_no_other() {
    let world = World::keyed();
    world.secret("TOKEN", "never-print");
    let app = |token: Value| {
        document(json!([
            widget("Main", json!({ "name": "main", "size": 3 })),
            widget(
                "Locked",
                json!({ "name": "locked", "size": 3, "token": token })
            ),
        ]))
    };
    let named = app(json!({ "$secret": "TOKEN" }));
    world.deploy(&named).unwrap();
    let recorded = world.row("Locked").unwrap();
    let drift = || {
        resize(&world, "main", 8);
        resize(&world, "locked", 8);
        world.cloud.clear_log();
    };
    let refused = |said: &str| {
        let before = snapshot(&world);
        let error = repair(&world).unwrap_err().to_string();
        assert!(error.contains(said) && error.contains("Locked"), "{error}");
        assert!(
            !error.contains("never-print") && !error.contains("another"),
            "{error}"
        );
        assert_eq!(snapshot(&world), before);
        assert!(world.cloud.log().is_empty());
    };
    drift();
    world.secret("TOKEN", "another");
    refused("requires a secret that is not what TOKEN holds now");
    world.answers.secrets.lock().unwrap().clear();
    refused("could not read secret TOKEN");

    world.secret("TOKEN", "never-print");
    let shown = Mutex::new(String::new());
    let show = common::Meanwhile(|plan: &_| *shown.lock().unwrap() = format!("{plan}"), true);
    block_on(world.engine().repair("test", "unit", &show)).unwrap();
    let shown = shown.into_inner().unwrap();
    assert!(
        shown.contains("~ Locked") && shown.contains("~ Main"),
        "{shown}"
    );
    assert!(!shown.contains("never-print"), "{shown}");
    assert_eq!(world.cloud.get("locked").unwrap().size, 3);
    let token = world.cloud.get("locked").unwrap().token;
    assert_eq!(token.as_deref(), Some("never-print"));
    let now = world.row("Locked").unwrap();
    assert_eq!(now.current().inputs(), recorded.current().inputs());
    assert_eq!(
        now.current().secret_inputs(),
        recorded.current().secret_inputs()
    );
    assert!(world.plan(&named).unwrap().is_noop());

    let joined = app(json!({ "$concat": ["Bearer ", { "$secret": "TOKEN" }] }));
    world.deploy(&joined).unwrap();
    drift();
    refused("requires a secret that is not what TOKEN holds now");
}

#[test]
fn a_repair_nobody_approves_writes_nothing() {
    struct Declines;
    impl spelter_engine::Approver for Declines {
        fn plan<'a>(&'a self, _: &'a spelter_engine::Plan) -> BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn amendment<'a>(&'a self, _: spelter_engine::Amendment<'a>) -> BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
    }
    let world = World::new();
    let main = widget("Main", json!({ "name": "main", "size": 3 }));
    world.deploy(&document(json!([main]))).unwrap();
    resize(&world, "main", 8);
    world.cloud.clear_log();
    let before = snapshot(&world);
    let declined = block_on(world.engine().repair("test", "unit", &Declines)).unwrap_err();
    assert!(declined.to_string().contains("not approved"), "{declined}");
    assert_eq!(snapshot(&world), before);
    assert!(world.cloud.log().is_empty());
}

#[test]
fn a_row_given_a_resource_with_a_sealed_secret_is_repaired() {
    let world = World::keyed();
    world.secret("TOKEN", "never-print");
    let app = document(json!([
        widget(
            "Locked",
            json!({ "name": "locked", "size": 3, "token": { "$secret": "TOKEN" } }),
        ),
        {
            "id": "User",
            "type": "Test.Widget",
            "props": { "name": "user", "size": 3, "label": reference("Locked", "arn") },
            "given": { "use": {
                "capability": "Test.Use",
                "on": ["Locked"],
                "allow": [],
                "wiring": reference("Locked", "name"),
            } },
        },
    ]));
    world.deploy(&app).unwrap();
    let locked = world.row("Locked").unwrap();
    resize(&world, "user", 8);
    world.cloud.clear_log();

    let report = repair(&world).unwrap();
    assert_eq!(report.resources["User"], Drift::Repaired);
    assert_eq!(report.resources["Locked"], Drift::Unchanged);
    assert_eq!(world.cloud.log(), ["update User"]);
    assert_eq!(world.cloud.get("user").unwrap().size, 3);
    assert_eq!(world.row("Locked").unwrap(), locked);
}

#[test]
fn a_consumer_of_a_lookup_is_repaired() {
    let world = World::new();
    world.cloud.insert_foreign("outside");
    let app = document(json!([
        { "id": "Found", "type": "Test.Widget", "lookup": true, "props": { "name": "outside" } },
        widget(
            "User",
            json!({
                "name": "user",
                "size": 3,
                "label": reference("Found", "arn"),
                "tag": computed("Found", "size"),
            }),
        ),
    ]));
    world.deploy(&app).unwrap();
    let user = world.row("User").unwrap();
    assert_eq!(user.links().len(), 2);
    resize(&world, "user", 8);
    world.cloud.clear_log();

    let report = repair(&world).unwrap();
    assert_eq!(report.resources["User"], Drift::Repaired);
    assert_eq!(world.cloud.log(), ["update User"]);
    assert_eq!(
        world.cloud.get("user").unwrap().label,
        "arn:test:widget/outside"
    );
    assert_eq!(
        world.row("User").unwrap().current().inputs(),
        user.current().inputs()
    );
    assert_eq!(world.row("User").unwrap().links(), user.links());
}

#[test]
fn an_unowned_row_stops_a_repair_before_any_write() {
    let world = World::new();
    let app = document(json!([
        widget("Main", json!({ "name": "main", "size": 3 })),
        widget("Taken", json!({ "name": "taken", "size": 3 })),
    ]));
    world.deploy(&app).unwrap();
    world.cloud.insert_foreign("taken");
    resize(&world, "main", 8);
    world.cloud.clear_log();
    let before = snapshot(&world);

    let error = repair(&world).unwrap_err();
    assert!(error.to_string().contains("Taken"), "{error}");
    assert_eq!(error.kind(), ErrorKind::Conflict);
    assert_eq!(snapshot(&world), before);
    assert!(world.cloud.log().is_empty());
}

#[test]
fn a_consumer_whose_source_keeps_its_attributes_is_not_written() {
    let world = World::new();
    let app = document(json!([
        widget("Main", json!({ "name": "main", "size": 3 })),
        widget(
            "User",
            json!({ "name": "user", "label": reference("Main", "arn") })
        ),
    ]));
    world.deploy(&app).unwrap();
    let user = world.row("User").unwrap();
    resize(&world, "main", 8);
    world.cloud.clear_log();

    let report = repair(&world).unwrap();
    assert_eq!(report.resources["Main"], Drift::Repaired);
    assert_eq!(report.resources["User"], Drift::Unchanged);
    assert_eq!(world.cloud.log(), ["update Main"]);
    assert_eq!(world.row("User").unwrap(), user);
}

#[test]
fn a_computed_input_whose_source_comes_back_different_is_left_to_a_deploy() {
    let mut world = World::new();
    let net = net(&mut world);
    let app = document(json!([
        of("Test.Net", "Net", json!({})),
        widget(
            "User",
            json!({ "name": "user", "label": computed("Net", "serial") })
        ),
    ]));
    world.deploy(&app).unwrap();
    assert_eq!(world.cloud.get("user").unwrap().label, "size 1");
    net.lose();
    world.cloud.clear_log();

    let error = repair(&world).unwrap_err().to_string();
    assert!(error.contains("User/props/label"), "{error}");
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
    assert_eq!(world.cloud.get("user").unwrap().label, "size 1");
    assert_eq!(
        repair(&world).unwrap().resources["User"],
        Drift::Interrupted
    );

    world.deploy(&app).unwrap();
    assert_eq!(world.cloud.get("user").unwrap().label, "size 2");
    assert!(world.plan(&app).unwrap().is_noop());
}

fn first_scheme(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(seal)) = map.get_mut("$sealed") {
                *seal = "v1:legacy".into();
            }
            map.values_mut().for_each(first_scheme);
        }
        Value::Array(items) => items.iter_mut().for_each(first_scheme),
        _ => {}
    }
}

#[test]
fn a_secret_sealed_under_the_first_scheme_is_refused_before_any_write() {
    let world = World::keyed();
    world.secret("TOKEN", "never-print");
    let app = document(json!([widget(
        "Main",
        json!({ "name": "main", "size": 3, "token": { "$secret": "TOKEN" } }),
    )]));
    world.deploy(&app).unwrap();
    assert_eq!(
        world.cloud.get("main").unwrap().token.as_deref(),
        Some("never-print")
    );
    let mut row = serde_json::to_value(world.row("Main").unwrap()).unwrap();
    first_scheme(&mut row);
    let row: Row = serde_json::from_value(row).unwrap();
    assert_eq!(row.current().inputs().props.get("token"), Some(&Tree::Null));
    put(&world, &row);
    resize(&world, "main", 8);
    world.cloud.clear_log();

    let before = snapshot(&world);

    let error = repair(&world).unwrap_err().to_string();
    assert!(
        error.contains("Main requires a secret that state only fingerprints"),
        "{error}"
    );
    assert!(!error.contains("never-print"));
    assert_eq!(snapshot(&world), before);
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
    assert_eq!(
        world.cloud.get("main").unwrap().token.as_deref(),
        Some("never-print")
    );
}

#[test]
fn the_recorded_values_of_other_rows_reach_a_repaired_consumer_unchanged() {
    let world = World::new();
    let app = document(json!([
        widget("Main", json!({ "name": "main", "size": 3 })),
        widget("Other", json!({ "name": "other", "size": 5 })),
        widget(
            "User",
            json!({ "name": "user", "label": reference("Other", "arn"), "size": reference("Main", "size") }),
        ),
    ]));
    world.deploy(&app).unwrap();
    world.cloud.state().widgets.remove("main");
    resize(&world, "user", 9);
    world.cloud.clear_log();

    let report = repair(&world).unwrap();
    assert_eq!(report.resources["Main"], Drift::Repaired);
    assert_eq!(report.resources["User"], Drift::Repaired);
    assert_eq!(report.resources["Other"], Drift::Unchanged);
    assert_eq!(world.cloud.log(), ["create Main", "update User"]);
    let user = world.cloud.get("user").unwrap();
    assert_eq!(
        (user.label.as_str(), user.size),
        ("arn:test:widget/other", 3)
    );
    let rows: BTreeMap<_, _> = world
        .rows("unit")
        .into_iter()
        .map(|row| (row.id().to_owned(), row))
        .collect();
    assert!(
        rows.values()
            .all(|row| row.status() == spelter_core::Status::Live)
    );
    assert!(world.plan(&app).unwrap().is_noop());
}

#[test]
fn a_secret_joined_into_permissions_under_the_first_scheme_is_refused_before_any_write() {
    let world = World::keyed();
    world.secret("TOKEN", "never-print");
    let app = document(json!([{
        "id": "Main",
        "type": "Test.Widget",
        "props": { "name": "main", "size": 3 },
        "given": { "token": {
            "capability": "Test.Token",
            "on": [],
            "wiring": "AUTH",
            "allow": [{ "auth": { "$concat": ["Bearer ", { "$secret": "TOKEN" }] } }],
        } },
    }]));
    world.deploy(&app).unwrap();
    let mut row = serde_json::to_value(world.row("Main").unwrap()).unwrap();
    first_scheme(&mut row);
    row["current"]["secret_inputs"] = json!([]);
    let row: Row = serde_json::from_value(row).unwrap();
    assert!(row.current().secret_inputs().is_empty());
    assert!(!row.current().permission_text().is_empty());
    put(&world, &row);
    resize(&world, "main", 8);
    world.cloud.clear_log();
    let before = snapshot(&world);

    let error = repair(&world).unwrap_err().to_string();
    assert!(
        error.contains("Main requires a secret that state only fingerprints"),
        "{error}"
    );
    assert_eq!(snapshot(&world), before);
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
}

fn lagging_twice(computed_key: &str) -> World {
    let mut world = World::new();
    let app = |size| {
        document(json!([
            widget("Source", json!({ "name": "source", "size": size })),
            widget(
                "User",
                json!({
                    "name": "user",
                    "size": reference("Source", "size"),
                    computed_key: computed("Source", "size"),
                })
            ),
        ]))
    };
    world.deploy(&app(1)).unwrap();
    let mut doc = Document::read(&app(2)).unwrap();
    world.options.selection = Selection::project(&mut doc, &["Source".into()], &[]).unwrap();
    block_on(world.engine().deploy(&doc, &ApproveAll)).unwrap();
    world.options.selection = None;
    resize(&world, "user", 9);
    world
}

#[test]
fn a_consumer_behind_its_source_through_a_direct_and_a_computed_link_keeps_both() {
    for computed_key in ["label", "tag"] {
        let world = lagging_twice(computed_key);
        let recorded = world.row("User").unwrap();
        let report = repair(&world).unwrap();
        assert_eq!(report.resources["User"], Drift::Repaired);
        assert_eq!(world.cloud.get("user").unwrap().size, 1);
        assert_eq!(
            world.row("User").unwrap().current().inputs(),
            recorded.current().inputs()
        );
    }
}

#[test]
fn a_reference_under_a_dollar_key_is_repaired_with_its_recorded_value() {
    let world = World::new();
    let app = document(json!([
        widget("Source", json!({ "name": "source", "size": 2 })),
        widget(
            "User",
            json!({
                "name": "user",
                "size": 3,
                "meta": { "$literal": { "$x": reference("Source", "arn") } },
            })
        ),
    ]));
    world.deploy(&app).unwrap();
    let recorded = world.row("User").unwrap();
    assert_eq!(recorded.links()[0].pointer, "/props/meta/$x");
    resize(&world, "user", 9);

    let report = repair(&world).unwrap();
    assert_eq!(report.resources["User"], Drift::Repaired);
    assert_eq!(world.cloud.get("user").unwrap().size, 3);
    assert_eq!(
        world.row("User").unwrap().current().inputs(),
        recorded.current().inputs()
    );
}

#[test]
fn a_reference_under_a_dollar_key_takes_the_new_value_of_a_source_that_changed() {
    let mut world = World::new();
    let net = net(&mut world);
    let app = document(json!([
        of("Test.Net", "Net", json!({})),
        widget(
            "User",
            json!({
                "name": "user",
                "meta": { "$literal": { "$x": reference("Net", "address") } },
            })
        ),
    ]));
    world.deploy(&app).unwrap();
    net.lose();

    let report = repair(&world).unwrap();
    assert_eq!(report.resources["Net"], Drift::Repaired);
    assert_eq!(report.resources["User"], Drift::Rewritten);
    let user = world.row("User").unwrap();
    assert_eq!(user.status(), spelter_core::Status::Live);
    let meta = user.current().inputs().props.get("meta");
    assert_eq!(
        meta.and_then(|meta| meta.get("$x")).and_then(Tree::as_str),
        Some("net-2")
    );
    assert!(world.plan(&app).unwrap().is_noop());
}

#[test]
fn a_permission_change_known_when_planning_is_refused_before_any_write() {
    let mut world = World::new();
    shaped(
        &mut world,
        "Test.Moving",
        Shaped {
            forecast_moves: true,
            ..Shaped::default()
        },
    );
    shaped(
        &mut world,
        "Test.Guarded",
        Shaped {
            guarded: true,
            ..Shaped::default()
        },
    );
    let app = document(json!([
        of(
            "Test.Moving",
            "Source",
            json!({ "name": "source", "size": 3 })
        ),
        of(
            "Test.Guarded",
            "User",
            json!({ "name": "user", "scope": reference("Source", "arn") }),
        ),
        widget("Other", json!({ "name": "other", "size": 3 })),
    ]));
    world.deploy(&app).unwrap();
    resize(&world, "source", 8);
    resize(&world, "other", 8);
    world.cloud.clear_log();
    let before = snapshot(&world);

    let error = repair(&world).unwrap_err();
    assert_eq!(
        error.to_string(),
        "User: repair needs different permissions. Review a new plan"
    );
    assert_eq!(error.kind(), ErrorKind::Conflict);
    assert_eq!(snapshot(&world), before);
    assert!(world.cloud.log().is_empty(), "{:?}", world.cloud.log());
}

#[test]
fn a_source_that_writes_other_than_its_forecast_leaves_its_consumer_to_a_deploy() {
    let mut world = World::new();
    shaped(
        &mut world,
        "Test.Shifty",
        Shaped {
            write_moves: true,
            ..Shaped::default()
        },
    );
    let app = document(json!([
        of(
            "Test.Shifty",
            "Source",
            json!({ "name": "source", "size": 3 })
        ),
        widget(
            "User",
            json!({ "name": "user", "label": reference("Source", "arn") })
        ),
    ]));
    world.deploy(&app).unwrap();
    resize(&world, "source", 8);
    world.cloud.clear_log();

    let error = repair(&world).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("User: stopped before changing it"),
        "{error}"
    );
    assert_eq!(world.cloud.log(), ["update Source"]);
    assert_eq!(
        world.cloud.get("user").unwrap().label,
        "arn:test:widget/source"
    );
    let user = world.row("User").unwrap();
    assert_eq!(
        user.status(),
        spelter_core::Status::Pending(spelter_core::Step::Update)
    );

    world.deploy(&app).unwrap();
    assert_eq!(
        world.cloud.get("user").unwrap().label,
        "arn:test:widget/source-moved"
    );
    assert_eq!(
        world.row("User").unwrap().status(),
        spelter_core::Status::Live
    );
}
