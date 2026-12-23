use crate::common;

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::Mutex;

use common::{Cloud, Widget, options};
use serde::Deserialize;
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::serde_json::{Value, json};
use spelter::{
    Action, Apply, Data, Declaration, Delete, Forecast, Found, Given, Grant, Host, MemoryState,
    Observe, Options, Planning, Provider, Run,
};

#[derive(Clone, Default)]
struct PlatformEnv {
    wiring: BTreeMap<String, Value>,
}

thread_local! {
    static FUNCTIONS: Mutex<BTreeMap<String, FuncAttrs>> = const { Mutex::new(BTreeMap::new()) };
    static PLATFORM_ENV: Mutex<PlatformEnv> = Mutex::new(PlatformEnv::default());
    static REPLIES: Mutex<Vec<String>> = const { Mutex::new(Vec::new()) };
}

#[derive(Clone, Default)]
struct Platform;

spelter::manages!(Platform: Func<(), Text>);

#[spelter::attrs]
struct FuncAttrs {
    name: String,
    allowed: Vec<String>,
    wiring: BTreeMap<String, Value>,
}

struct NoHandler;

trait Event: Sized + 'static {
    fn companions<B: Bindings<Func>>(cx: &Scope, function: &Handle<Func<B, Self>>) {
        let _ = (cx, function);
    }

    fn deliver() -> Self;
}

struct Text(String);

impl Event for Text {
    fn deliver() -> Self {
        Text("ping".into())
    }
}

struct Tick;

impl Event for Tick {
    fn companions<B: Bindings<Func>>(cx: &Scope, function: &Handle<Func<B, Self>>) {
        let id = function.id().rsplit('/').next().unwrap_or_default();
        cx.add(Widget::new(format!("{id}Timer")).label(interpolate!("ticks {}", function.name)));
    }

    fn deliver() -> Self {
        Tick
    }
}

type Serve<B> = Box<dyn FnOnce(B) -> LocalBoxFuture<'static, String> + Send>;

struct Func<B = NoHandler, E = NoHandler> {
    declaration: Declaration,
    serve: Option<Serve<B>>,
    event: PhantomData<fn(E)>,
}

#[derive(Deserialize)]
struct FuncProps {
    #[serde(default)]
    memory: Option<u32>,
}

impl Func {
    fn new(id: &str) -> Self {
        Func {
            declaration: Declaration::new(id),
            serve: None,
            event: PhantomData,
        }
    }

    fn handler<B: 'static, E: Event>(
        self,
        handler: impl AsyncFn(&B, E) -> String + Send + 'static,
    ) -> Func<B, E> {
        Func {
            declaration: self.declaration,
            serve: Some(Box::new(move |given: B| {
                Box::pin(async move { handler(&given, E::deliver()).await })
            })),
            event: PhantomData,
        }
    }
}

impl<B, E> Func<B, E> {
    fn memory(mut self, megabytes: u32) -> Self {
        self.declaration.set::<u32>("memory", megabytes);
        self
    }
}

impl Host for Func {
    type Allow = String;
    type Env = PlatformEnv;
}

impl<B: Bindings<Func>, E: Event> Resource for Func<B, E> {
    const TYPE: &'static str = "Test.Func";
    const ORIGIN: &'static str = "tests";
    type Props = FuncProps;
    type Secrets = ();
    type Attrs = FuncAttrs;
    type Provider = Platform;

    fn declaration(&self) -> &Declaration {
        &self.declaration
    }

    fn declaration_mut(&mut self) -> &mut Declaration {
        &mut self.declaration
    }

    fn secrets(_: Data) -> Result<()> {
        Ok(())
    }

    fn given(&self, cx: &Scope) -> Result<Given> {
        Given::of::<Func, B>(cx)
    }

    fn companions(&self, cx: &Scope, this: &Handle<Self>) {
        E::companions(cx, this);
    }

    fn run(self) -> Option<Run> {
        let serve = self.serve?;
        Some(Box::new(move || {
            Box::pin(async move {
                let env = PLATFORM_ENV.with(|env| env.lock().unwrap().clone());
                let wiring = env
                    .wiring
                    .iter()
                    .map(|(field, value)| (field.clone(), Data::from(value.clone())))
                    .collect();
                let given: B = spelter::connect::<Func, B>(wiring, &env).await?;
                let reply = serve(given).await;
                REPLIES.with(|replies| replies.lock().unwrap().push(reply));
                Ok(())
            })
        }))
    }
}

impl<B: Bindings<Func>, E: Event> Provider<Func<B, E>> for Platform {
    fn stable_identity(&self, identity: spelter::Identity<'_>) -> Option<Forecast<Func<B, E>>> {
        Some(Forecast::<Func<B, E>>::update().know(|f| &f.name, &identity.physical_name()))
    }

    async fn observe(&self, req: Observe<'_, Func<B, E>>) -> Result<Option<Found<FuncAttrs>>> {
        Ok(FUNCTIONS.with(|functions| {
            functions
                .lock()
                .unwrap()
                .get(&req.identity.physical_name())
                .cloned()
                .map(|attrs| {
                    let named = spelter::Evidence {
                        named_for_instance: true,
                        ..spelter::Evidence::default()
                    };
                    Found::new(attrs, named)
                })
        }))
    }

    async fn plan(&self, request: Planning<'_, Func<B, E>>) -> Result<Forecast<Func<B, E>>> {
        Ok(request
            .forecast()
            .know(|function| &function.name, &request.identity.physical_name()))
    }

    async fn apply(&self, request: Apply<'_, Func<B, E>>) -> Result<FuncAttrs> {
        let _ = request.props.memory;
        let (allowed, wiring) = spelter::allowed::<Func>(request.given)?;
        let attrs = FuncAttrs {
            name: request.identity.physical_name(),
            allowed,
            wiring: wiring
                .into_iter()
                .map(|(field, data)| (field, data.expose()))
                .collect(),
        };
        FUNCTIONS.with(|functions| {
            functions
                .lock()
                .unwrap()
                .insert(attrs.name.clone(), attrs.clone())
        });
        Ok(attrs)
    }

    async fn delete(&self, req: Delete<'_, Func<B, E>>) -> Result<()> {
        FUNCTIONS.with(|functions| {
            functions
                .lock()
                .unwrap()
                .remove(&req.identity.physical_name())
        });
        Ok(())
    }
}

struct ReadWidget<D> {
    name: String,
    widget: PhantomData<fn() -> D>,
}

impl<D> ReadWidget<D> {
    fn describe(&self) -> String {
        format!("widget {}", self.name)
    }
}

