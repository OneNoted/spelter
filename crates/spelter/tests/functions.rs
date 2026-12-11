//! Functions and bindings: one type says what a function is given. It is
//! read at plan time and built inside the deployed process.

mod common;

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use common::{Cloud, Widget, options};
use serde::{Deserialize, Serialize};
use spelter::prelude::*;
use spelter::{
    Action, Attach, Captured, Connect, Declaration, Delete, Has, Hooks, Host, LocalBoxFuture,
    MemoryState, Options, Provider, Reconcile, binding_key, connect_bindings, plan_bindings,
};

type PlanFn = Arc<dyn Fn() -> Result<Vec<Captured>> + Send + Sync>;
type RunFn = Arc<dyn Fn() -> LocalBoxFuture<Result<()>> + Send + Sync>;

/// The code a `Func` carries, with the types of its bindings erased.
#[derive(Clone, Default)]
struct Code {
    plan: Option<PlanFn>,
    run: Option<RunFn>,
}

impl std::fmt::Debug for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.run.is_some() {
            "Code(..)"
        } else {
            "Code(none)"
        })
    }
}

/// What a binding may attach to a `Func`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct FuncBinding {
    env: BTreeMap<String, Input<String>>,
}

#[spelter::attrs]
struct FuncAttrs {
    name: String,
    /// The environment the function was deployed with.
    env: BTreeMap<String, String>,
}

/// A pretend function: text in, text out.
#[spelter::resource("Test.Func", attrs = FuncAttrs, provider = Cloud, binding = FuncBinding, hooks = Func::hooks)]
struct Func {
    memory: Option<u32>,
    #[prop(skip)]
    code: Code,
}

thread_local! {
    /// The environment the pretend platform hands a running function.
    static PLATFORM_ENV: Mutex<BTreeMap<String, String>> = const { Mutex::new(BTreeMap::new()) };
    /// What the function answered when the pretend platform invoked it.
    static REPLIES: Mutex<Vec<String>> = const { Mutex::new(Vec::new()) };
}

impl Host for Func {
    type Env = BTreeMap<String, String>;
}

impl Func {
    /// Give the function a handler. `B` is everything the handler is given.
    fn serve<B>(self, handler: fn(&B, &str) -> String) -> Served<B> {
        Served {
            func: self,
            handler,
        }
    }

    fn hooks(&self) -> Hooks {
        let plan = self.code.plan.clone();
        let run = self.code.run.clone();
        Hooks {
            plan: plan.map(|plan| -> spelter::PlanHook {
                Box::new(move || Box::pin(async move { plan() }))
            }),
            runtime: run.map(|run| -> spelter::RuntimeHook { Box::new(move || run()) }),
        }
    }
}

/// A function with its handler: the only form that can be declared.
struct Served<B> {
    func: Func,
    handler: fn(&B, &str) -> String,
}

impl<B, P> Declaration<P> for Served<B>
where
    B: Bindings<Func, P>,
    P: Has<Cloud> + Send + Sync + 'static,
{
    type Resource = Func;

    fn provider(providers: &P) -> Cloud {
        providers.get().clone()
    }

    fn into_resource(self, cx: &Scope<P>) -> Func {
        let (at_plan, at_runtime) = (cx.clone(), cx.clone());
        let handler = self.handler;
        let mut func = self.func;
        func.code = Code {
            plan: Some(Arc::new(move || plan_bindings::<Func, P, B>(&at_plan))),
            run: Some(Arc::new(move || {
                let scope = at_runtime.clone();
                Box::pin(async move {
                    let env = PLATFORM_ENV.with(|env| env.lock().unwrap().clone());
                    let given: B = connect_bindings::<Func, P, B>(&scope, &env).await?;
                    // The pretend platform invokes the function once.
                    REPLIES.with(|replies| replies.lock().unwrap().push(handler(&given, "ping")));
                    Ok(())
                })
            })),
        };
        func
    }
}

impl Provider<Func> for Cloud {
    async fn reconcile(&self, request: Reconcile<'_, Func>) -> Result<FuncAttrs> {
        let mut env = BTreeMap::new();
        for binding in request.bindings {
            for (key, value) in &binding.env {
                env.insert(key.clone(), (**value).clone());
            }
        }
        Ok(FuncAttrs {
            name: request.cx.physical_name(),
            env,
        })
    }

    async fn delete(&self, _: Delete<'_, Func>) -> Result<()> {
        Ok(())
    }
}

/// The capability to read one widget: the one the type `D` declares. Its
/// client can do nothing else.
struct ReadWidget<D> {
    name: String,
    widget: PhantomData<fn() -> D>,
}

impl<D> ReadWidget<D> {
    fn describe(&self) -> String {
        format!("widget {}", self.name)
    }
}