impl<D: Declare<Resource = Widget> + Default + 'static> Bindings<Func> for ReadWidget<D> {
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Func, String>> {
        let widget = cx.resolve::<D>();
        Ok(Grant::new("Test.ReadWidget", &widget.name)
            .may("read", &widget)
            .allow(interpolate!("read {}", widget.name)))
    }

    async fn connect(name: String, _: &PlatformEnv) -> Result<Self> {
        Ok(ReadWidget {
            name,
            widget: PhantomData,
        })
    }
}

static GREETING: Mutex<String> = Mutex::new(String::new());

struct Greeting(String);

impl Bindings<Func> for Greeting {
    type Wiring = String;

    fn grant(_: &Scope) -> Result<Grant<Func, String>> {
        Ok(Grant::new(
            "Test.Greeting",
            GREETING.lock().unwrap().clone(),
        ))
    }

    async fn connect(greeting: String, _: &PlatformEnv) -> Result<Self> {
        Ok(Greeting(greeting))
    }
}

#[derive(Default)]
struct Inventory;

impl Declare for Inventory {
    type Resource = Widget;

    fn declare(self, _: &StackInfo) -> Widget {
        Widget::new("Inventory").size(2u32)
    }
}

#[derive(Bindings)]
struct Api {
    inventory: ReadWidget<Inventory>,
}

async fn handle(api: &Api, text: Text) -> String {
    format!("{}: {}", text.0, api.inventory.describe())
}

fn api() -> Func<Api, Text> {
    Func::new("Api").memory(128).handler(handle)
}

fn stack(cloud: &Cloud, state: &MemoryState) -> Stack {
    Stack::new("test")
        .provide(cloud.clone())
        .state(state.clone())
}

fn app(cloud: &Cloud, state: &MemoryState) -> spelter::App {
    stack(cloud, state).program(|cx| async move {
        let api = cx.add(api());
        Ok(outputs! { function: api.name, wiring: api.wiring, allowed: api.allowed })
    })
}

async fn run(app: &spelter::App, function: &str, wiring: &BTreeMap<String, Value>) -> Vec<String> {
    PLATFORM_ENV.with(|platform| platform.lock().unwrap().wiring = wiring.clone());
    REPLIES.with(|replies| replies.lock().unwrap().clear());
    app.serve(function).await.unwrap();
    REPLIES.with(|replies| replies.lock().unwrap().clone())
}

#[tokio::test]
async fn a_binding_declares_the_resource_orders_the_deploy_and_wires_the_function() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = app(&cloud, &state);

    let plan = app.plan(&options()).await.unwrap();
    let target = plan.change("Inventory").unwrap().target.as_ref().unwrap();
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 2 to create\n\n+ Inventory (Test.Widget)\n    target {target:?}\n    + size: 2\n    provider permissions unreported\n+ Api (Test.Func)\n    + memory: 128\n    provider permissions unreported\n    + may read Inventory\n      [\"read {target}\"]\n"
        )
    );

    let deployment = app.deploy(&options()).await.unwrap();
    let widget = cloud.names().remove(0);
    let wiring: BTreeMap<String, Value> = deployment.output("wiring").unwrap();
    assert_eq!(
        wiring,
        BTreeMap::from([("inventory".to_string(), json!(widget))])
    );
    let allowed: Vec<String> = deployment.output("allowed").unwrap();
    assert_eq!(allowed, [format!("read {widget}")]);
    assert!(app.plan(&options()).await.unwrap().is_noop());

    let document = app.document(&options()).await.unwrap().write();
    assert_eq!(
        document["resources"][1],
        json!({
            "id": "Api",
            "type": "Test.Func",
            "props": { "memory": 128 },
            "given": {
                "inventory": {
                    "capability": "Test.ReadWidget",
                    "may": "read",
                    "on": ["Inventory"],
                    "allow": [{ "$concat": ["read ", { "$ref": ["Inventory", "name"] }] }],
                    "wiring": { "$ref": ["Inventory", "name"] },
                },
            },
        })
    );
}

#[tokio::test]
async fn inside_the_function_the_same_type_is_built_with_working_clients() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = app(&cloud, &state);
    let deployment = app.deploy(&Options::default()).await.unwrap();
    let wiring: BTreeMap<String, Value> = deployment.output("wiring").unwrap();

    let replies = run(&app, "Api", &wiring).await;
    assert_eq!(
        replies,
        [format!(
            "ping: widget {}",
            wiring["inventory"].as_str().unwrap()
        )]
    );
    assert_eq!(
        cloud.names().len(),
        1,
        "running the function must not declare or deploy anything"
    );
}

#[tokio::test]
async fn a_function_started_without_its_wiring_says_what_is_missing() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = app(&cloud, &state);
    PLATFORM_ENV.with(|platform| platform.lock().unwrap().wiring.clear());
    let error = app.serve("Api").await.unwrap_err().to_string();
    assert_eq!(
        error,
        "nothing was wired for `inventory`; was this code deployed by the program that is running?"
    );
}

#[tokio::test]
async fn a_program_that_fails_when_a_function_starts_says_why_it_ran() {
    let app = Stack::new("test").program(|cx| async move {
        let motto = std::fs::read_to_string("motto-that-is-not-there.txt")?;
        cx.add(Widget::new("Sign").label(motto));
        cx.add(api());
        Ok(())
    });
    let error = app.serve("Api").await.unwrap_err().to_string();
    assert!(
        error.starts_with(
            "the stack program failed while the function \"Api\" was starting. The program also runs when a function starts, to find its handler, so its body should only declare: read files and call services inside handlers: "
        ),
        "{error}"
    );
    assert!(error.contains("No such file or directory"), "{error}");
}

#[tokio::test]
async fn work_at_the_settle_step_declares_after_the_program_and_reports_its_errors() {
    let program = |broken: bool| {
        Stack::new("test").program(move |cx| async move {
            let later = cx.clone();
            cx.on_settle(move || {
                if broken {
                    spelter::bail!("the sign has no label");
                }
                later.add(api());
                Ok(())
            });
            cx.add(Widget::new("Sign").label("open"));
            Ok(())
        })
    };
    let document = program(false).document(&options()).await.unwrap();
    assert!(document.resource("Api").is_some());
    assert!(document.resource("Inventory").is_some());

    let error = program(true)
        .document(&options())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(error, "the sign has no label");
    let error = program(true).serve("Api").await.unwrap_err().to_string();
    assert_eq!(error, "the sign has no label");
}

#[tokio::test]
async fn work_at_the_settle_step_that_keeps_asking_for_more_is_stopped() {
    fn again(cx: Scope) {
        let next = cx.clone();
        cx.on_settle(move || {
            again(next);
            Ok(())
        });
    }
    let program = Stack::new("test").program(|cx| async move {
        again(cx.clone());
        cx.add(Widget::new("Sign").label("open"));
        Ok(())
    });
    let error = program.document(&options()).await.unwrap_err().to_string();
    assert!(
        error.contains("keeps asking for more") && error.contains("tests/all/functions.rs"),
        "{error}"
    );
}

#[tokio::test]
async fn a_dangling_reference_is_reported_unless_work_that_would_declare_it_failed() {
    let program = |hook_fails: bool| {
        Stack::new("test").program(move |cx| async move {
            let _ = cx.reference::<Widget>("Missing");
            cx.add(Widget::new("bad/id"));
            if hook_fails {
                cx.on_settle(|| spelter::bail!("the missing widget could not be declared"));
            }
            Ok(())
        })
    };
    let error = program(false)
        .document(&options())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("\"bad/id\"") && error.contains("reference to \"Missing\""),
        "{error}"
    );
    let error = program(true)
        .document(&options())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("could not be declared") && !error.contains("reference to"),
        "{error}"
    );
}

#[tokio::test]
async fn serving_a_function_the_program_does_not_declare_is_an_error() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let error = app(&cloud, &state)
        .serve("Missing")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("does not declare a function named \"Missing\""),
        "{error}"
    );
}

struct Call<F>(String, PhantomData<fn() -> F>);

impl<F: Declare<Resource = Func<(), Text>> + Default + 'static> Bindings<Func> for Call<F> {
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Func, String>> {
        let function = cx.resolve::<F>();
        Ok(Grant::new("Test.Call", &function.name).may("call", &function))
    }

    async fn connect(name: String, _: &PlatformEnv) -> Result<Self> {
        Ok(Call(name, PhantomData))
    }
}

async fn echo(_: &(), text: Text) -> String {
    format!("echo {}", text.0)
}

async fn caller(call: &Call<Echo>, _: Text) -> String {
    format!("calls {}", call.0)
}

#[derive(Default)]
struct Echo;

impl Declare for Echo {
    type Resource = Func<(), Text>;

    fn declare(self, _: &StackInfo) -> Func<(), Text> {
        Func::new("Echo").handler(echo)
    }
}

#[tokio::test]
async fn a_function_the_program_only_names_is_deployed_and_can_start() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = stack(&cloud, &state).program(|cx| async move {
        cx.add(Func::new("Caller").handler(caller));
        Ok(())
    });
    let doc = app.document(&options()).await.unwrap();
    let ids: Vec<_> = doc.resources.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["Echo", "Caller"]);
    assert_eq!(
        doc.resource("Caller").unwrap().inputs.given[""].on,
        ["Echo"]
    );
    assert_eq!(run(&app, "Echo", &BTreeMap::new()).await, ["echo ping"]);
    let wiring = BTreeMap::from([(String::new(), json!("echo-name"))]);
    assert_eq!(run(&app, "Caller", &wiring).await, ["calls echo-name"]);
}

#[tokio::test]
async fn a_scope_can_bind_a_capability_to_an_existing_resource() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = stack(&cloud, &state).program(|cx| async move {
        let inventory = cx.add(Widget::new("Warehouse").size(8u32));
        let api = cx.bind::<Inventory>(&inventory).scope("backend").add(api());
        Ok(outputs! { inventory: inventory.name, wiring: api.wiring })
    });
    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(
        cloud.names().len(),
        1,
        "the function uses the supplied widget"
    );
    let inventory: String = deployment.output("inventory").unwrap();
    let wiring: BTreeMap<String, Value> = deployment.output("wiring").unwrap();
    assert_eq!(wiring["inventory"], json!(inventory));
}

#[tokio::test]
async fn tuples_and_nested_structs_of_bindings_compose() {
    #[derive(Bindings)]
    struct Storage {
        inventory: ReadWidget<Inventory>,
    }

    async fn handle(given: &(Storage, Greeting), text: Text) -> String {
        format!(
            "{}, {}: {}",
            given.1.0,
            text.0,
            given.0.inventory.describe()
        )
    }

    *GREETING.lock().unwrap() = "hi".to_string();
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = stack(&cloud, &state).program(|cx| async move {
        let function = cx.add(Func::new("Composed").handler(handle));
        Ok(outputs! { wiring: function.wiring })
    });
    let deployment = app.deploy(&options()).await.unwrap();
    let wiring: BTreeMap<String, Value> = deployment.output("wiring").unwrap();
    assert_eq!(wiring.keys().collect::<Vec<_>>(), ["0.inventory", "1"]);
    assert_eq!(wiring["1"], "hi");
    let replies = run(&app, "Composed", &wiring).await;
    assert_eq!(
        replies,
        [format!(
            "hi, ping: widget {}",
            wiring["0.inventory"].as_str().unwrap()
        )]
    );

    *GREETING.lock().unwrap() = "hello".to_string();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(
        plan.to_string(),
        "Plan: 1 to update\n\n• Inventory (Test.Widget)\n~ Composed (Test.Func)\n    ~ is given a different 1 (Test.Greeting)\n"
    );
}

trait Stock: Sized + 'static {
    fn describe(&self) -> String;
}

#[derive(Default)]
struct Shelf;

impl Declare for Shelf {
    type Resource = Widget;

    fn declare(self, _: &StackInfo) -> Widget {
        Widget::new("Shelf")
    }
}

#[derive(Default)]
struct Cellar;

impl Declare for Cellar {
    type Resource = Widget;

    fn declare(self, _: &StackInfo) -> Widget {
        Widget::new("Cellar")
    }
}

#[derive(Bindings)]
struct OnTheShelf {
    widget: ReadWidget<Shelf>,
}

impl Stock for OnTheShelf {
    fn describe(&self) -> String {
        format!("on the shelf, {}", self.widget.describe())
    }
}

#[derive(Bindings)]
struct InTheCellar {
    widget: ReadWidget<Cellar>,
}

impl Stock for InTheCellar {
    fn describe(&self) -> String {
        format!("in the cellar, {}", self.widget.describe())
    }
}

struct Motto(String);

impl Bindings<Func> for Motto {
    type Wiring = String;

    fn grant(_: &Scope) -> Result<Grant<Func, String>> {
        Ok(Grant::new("Test.Motto", "always open"))
    }

    async fn connect(motto: String, _: &PlatformEnv) -> Result<Self> {
        Ok(Motto(motto))
    }
}

#[derive(Bindings)]
struct Shop<S> {
    stock: S,
    motto: Motto,
}

async fn sell<S: Stock>(shop: &Shop<S>, text: Text) -> String {
    format!("{}: {}, {}", text.0, shop.stock.describe(), shop.motto.0)
}