impl<D, P> Bindings<Func, P> for ReadWidget<D>
where
    D: Declare<Resource = Widget>,
    P: Has<Cloud>,
{
    fn attach(cx: &Attach<'_, Func, P>) -> Result<()> {
        let widget = cx.declare::<D>();
        let variable = format!("{}_NAME", binding_key(widget.fqn()));
        cx.attach(FuncBinding {
            env: BTreeMap::from([(variable, Input::from(&widget.name))]),
        });
        Ok(())
    }

    async fn connect(cx: &Connect<'_, Func>) -> Result<Self> {
        let variable = format!("{}_NAME", binding_key(&cx.id_of::<D>()));
        let name = cx
            .env()
            .get(&variable)
            .cloned()
            .ok_or_else(|| spelter::Error::msg(format!("{variable} is not set")))?;
        Ok(ReadWidget {
            name,
            widget: PhantomData,
        })
    }
}

static GREETING: Mutex<String> = Mutex::new(String::new());

/// Sets `GREETING` in the function's environment to a value the test
/// controls.
struct Greeting;

impl<P> Bindings<Func, P> for Greeting {
    fn attach(cx: &Attach<'_, Func, P>) -> Result<()> {
        let greeting = GREETING.lock().unwrap().clone();
        cx.attach(FuncBinding {
            env: BTreeMap::from([("GREETING".to_string(), Input::from(greeting))]),
        });
        Ok(())
    }

    async fn connect(_: &Connect<'_, Func>) -> Result<Self> {
        Ok(Greeting)
    }
}

declare! {
    /// What the API reads from.
    Inventory: Widget = Widget::new("Inventory").size(2u32);
}

/// Everything the API is given.
#[derive(Bindings)]
struct Api {
    inventory: ReadWidget<Inventory>,
}

fn handle(api: &Api, request: &str) -> String {
    format!("{request}: {}", api.inventory.describe())
}

fn api() -> Served<Api> {
    Func::new("Api").serve(handle)
}

fn app(cloud: &Cloud, state: &Arc<MemoryState>) -> spelter::App<Cloud> {
    Stack::new("test")
        .providers(cloud.clone())
        .state(state.clone())
        .program(|cx| async move {
            let api = cx.add(api());
            Ok(outputs! { function: api.name, env: api.env })
        })
}

#[tokio::test]
async fn a_binding_declares_the_resource_orders_the_deploy_and_configures_the_function() {
    let cloud = Cloud::default();
    let state = Arc::new(MemoryState::new());
    let app = app(&cloud, &state);

    // The program never mentions Inventory. The type of what the function
    // is given names it, and that is enough to deploy it.
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Inventory").unwrap().action, Action::Create);
    assert_eq!(plan.change("Api").unwrap().action, Action::Create);

    let deployment = app.deploy(&options()).await.unwrap();
    let widget_name = cloud.names().remove(0);
    let env: BTreeMap<String, String> = deployment.output("env").unwrap();
    assert_eq!(
        env,
        BTreeMap::from([("INVENTORY_NAME".to_string(), widget_name)])
    );
    assert!(app.plan(&options()).await.unwrap().is_noop());
}

#[tokio::test]
async fn inside_the_function_the_same_type_is_built_with_working_clients() {
    let cloud = Cloud::default();
    let state = Arc::new(MemoryState::new());
    let app = app(&cloud, &state);
    let deployment = app.deploy(&Options::default()).await.unwrap();
    let env: BTreeMap<String, String> = deployment.output("env").unwrap();

    // Become the deployed function: same program, runtime phase, with the
    // environment the deploy produced.
    PLATFORM_ENV.with(|platform| *platform.lock().unwrap() = env.clone());
    app.serve("Api").await.unwrap();

    let replies = REPLIES.with(|replies| replies.lock().unwrap().clone());
    assert_eq!(replies, [format!("ping: widget {}", env["INVENTORY_NAME"])]);
    assert_eq!(
        cloud.names().len(),
        1,
        "running the function must not declare or deploy anything"
    );
}

#[tokio::test]
async fn serving_a_function_the_program_does_not_declare_is_an_error() {
    let cloud = Cloud::default();
    let state = Arc::new(MemoryState::new());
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

#[tokio::test]
async fn a_declared_type_added_by_the_program_is_the_one_the_binding_names() {
    let cloud = Cloud::default();
    let state = Arc::new(MemoryState::new());
    let app = Stack::new("test")
        .providers(cloud.clone())
        .state(state)
        .program(|cx| async move {
            let inventory = cx.add(Inventory);
            let api = cx.add(api());
            Ok(outputs! { inventory: inventory.name, env: api.env })
        });
    let deployment = app.deploy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 1, "one widget, declared twice");
    let inventory: String = deployment.output("inventory").unwrap();
    let env: BTreeMap<String, String> = deployment.output("env").unwrap();
    assert_eq!(env["INVENTORY_NAME"], inventory);
}