fn shop<S>(cloud: &Cloud, state: &MemoryState) -> spelter::App
where
    S: Stock + Bindings<Func>,
{
    stack(cloud, state).program(|cx| async move {
        let shop = cx.add(Func::new("Shop").handler(sell::<S>));
        Ok(outputs! { wiring: shop.wiring, allowed: shop.allowed })
    })
}

#[tokio::test]
async fn a_service_carries_its_resources_and_swapping_it_swaps_them() {
    let cloud = Cloud::default();
    let state = MemoryState::new();

    let on_the_shelf = shop::<OnTheShelf>(&cloud, &state);
    let plan = on_the_shelf.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Shelf").unwrap().action, Action::Create);
    assert!(plan.change("Cellar").is_none());
    let deployment = on_the_shelf.deploy(&options()).await.unwrap();
    let wiring: BTreeMap<String, Value> = deployment.output("wiring").unwrap();
    assert_eq!(wiring.keys().collect::<Vec<_>>(), ["motto", "stock.widget"]);
    let shelf = wiring["stock.widget"].as_str().unwrap().to_string();
    assert_eq!(
        deployment.output::<Vec<String>>("allowed").unwrap(),
        [format!("read {shelf}")]
    );

    let in_the_cellar = shop::<InTheCellar>(&cloud, &state);
    let plan = in_the_cellar.plan(&options()).await.unwrap();
    let target = plan.change("Cellar").unwrap().target.as_ref().unwrap();
    assert_eq!(
        plan.to_string(),
        format!(
            "Plan: 1 to create, 1 to update, 1 to delete\n\n+ Cellar (Test.Widget)\n    target {target:?}\n    provider permissions unreported\n~ Shop (Test.Func)\n    provider permissions unreported\n    - may no longer read Shelf\n      [\"read {shelf}\"]\n    + may read Cellar\n      [\"read {target}\"]\n- Shelf (Test.Widget)\n    target {shelf:?}\n"
        )
    );
    let deployment = in_the_cellar.deploy(&options()).await.unwrap();
    let wiring: BTreeMap<String, Value> = deployment.output("wiring").unwrap();
    let cellar = wiring["stock.widget"].as_str().unwrap().to_string();
    assert_ne!(shelf, cellar);
    assert_eq!(
        cloud.names(),
        std::slice::from_ref(&cellar),
        "the shelf is gone"
    );
    assert_eq!(
        deployment.output::<Vec<String>>("allowed").unwrap(),
        [format!("read {cellar}")]
    );

    let replies = run(&in_the_cellar, "Shop", &wiring).await;
    assert_eq!(
        replies,
        [format!("ping: in the cellar, widget {cellar}, always open")]
    );
}

#[tokio::test]
async fn a_binding_cannot_use_a_handle_from_another_evaluation() {
    let saved = std::cell::RefCell::new(None);
    let app = Stack::new("test").program(move |cx| {
        let current = cx.add(Inventory);
        if let Some(previous) = saved.replace(Some(current)) {
            cx.bind::<Inventory>(&previous).add(api());
        }
        async { Ok(()) }
    });
    app.document(&options()).await.unwrap();
    let error = app.document(&options()).await.unwrap_err();
    assert!(error.to_string().contains("different stack evaluation"));
}

#[tokio::test]
async fn scoped_policies_cover_what_the_scope_adds_and_allow_explicit_overrides() {
    let app = Stack::new("test").program(|cx| async move {
        let local = cx
            .with_removal_policy(RemovalPolicy::Protect)
            .with_adoption(false)
            .scope("local");
        local.add(api().retain());
        local.add(Inventory);
        local.add(Widget::new("Inherited").protect_if(false));
        local.add(Widget::new("ShortLived").destroy().adopt());
        cx.add(Widget::new("Outside"));
        Ok(())
    });
    let doc = app.document(&options()).await.unwrap();
    let policy = |id| {
        let resource = doc.resource(id).unwrap();
        (
            resource.protect,
            resource.on_removal.retains(),
            resource.adopt,
        )
    };
    assert_eq!(policy("local/Inventory"), (true, false, Some(false)));
    assert_eq!(policy("local/Api"), (false, true, Some(false)));
    assert_eq!(
        doc.resource("local/Api").unwrap().inputs.given["inventory"].on,
        ["local/Inventory"]
    );
    assert_eq!(policy("local/Inherited"), (true, false, Some(false)));
    assert_eq!(policy("local/ShortLived"), (false, false, Some(true)));
    assert_eq!(policy("Outside"), (false, false, None));
}

#[tokio::test]
async fn a_type_no_scope_adds_lives_at_the_root_with_the_roots_policies() {
    let app = Stack::new("test").program(|cx| async move {
        cx.scope("local").add(api());
        Ok(())
    });
    let doc = app.document(&options()).await.unwrap();
    let ids: Vec<_> = doc.resources.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["Inventory", "local/Api"]);
    let inventory = doc.resource("Inventory").unwrap();
    assert_eq!(
        (inventory.protect, inventory.on_removal.retains()),
        (false, false)
    );
    assert_eq!(
        doc.resource("local/Api").unwrap().inputs.given["inventory"].on,
        ["Inventory"]
    );
}

#[tokio::test]
async fn a_type_cannot_fall_to_the_root_from_a_scope_with_settings_of_its_own() {
    type Settle = fn(&Scope) -> Scope;
    let cases: [(Settle, &str); 5] = [
        (
            |cx| cx.with_removal_policy(RemovalPolicy::Protect),
            "the removal policy Protect",
        ),
        (
            |cx| cx.with_removal_policy(RemovalPolicy::Retain),
            "the removal policy Retain",
        ),
        (|cx| cx.with_adoption(true), "adoption"),
        (
            |cx| cx.with_provider::<common::Cloud>("west"),
            "the provider configuration \"west\"",
        ),
        (|cx| cx.local(), "local mode"),
    ];
    for (settle, setting) in cases {
        let app = Stack::new("test").program(move |cx| async move {
            settle(&cx).scope("team").add(api());
            Ok(())
        });
        let error = app.document(&options()).await.unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "all::functions::Inventory is named in scope \"team\", which has {setting}, but no scope on the way to the root adds it, so it would be declared at the root of the stack without it. Add the type in the scope that should own it, as in `.add(Inventory)`"
            )
        );

        let app = Stack::new("test").program(move |cx| async move {
            let team = settle(&cx).scope("team");
            team.add(Inventory);
            team.add(api());
            Ok(())
        });
        app.document(&options()).await.unwrap();
    }

    let app = Stack::new("test").program(|cx| async move {
        cx.with_removal_policy(RemovalPolicy::Retain).add(api());
        Ok(())
    });
    let error = app.document(&options()).await.unwrap_err().to_string();
    assert!(
        error.starts_with("all::functions::Inventory is named in a scope at the root of the stack, which has the removal policy Retain"),
        "{error}"
    );
}

#[tokio::test]
async fn a_handle_named_by_type_shows_the_type_and_settles_its_outputs() {
    let app = Stack::new("test").program(|cx| async move {
        let inventory = cx.scope("team").resolve::<Inventory>();
        assert_eq!(
            format!("{inventory:?}"),
            "Test.Widget(named by all::functions::Inventory)"
        );
        cx.scope("team")
            .add(Widget::new("Copy").label(interpolate!("copy of {}", inventory.name)));
        let added = cx.add(Inventory);
        assert_eq!(format!("{added:?}"), "Test.Widget(Inventory)");
        Ok(outputs! { inventory: inventory.name })
    });
    let doc = app.document(&options()).await.unwrap().write();
    let copy = &doc["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "team/Copy")
        .unwrap()["props"]["label"];
    assert_eq!(
        copy,
        &json!({ "$concat": ["copy of ", { "$ref": ["Inventory", "name"] }] })
    );
    assert_eq!(
        doc["outputs"]["inventory"],
        json!({ "$ref": ["Inventory", "name"] })
    );
}

#[tokio::test]
async fn a_type_cannot_fall_to_the_root_beside_a_same_named_resource_elsewhere() {
    let refused = |program: fn(Scope)| async move {
        Stack::new("test")
            .program(move |cx| async move {
                program(cx);
                Ok(())
            })
            .document(&options())
            .await
            .unwrap_err()
            .to_string()
    };

    let error = refused(|cx| {
        let team = cx.scope("team");
        team.scope("api").add(Inventory);
        team.add(api());
    })
    .await;
    assert_eq!(
        error,
        "all::functions::Inventory is named in scope \"team\", but no scope on the way to the root adds it, so it would be declared at the root of the stack as \"Inventory\", apart from the Test.Widget \"team/api/Inventory\" added in another scope. Add the type in the scope that should own it, as in `.add(Inventory)`, at or above scope \"team\", rather than a resource of the same name"
    );

    let error = refused(|cx| {
        let team = cx.scope("team");
        team.add(Widget::new("Inventory").size(2u32));
        team.add(api());
    })
    .await;
    assert!(
        error.contains("apart from the Test.Widget \"team/Inventory\""),
        "{error}"
    );

    let error = refused(|cx| {
        cx.scope("left").add(Inventory);
        cx.scope("right").add(api());
    })
    .await;
    assert!(
        error.contains("apart from the Test.Widget \"left/Inventory\""),
        "{error}"
    );

    for program in [
        (|cx: Scope| {
            cx.scope("team").add(Func::new("Inventory").handler(echo));
            cx.scope("team").add(api());
        }) as fn(Scope),
        |cx| {
            cx.add(Widget::new("Inventory").size(2u32));
            cx.scope("team").add(api());
        },
    ] {
        Stack::new("test")
            .program(move |cx| async move {
                program(cx);
                Ok(())
            })
            .document(&options())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_declared_type_lives_where_it_is_added_whatever_the_order() {
    for root_first in [true, false] {
        let app = Stack::new("test").program(move |cx| async move {
            if root_first {
                cx.add(Inventory);
            }
            cx.scope("api").add(api());
            cx.scope("admin").add(Func::new("Admin").handler(handle));
            if !root_first {
                cx.add(Inventory);
            }
            Ok(())
        });
        let doc = app.document(&options()).await.unwrap();
        let mut ids: Vec<_> = doc.resources.iter().map(|r| r.id.as_str()).collect();
        ids.sort();
        assert_eq!(
            ids,
            ["Inventory", "admin/Admin", "api/Api"],
            "root first: {root_first}"
        );
        for function in ["api/Api", "admin/Admin"] {
            let function = doc.resource(function).unwrap();
            assert_eq!(function.inputs.given["inventory"].on, ["Inventory"]);
            assert_eq!(
                function.upstream().into_iter().collect::<Vec<_>>(),
                ["Inventory"]
            );
        }
    }
}

#[tokio::test]
async fn the_nearest_scope_that_adds_a_type_supplies_it() {
    for add_last in [false, true] {
        let app = Stack::new("test").program(move |cx| async move {
            let team = cx.scope("team");
            if !add_last {
                team.add(Inventory);
            }
            team.scope("api").add(api());
            cx.scope("other").add(api());
            cx.add(Inventory);
            if add_last {
                team.add(Inventory);
            }
            Ok(())
        });
        let doc = app.document(&options()).await.unwrap();
        let on = |id| {
            doc.resource(id).unwrap().inputs.given["inventory"]
                .on
                .clone()
        };
        assert_eq!(on("team/api/Api"), ["team/Inventory"]);
        assert_eq!(on("other/Api"), ["Inventory"]);
        assert_eq!(doc.resources.len(), 4);
    }
}

#[tokio::test]
async fn a_scope_that_adds_a_type_twice_under_different_ids_is_refused() {
    #[derive(Default)]
    struct Spare(&'static str);
    impl Declare for Spare {
        type Resource = Widget;
        fn declare(self, _: &StackInfo) -> Widget {
            Widget::new(if self.0.is_empty() { "Spare" } else { self.0 })
        }
    }
    #[derive(Bindings)]
    struct Uses {
        spare: ReadWidget<Spare>,
    }
    async fn serve(uses: &Uses, text: Text) -> String {
        format!("{}: {}", text.0, uses.spare.describe())
    }
    let app = Stack::new("test").program(|cx| async move {
        cx.add(Spare("Left"));
        cx.add(Spare("Right"));
        cx.add(Func::new("User").handler(serve));
        Ok(())
    });
    let error = app.document(&options()).await.unwrap_err().to_string();
    assert!(
        error.contains("added more than once in the root of the stack, as \"Left\" and \"Right\""),
        "{error}"
    );
}

struct Peer<const LEFT: bool>(String);

async fn peer<const LEFT: bool>(peer: &Peer<LEFT>, _: Text) -> String {
    peer.0.clone()
}

impl<const LEFT: bool> Bindings<Func> for Peer<LEFT> {
    type Wiring = String;
    fn grant(cx: &Scope) -> Result<Grant<Func, String>> {
        let peer = cx.reference::<Func<(), Text>>(if LEFT { "Right" } else { "Left" });
        Ok(Grant::new("Test.Peer", &peer.name).may("call", &peer))
    }
    async fn connect(name: String, _: &PlatformEnv) -> Result<Self> {
        Ok(Self(name))
    }
}

#[tokio::test]
async fn functions_can_bind_each_other_by_stable_name() {
    let app = Stack::new("peers")
        .state(MemoryState::new())
        .program(|cx| async move {
            let left = cx.add(Func::new("Left").handler(peer::<true>));
            let right = cx.add(Func::new("Right").handler(peer::<false>));
            Ok(outputs! {left:left.name,right:right.name})
        });
    let deployed = app.deploy(&options()).await.unwrap();
    for (id, other) in [("Left", "right"), ("Right", "left")] {
        let other_name = deployed.output::<String>(other).unwrap();
        assert_eq!(
            deployed.resources[id]["wiring"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap(),
            &json!(other_name)
        );
    }
    assert!(app.plan(&options()).await.unwrap().is_noop());
}

#[tokio::test]
async fn malformed_grant_groups_cannot_drop_or_shadow_a_binding() {
    struct Duplicate;
    impl Bindings<Func> for Duplicate {
        type Wiring = spelter::Group;
        fn grant(cx: &Scope) -> Result<Grant<Func, Self::Wiring>> {
            Ok(Grant::group()
                .field("client", Greeting::grant(cx)?)
                .field("client", ReadWidget::<Inventory>::grant(cx)?))
        }
        async fn connect(_: Self::Wiring, _: &PlatformEnv) -> Result<Self> {
            unreachable!()
        }
    }

    let app = Stack::new("claims").program(|cx| async move {
        Given::of::<Func, Duplicate>(&cx)?;
        Ok(())
    });
    let err = app.document(&options()).await.unwrap_err();
    assert!(err.to_string().contains("client"), "{err}");

    struct Reserved;
    impl Bindings<Func> for Reserved {
        type Wiring = spelter::Group;
        fn grant(cx: &Scope) -> Result<Grant<Func, Self::Wiring>> {
            Ok(Grant::group().field("@event", Greeting::grant(cx)?))
        }
        async fn connect(_: Self::Wiring, _: &PlatformEnv) -> Result<Self> {
            unreachable!()
        }
    }
    let app = Stack::new("claims").program(|cx| async move {
        Given::of::<Func, Reserved>(&cx)?;
        Ok(())
    });
    assert_eq!(
        app.document(&options()).await.unwrap_err().to_string(),
        "binding field \"@event\" starts with \"@\", which is kept for what a host gives its code beside the handler's bindings, such as the grant of the event that starts it. Name the field without it"
    );
    let app = Stack::new("claims").program(|cx| async move {
        Given::of::<Func, Greeting>(&cx)?.nest("@event")?;
        Ok(())
    });
    app.document(&options()).await.unwrap();

    for fields in [vec!["", "client"], vec!["a", "a.b"], vec!["a..b"]] {
        let map = fields
            .iter()
            .map(|name| (name.to_string(), Data::from("a")))
            .collect();
        assert!(
            spelter::connect::<Func, Greeting>(map, &PlatformEnv::default())
                .await
                .is_err()
        );
        let given = fields
            .into_iter()
            .map(|name| (name, json!({"capability":"test"})))
            .collect::<BTreeMap<_, _>>();
        let mut doc = spelter::Document::empty("claims", "test").write();
        doc["resources"] = json!([{"id":"App","type":"Test.Func","given":given}]);
        let error = spelter::Document::read(&doc).unwrap_err();
        assert!(error.to_string().contains("binding"), "{error}");
    }
}

#[tokio::test]
async fn providers_cannot_attach_same_named_targets_from_a_different_evaluation() {
    let saved = std::cell::RefCell::new(None);
    let app = Stack::new("test").program(move |cx| {
        let previous = saved.replace(Some(cx.add(Inventory)));
        async move {
            if let Some(previous) = previous {
                let mut given = Given::of::<Func, Greeting>(&cx)?;
                given.target("", &previous)?;
            }
            Ok(())
        }
    });
    app.document(&options()).await.unwrap();
    let err = app.document(&options()).await.unwrap_err();
    assert!(
        err.to_string().contains("different stack evaluation"),
        "{err}"
    );
}

#[tokio::test]
async fn a_resource_declares_its_companions_in_the_scope_it_is_added_to() {
    async fn tick(api: &Api, _: Tick) -> String {
        api.inventory.describe()
    }

    let app = Stack::new("test").program(|cx| async move {
        let team = cx.with_removal_policy(RemovalPolicy::Retain).scope("team");
        team.add(Inventory);
        team.add(Func::new("Clock").handler(tick));
        Ok(())
    });
    let doc = app.document(&options()).await.unwrap();
    let ids: Vec<_> = doc.resources.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["team/Inventory", "team/Clock", "team/ClockTimer"]);
    let timer = doc.resource("team/ClockTimer").unwrap();
    assert!(
        timer.on_removal.retains(),
        "the companion has the policies its function took from the scope"
    );
    assert_eq!(
        timer.upstream().into_iter().collect::<Vec<_>>(),
        ["team/Clock"]
    );
    assert_eq!(
        doc.write()["resources"][2]["props"]["label"],
        json!({ "$concat": ["ticks ", { "$ref": ["team/Clock", "name"] }] })
    );

    let twice = Stack::new("test").program(|cx| async move {
        cx.add(api());
        cx.add(Func::new("Clock").handler(tick));
        cx.add(Func::new("Clock").handler(tick));
        Ok(())
    });
    let doc = twice.document(&options()).await.unwrap();
    let ids: Vec<_> = doc.resources.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["Inventory", "Api", "Clock", "ClockTimer"]);
}

async fn tick(_: &(), _: Tick) -> String {
    "tock".into()
}

#[tokio::test]
async fn a_companion_deploys_after_what_it_goes_with_and_leaves_with_it() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let clock = stack(&cloud, &state).program(|cx| async move {
        cx.add(Func::new("Clock").handler(tick));
        Ok(())
    });
    clock.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 1, "the timer is the only widget");
    assert!(clock.plan(&options()).await.unwrap().is_noop());
    let gone = stack(&cloud, &state).program(|_| async move { Ok(()) });
    let plan = gone.plan(&options()).await.unwrap();
    assert_eq!(plan.change("ClockTimer").unwrap().action, Action::Delete);
    gone.deploy(&options()).await.unwrap();
    assert!(cloud.names().is_empty());
}

struct Stubborn;

impl Event for Stubborn {
    fn companions<B: Bindings<Func>>(cx: &Scope, function: &Handle<Func<B, Self>>) {
        let id = function.id().rsplit('/').next().unwrap_or_default();
        cx.add(Widget::new(format!("{id}Timer")).destroy());
    }

    fn deliver() -> Self {
        Stubborn
    }
}

struct Lasting;

impl Event for Lasting {
    fn companions<B: Bindings<Func>>(cx: &Scope, function: &Handle<Func<B, Self>>) {
        let id = function.id().rsplit('/').next().unwrap_or_default();
        cx.add(Widget::new(format!("{id}Timer")).retain());
    }

    fn deliver() -> Self {
        Lasting
    }
}

struct Stray;

impl Event for Stray {
    fn companions<B: Bindings<Func>>(cx: &Scope, _: &Handle<Func<B, Self>>) {
        cx.add(Widget::new("Timer"));
    }

    fn deliver() -> Self {
        Stray
    }
}

#[tokio::test]
async fn a_companion_follows_the_resource_it_goes_with() {
    let app = Stack::new("test").program(|cx| async move {
        cx.add(Func::new("Kept").handler(tick).retain());
        cx.add(Func::new("Guarded").handler(tick).protect());
        cx.add(Func::new("Taken").handler(tick).adopt());
        cx.add(Func::new("Nearby").handler(tick).local());
        cx.local()
            .scope("dev")
            .add(Func::new("Remote").handler(tick).remote());
        cx.with_removal_policy(RemovalPolicy::Retain)
            .with_adoption(false)
            .scope("team")
            .add(
                Func::new("Clock")
                    .handler(tick)
                    .renamed_from("/legacy/Clock")
                    .renamed_from("Watch"),
            );
        Ok(())
    });
    let doc = app.document(&options()).await.unwrap();
    let timer = |id: &str| doc.resource(&format!("{id}Timer")).unwrap();
    assert!(timer("Kept").on_removal.retains());
    assert!(timer("Guarded").protect);
    assert_eq!(timer("Taken").adopt, Some(true));
    assert!(timer("Nearby").provider.local);
    assert!(!timer("dev/Remote").provider.local);
    let clock = timer("team/Clock");
    assert_eq!(
        (clock.on_removal.retains(), clock.adopt),
        (true, Some(false))
    );
    assert_eq!(clock.former, ["legacy/ClockTimer", "team/WatchTimer"]);
    for id in [
        "Kept",
        "Guarded",
        "Taken",
        "Nearby",
        "dev/Remote",
        "team/Clock",
    ] {
        let function = doc.resource(id).unwrap();
        let timer = timer(id);
        assert_eq!(
            (
                function.on_removal.retains(),
                function.protect,
                function.adopt
            ),
            (timer.on_removal.retains(), timer.protect, timer.adopt),
            "{id}"
        );
        assert_eq!(function.provider, timer.provider, "{id}");
    }
}

#[tokio::test]
async fn a_retained_resource_keeps_its_companions_when_it_is_removed() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let clock = stack(&cloud, &state).program(|cx| async move {
        cx.add(Func::new("Clock").handler(tick).retain());
        Ok(())
    });
    clock.deploy(&options()).await.unwrap();
    let timer = cloud.names();
    assert_eq!(timer.len(), 1);
    let gone = stack(&cloud, &state).program(|_| async move { Ok(()) });
    let plan = gone.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Clock").unwrap().action, Action::Forget);
    assert_eq!(plan.change("ClockTimer").unwrap().action, Action::Forget);
    gone.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names(), timer, "the timer is still there");
}