#[tokio::test]
async fn tuples_and_nested_structs_of_bindings_compose() {
    #[derive(Bindings)]
    struct Storage {
        inventory: ReadWidget<Inventory>,
    }

    fn handle(given: &(Storage, Greeting), request: &str) -> String {
        format!("{request}: {}", given.0.inventory.describe())
    }

    *GREETING.lock().unwrap() = "hi".to_string();
    let cloud = Cloud::default();
    let state = Arc::new(MemoryState::new());
    let app = Stack::new("test")
        .providers(cloud.clone())
        .state(state)
        .program(|cx| async move {
            let function = cx.add(Func::new("Composed").serve(handle));
            Ok(outputs! { env: function.env })
        });
    let deployment = app.deploy(&options()).await.unwrap();
    let env: BTreeMap<String, String> = deployment.output("env").unwrap();
    assert_eq!(env.len(), 2);
    assert_eq!(env["GREETING"], "hi");
    assert!(env.contains_key("INVENTORY_NAME"));

    // The plan says which binding changed.
    *GREETING.lock().unwrap() = "hello".to_string();
    let plan = app.plan(&options()).await.unwrap();
    assert_eq!(
        plan.change("Composed").unwrap().props,
        [spelter::PropChange {
            path: "bindings[1].env.GREETING".to_string(),
            before: Some("hi".into()),
            after: Some("hello".into()),
        }]
    );
}

/// What the shop's handler needs. It says nothing about where stock is
/// kept.
trait Stock: Sized + 'static {
    fn describe(&self) -> String;
}

declare! {
    Shelf: Widget = Widget::new("Shelf");
    Cellar: Widget = Widget::new("Cellar");
}

/// Stock kept on the shelf. The type owns the shelf and the right to read
/// it.
#[derive(Bindings)]
struct OnTheShelf {
    widget: ReadWidget<Shelf>,
}

impl Stock for OnTheShelf {
    fn describe(&self) -> String {
        format!("on the shelf, {}", self.widget.describe())
    }
}

/// Stock kept in the cellar: another resource and another grant behind the
/// same contract.
#[derive(Bindings)]
struct InTheCellar {
    widget: ReadWidget<Cellar>,
}

impl Stock for InTheCellar {
    fn describe(&self) -> String {
        format!("in the cellar, {}", self.widget.describe())
    }
}

/// Everything the shop is given: some stock, wherever it is kept, and a
/// greeting.
#[derive(Bindings)]
struct Shop<S> {
    stock: S,
    _greeting: Greeting,
}

/// Written once, against the contract.
fn sell<S: Stock>(shop: &Shop<S>, request: &str) -> String {
    format!("{request}: {}", shop.stock.describe())
}

fn shop<S>(cloud: &Cloud, state: &Arc<MemoryState>) -> spelter::App<Cloud>
where
    S: Stock + Bindings<Func, Cloud>,
{
    Stack::new("test")
        .providers(cloud.clone())
        .state(state.clone())
        .program(|cx| async move {
            let shop = cx.add(Func::new("Shop").serve(sell::<S>));
            Ok(outputs! { env: shop.env })
        })
}

#[tokio::test]
async fn a_service_carries_its_resources_and_swapping_it_swaps_them() {
    let cloud = Cloud::default();
    let state = Arc::new(MemoryState::new());

    // Using the service is what brings its resource and its grant in.
    let on_the_shelf = shop::<OnTheShelf>(&cloud, &state);
    let plan = on_the_shelf.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Shelf").unwrap().action, Action::Create);
    assert!(plan.change("Cellar").is_none());
    let deployment = on_the_shelf.deploy(&options()).await.unwrap();
    let env: BTreeMap<String, String> = deployment.output("env").unwrap();
    assert_eq!(env.keys().collect::<Vec<_>>(), ["GREETING", "SHELF_NAME"]);

    // One type changes. The handler does not. The old resource and the old
    // grant go, and the new ones come.
    let in_the_cellar = shop::<InTheCellar>(&cloud, &state);
    let plan = in_the_cellar.plan(&options()).await.unwrap();
    assert_eq!(plan.change("Cellar").unwrap().action, Action::Create);
    assert_eq!(plan.change("Shelf").unwrap().action, Action::Delete);
    assert_eq!(plan.change("Shop").unwrap().action, Action::Update);
    let deployment = in_the_cellar.deploy(&options()).await.unwrap();
    let env: BTreeMap<String, String> = deployment.output("env").unwrap();
    assert_eq!(env.keys().collect::<Vec<_>>(), ["CELLAR_NAME", "GREETING"]);
    assert_eq!(cloud.names().len(), 1, "the shelf is gone");

    PLATFORM_ENV.with(|platform| *platform.lock().unwrap() = env.clone());
    in_the_cellar.serve("Shop").await.unwrap();
    let replies = REPLIES.with(|replies| replies.lock().unwrap().clone());
    assert_eq!(
        replies,
        [format!(
            "ping: in the cellar, widget {}",
            env["CELLAR_NAME"]
        )]
    );
}