#[tokio::test]
async fn renaming_a_resource_renames_its_companions() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let clock = stack(&cloud, &state).program(|cx| async move {
        cx.add(Func::new("Clock").handler(tick));
        Ok(())
    });
    clock.deploy(&options()).await.unwrap();
    let timer = cloud.names();
    let watch = stack(&cloud, &state).program(|cx| async move {
        cx.add(Func::new("Watch").handler(tick).renamed_from("Clock"));
        Ok(())
    });
    let plan = watch.plan(&options()).await.unwrap();
    let renamed = |id: &str| plan.change(id).unwrap().renamed_from.clone();
    assert_eq!(renamed("Watch").as_deref(), Some("Clock"), "{plan}");
    assert_eq!(
        renamed("WatchTimer").as_deref(),
        Some("ClockTimer"),
        "{plan}"
    );
    for change in &plan.changes {
        assert!(
            !matches!(
                change.action,
                Action::Create | Action::Delete | Action::Replace
            ),
            "{plan}"
        );
    }
    watch.deploy(&options()).await.unwrap();
    assert!(watch.plan(&options()).await.unwrap().is_noop());
    assert_eq!(cloud.names(), timer, "the same timer");
}

#[tokio::test]
async fn a_companion_may_stay_when_the_resource_it_goes_with_is_destroyed() {
    async fn lasting(_: &(), _: Lasting) -> String {
        "tock".into()
    }
    let app = Stack::new("test").program(|cx| async move {
        cx.add(Func::new("Clock").handler(lasting));
        cx.add(Func::new("Gone").handler(lasting).destroy());
        cx.add(Func::new("Kept").handler(lasting).retain());
        cx.add(Func::new("Guarded").handler(lasting).protect());
        Ok(())
    });
    let document = app.document(&options()).await.unwrap();
    let find = |id: &str| document.resources.iter().find(|r| r.id == id).unwrap();
    for id in ["Clock", "Gone", "Kept"] {
        let timer = find(&format!("{id}Timer"));
        assert_eq!(timer.on_removal, spelter::OnRemoval::Retain, "{id}");
        assert!(!timer.protect, "{id}");
    }
    assert_eq!(find("Gone").on_removal, spelter::OnRemoval::Destroy);
    assert!(find("GuardedTimer").protect);
    let dev = app.dev_document("dev").await.unwrap();
    let timers = dev.resources.iter().filter(|r| r.id.ends_with("Timer"));
    let kept = timers.filter(|r| r.on_removal == spelter::OnRemoval::Retain);
    assert_eq!(kept.count(), 4);
}

#[tokio::test]
async fn a_companion_cannot_choose_its_own_policies_or_a_name_of_its_own() {
    async fn stubborn(_: &(), _: Stubborn) -> String {
        "tock".into()
    }
    async fn stray(_: &(), _: Stray) -> String {
        "tock".into()
    }

    let app = Stack::new("test").program(|cx| async move {
        cx.add(Func::new("Clock").handler(stubborn).retain());
        cx.add(Func::new("Lost").handler(stray));
        Ok(())
    });
    let error = app.document(&options()).await.unwrap_err().to_string();
    assert!(
        error.contains(
            "Test.Widget \"ClockTimer\": a companion follows \"Clock\", the resource it goes with, and cannot choose its own removal policy"
        ),
        "{error}"
    );
    assert!(
        error.contains(
            "Test.Widget \"Timer\": a companion's ID begins with the ID of the resource it goes with, \"Lost\""
        ),
        "{error}"
    );

    let app = Stack::new("test").program(|cx| async move {
        cx.add(Func::new("Clock").handler(stubborn));
        Ok(())
    });
    app.document(&options()).await.unwrap();
}

#[derive(Default)]
struct Pantry;

impl Declare for Pantry {
    type Resource = Widget;

    fn declare(self, _: &StackInfo) -> Widget {
        Widget::new("Pantry").size(3u32)
    }
}

spelter::declare! {
    Labelled: Widget = |cx: &Scope| Widget::new("Labelled").label(cx.resolve::<Pantry>().name.clone());
}

#[tokio::test]
async fn a_declaration_names_another_declared_resource_and_both_settle_in_one_round() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = stack(&cloud, &state).program(|cx| async move {
        cx.add(Labelled);
        Ok(())
    });
    let document = app.document(&options()).await.unwrap().write();
    let resources = document["resources"].as_array().unwrap();
    let ids: Vec<&Value> = resources.iter().map(|r| &r["id"]).collect();
    assert_eq!(ids, [&json!("Pantry"), &json!("Labelled")]);
    assert_eq!(
        resources[1]["props"]["label"],
        json!({"$ref": ["Pantry", "name"]})
    );
    app.deploy(&options()).await.unwrap();
    let names = cloud.names();
    let shelf = names.iter().find(|n| n.contains("Pantry")).unwrap();
    let labelled = names.iter().find(|n| n.contains("Labelled")).unwrap();
    assert_eq!(&cloud.get(labelled).unwrap().label, shelf);
    assert!(app.plan(&options()).await.unwrap().is_noop());
}

#[derive(Bindings)]
struct Kiosk {
    labelled: ReadWidget<Labelled>,
}

async fn kiosk(kiosk: &Kiosk, text: Text) -> String {
    format!("{}: {}", text.0, kiosk.labelled.describe())
}

#[tokio::test]
async fn inside_the_function_a_declaration_that_names_another_settles_the_same_way() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = stack(&cloud, &state).program(|cx| async move {
        let kiosk = cx.add(Func::new("Kiosk").handler(kiosk));
        Ok(outputs! { wiring: kiosk.wiring })
    });
    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 2);
    let wiring: BTreeMap<String, Value> = deployment.output("wiring").unwrap();
    let replies = run(&app, "Kiosk", &wiring).await;
    assert_eq!(
        replies,
        [format!(
            "ping: widget {}",
            wiring["labelled"].as_str().unwrap()
        )]
    );
    assert_eq!(cloud.names().len(), 2);
}

spelter::declare! {
    Hen: Widget = |cx: &Scope| Widget::new("Hen").label(cx.resolve::<Egg>().name.clone());
    Egg: Widget = |cx: &Scope| Widget::new("Egg").label(cx.resolve::<Hen>().name.clone());
}

#[tokio::test]
async fn declarations_that_name_each_other_are_refused_by_name() {
    let app = Stack::new("test").program(|cx| async move {
        cx.add(Hen);
        Ok(())
    });
    let document = app.document(&options()).await.unwrap().write();
    assert_eq!(document["resources"].as_array().unwrap().len(), 2);
    let error = app.plan(&options()).await.unwrap_err().to_string();
    assert!(
        error.contains("Egg needs Hen.name, Hen needs Egg.name"),
        "{error}"
    );
}

static RACK_MOVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[derive(Default)]
struct Rack;

impl Declare for Rack {
    type Resource = Widget;

    fn declare(self, _: &StackInfo) -> Widget {
        if RACK_MOVED.load(std::sync::atomic::Ordering::SeqCst) {
            Widget::new("Rack").renamed_from("OldRack").size(1u32)
        } else {
            Widget::new("OldRack").size(1u32)
        }
    }
}

spelter::declare! {
    Tagged: Widget = |cx: &Scope| Widget::new("Tagged").label(cx.resolve::<Rack>().name.clone());
}

#[tokio::test]
async fn a_parents_rename_follows_through_to_the_reference_that_names_it() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let app = || {
        stack(&cloud, &state).program(|cx| async move {
            cx.add(Tagged);
            Ok(())
        })
    };
    app().deploy(&options()).await.unwrap();
    RACK_MOVED.store(true, std::sync::atomic::Ordering::SeqCst);
    let document = app().document(&options()).await.unwrap().write();
    assert_eq!(
        document["resources"][1]["props"]["label"],
        json!({"$ref": ["Rack", "name"]})
    );
    let plan = app().plan(&options()).await.unwrap();
    let rack = plan.change("Rack").unwrap();
    assert_eq!(
        (rack.action, rack.renamed_from.as_deref()),
        (Action::Update, Some("OldRack"))
    );
    assert_eq!(
        plan.change("Tagged").unwrap().action,
        Action::Noop,
        "{plan}"
    );
    app().deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 2);
}

#[tokio::test]
async fn a_parent_settled_through_a_declaration_comes_from_the_line_that_added_it() {
    let cloud = Cloud::default();
    let app = stack(&cloud, &MemoryState::new()).program(|cx| async move {
        cx.add(Labelled);
        Ok(())
    });
    let (_, saved) = app.save_plan(&options()).await.unwrap();
    let saved = serde_json::to_value(&saved).unwrap();
    for id in ["Pantry", "Labelled"] {
        let file = saved["review"]["sources"][id][0]["file"]
            .as_str()
            .unwrap_or_default();
        assert!(file.ends_with("tests/all/functions.rs"), "{id}: {file}");
    }
}

spelter::declare! {
    HookOuter: Widget = |cx: &Scope| {
        cx.add(Widget::new("Loose"));
        Widget::new("HookOuter")
    };
}

struct Assembling;

impl Event for Assembling {
    fn companions<B: Bindings<Func>>(cx: &Scope, _: &Handle<Func<B, Self>>) {
        cx.add(HookOuter);
    }

    fn deliver() -> Self {
        Assembling
    }
}

async fn assemble(_: &(), _: Assembling) -> String {
    "built".into()
}

#[tokio::test]
async fn what_a_declaration_adds_while_building_a_companion_is_not_a_companion() {
    let app = Stack::new("test").program(|cx| async move {
        cx.add(Func::new("Hook").handler(assemble).retain());
        Ok(())
    });
    let doc = app.document(&options()).await.unwrap();
    assert!(doc.resource("HookOuter").unwrap().on_removal.retains());
    assert!(!doc.resource("Loose").unwrap().on_removal.retains());
}
