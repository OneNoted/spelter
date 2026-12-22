//! Worker Loader: code the program receives at run time, in an isolate of
//! its own.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{kv, loader::{self, Code}, worker::{Request, Response}};
//!
//! declare! {
//!     pub Plugins: kv::Namespace = kv::Namespace::new("Plugins");
//! }
//!
//! #[derive(Bindings)]
//! pub struct HostDeps {
//!     loader: loader::Load,
//!     plugins: kv::Store<Plugins>,
//! }
//!
//! async fn run(deps: &HostDeps, request: Request) -> Result<Response> {
//!     let code = async || {
//!         let source = deps.plugins.get("greeter").await?.unwrap_or_default();
//!         Ok(Code::new(source).give("GREETING", "hello")?.cpu_ms(50))
//!     };
//!     deps.loader.get("greeter-1", code, request).await
//! }
//! ```
//!
//! Loaded code reaches no network and is given nothing. That is stricter than
//! [Cloudflare's default](https://developers.cloudflare.com/dynamic-workers/api-reference/),
//! which lets it reach what the Worker reaches: [`Code::allow_network`] opens
//! the network and [`Code::give`] hands it a value.

use std::cell::Cell;
use std::rc::Rc;

use serde::Serialize;
use serde_json::{Map, Value, json};
use spelter::futures::future::{Either, select};
use spelter::{Bindings, Grant, Scope};
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};

use ::worker::js_sys::{Error as JsError, Function, Promise, Reflect, global};
use ::worker::wasm_bindgen_futures::JsFuture;

use crate::binding::Allow;
use crate::stream;
use crate::worker::{COMPATIBILITY_DATE, Env, Request, Response, Target, Worker};

const BINDING: &str = "LOADER";

/// The capability to run code as a Worker of its own. The plan shows one
/// `worker_loader` binding.
pub struct Load(Backend);

enum Backend {
    Live(NativeLoader),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering {
        answer: Answering,
        kept: std::cell::RefCell<std::collections::BTreeMap<String, Kept>>,
    },
}

#[cfg(all(feature = "testing", not(spelter_function)))]
type Kept = Rc<spelter::futures::lock::Mutex<Option<Code>>>;

#[cfg(all(feature = "testing", not(spelter_function)))]
type Answering = Box<
    dyn Fn(
        Code,
        Request,
    ) -> spelter::futures::future::LocalBoxFuture<'static, spelter::Result<Response>>,
>;

#[wasm_bindgen]
extern "C" {
    type NativeLoader;

    #[wasm_bindgen(method, catch)]
    fn load(this: &NativeLoader, code: &JsValue) -> Result<Stub, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn get(this: &NativeLoader, id: &str, code: &JsValue) -> Result<Stub, JsValue>;

    type Stub;

    #[wasm_bindgen(method, catch, js_name = getEntrypoint)]
    fn entrypoint(this: &Stub) -> Result<::worker::worker_sys::Fetcher, JsValue>;
}

impl Bindings<Worker> for Load {
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        Ok(
            Grant::new("Cloudflare.Worker.Loader", BINDING.to_owned()).allow(Allow::binding(
                BINDING,
                "worker_loader",
                [],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let binding = crate::binding::object(env, &name, "a Worker Loader")?;
        Ok(Load(Backend::Live(binding.unchecked_into())))
    }
}

/// The modules of a Worker and what it may do.
#[derive(Clone, PartialEq)]
pub struct Code {
    main: String,
    modules: Map<String, Value>,
    env: Map<String, Value>,
    limits: Map<String, Value>,
    date: String,
    flags: Vec<String>,
    network: bool,
}

impl std::fmt::Debug for Code {
    /// The names of its modules and of what it is given.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let modules: Vec<&str> = (std::iter::once(MAIN))
            .chain(self.modules.keys().map(String::as_str))
            .collect();
        f.debug_struct("Code")
            .field("modules", &modules)
            .field("given", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

const MAIN: &str = "index.js";

impl Code {
    /// A JavaScript module whose default export has a `fetch` handler. It is
    /// `index.js` to the other modules.
    pub fn new(main: impl Into<String>) -> Self {
        Code {
            main: main.into(),
            modules: Map::new(),
            env: Map::new(),
            limits: Map::new(),
            date: COMPATIBILITY_DATE.to_owned(),
            flags: Vec::new(),
            network: false,
        }
    }

    /// Another JavaScript module, imported by this name, such as `lib.js`. A
    /// name that is no `.js` file, or is `index.js`, is refused when the code
    /// is loaded.
    pub fn module(mut self, name: &str, source: impl Into<String>) -> Self {
        self.modules.insert(name.to_owned(), source.into().into());
        self
    }

    /// Hand the code a value as `env.NAME`: whatever is given here, the code
    /// can read and keep.
    pub fn give(mut self, name: &str, value: impl Serialize) -> spelter::Result<Self> {
        self.env
            .insert(name.to_owned(), serde_json::to_value(value)?);
        Ok(self)
    }

    /// Let the code reach every host this Worker reaches with `fetch`.
    pub fn allow_network(mut self) -> Self {
        self.network = true;
        self
    }

    /// For each request, in milliseconds. Local Wrangler does not enforce it,
    /// nor [`Code::subrequests`].
    pub fn cpu_ms(mut self, milliseconds: u32) -> Self {
        self.limits.insert("cpuMs".to_owned(), milliseconds.into());
        self
    }

    /// For each request.
    pub fn subrequests(mut self, count: u32) -> Self {
        self.limits.insert("subRequests".to_owned(), count.into());
        self
    }

    /// Without it, [`COMPATIBILITY_DATE`].
    pub fn compatibility_date(mut self, date: &str) -> Self {
        self.date = date.to_owned();
        self
    }

    pub fn compatibility_flag(mut self, flag: &str) -> Self {
        self.flags.push(flag.to_owned());
        self
    }

    // Cloudflare takes a name's ending for its language, such as .py for Python.
    // https://developers.cloudflare.com/dynamic-workers/api-reference/
    fn checked(self) -> spelter::Result<Self> {
        let refused = (self.modules.keys())
            .find(|name| *name == MAIN || name.strip_suffix(".js").is_none_or(str::is_empty));
        match refused {
            Some(name) => Err(spelter::Error::invalid(format!(
                "loaded code cannot have a module named {name:?}: name it like \"lib.js\", a .js file other than {MAIN}, which is the main module"
            ))),
            None => Ok(self),
        }
    }

    fn upload(&self) -> Value {
        let mut modules = self.modules.clone();
        modules.insert(MAIN.to_owned(), self.main.as_str().into());
        let mut code = json!({
            "mainModule": MAIN,
            "modules": modules,
            "env": self.env,
            "compatibilityDate": self.date,
            "compatibilityFlags": self.flags,
        });
        // Left out, the code gets the network of the Worker that loads it.
        // https://developers.cloudflare.com/dynamic-workers/api-reference/
        if !self.network {
            code["globalOutbound"] = Value::Null;
        }
        if !self.limits.is_empty() {
            code["limits"] = json!(self.limits);
        }
        code
    }
}

fn promise() -> (Promise, Function, Function) {
    let mut settle = None;
    let promise = Promise::new(&mut |resolve, reject| settle = Some((resolve, reject)));
    let (resolve, reject) = settle.expect("a promise calls its executor at once");
    (promise, resolve, reject)
}

/// One request that may have to bring the code.
struct Loading {
    asked: Cell<bool>,
    over: Cell<bool>,
    reject: Function,
}

impl Loading {
    fn refusal() -> JsValue {
        JsError::new("the request that was loading this code ended before the code was there")
            .into()
    }
}

/// Other requests for the same ID wait for the code of the first, so one that
/// is dropped halfway says so.
struct Ending(Rc<Loading>);

impl Drop for Ending {
    fn drop(&mut self) {
        self.0.over.set(true);
        if self.0.asked.get() {
            let _ = (self.0.reject).call1(&JsValue::NULL, &Loading::refusal());
        }
    }
}

async fn ask(stub: Result<Stub, JsValue>, request: Request) -> spelter::Result<Response> {
    let fetcher = stream::said(stream::said(stub)?.entrypoint())?;
    Target::Live(fetcher.into()).fetch(request).await
}

impl Load {
    /// Answer each request with `answer`, given the code too, for a native
    /// test. [`Load::get`] asks for the code of an ID once.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering<F, Fut>(answer: F) -> Self
    where
        F: Fn(Code, Request) -> Fut + 'static,
        Fut: Future<Output = spelter::Result<Response>> + 'static,
    {
        Load(Backend::Answering {
            answer: Box::new(move |code, request| Box::pin(answer(code, request))),
            kept: Default::default(),
        })
    }

    /// Run `code` in a new isolate for this one request. Code that does not
    /// start, or throws, is an error with its message.
    pub async fn load(&self, code: Code, request: Request) -> spelter::Result<Response> {
        let code = code.checked()?;
        match &self.0 {
            Backend::Live(loader) => {
                ask(loader.load(&stream::object(&code.upload())?), request).await
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Answering { answer, .. } => answer(code, request).await,
        }
    }

    /// Run the code known by `id`, in an isolate Cloudflare keeps while it is
    /// used. `code` runs only when there is none, so [one ID always means the
    /// same code](https://developers.cloudflare.com/dynamic-workers/api-reference/):
    /// put a version or a digest in it.
    pub async fn get(
        &self,
        id: &str,
        code: impl AsyncFnOnce() -> spelter::Result<Code>,
        request: Request,
    ) -> spelter::Result<Response> {
        let code = async || code().await?.checked();
        match &self.0 {
            Backend::Live(loader) => {
                let (promised, resolve, reject) = promise();
                let (asked, ask_for, _) = promise();
                let loading = Rc::new(Loading {
                    asked: Cell::new(false),
                    over: Cell::new(false),
                    reject: reject.clone(),
                });
                let _ending = Ending(loading.clone());
                let callback = Closure::<dyn FnMut() -> Promise>::new(move || {
                    if loading.over.get() {
                        return Promise::reject(&Loading::refusal());
                    }
                    loading.asked.set(true);
                    let _ = ask_for.call0(&JsValue::NULL);
                    promised.clone()
                });
                // Before the date 2025-05-05 nothing frees a closure given to JavaScript.
                // https://developers.cloudflare.com/workers/configuration/compatibility-flags/
                let class = "FinalizationRegistry".into();
                let mut held = None;
                let callback = match Reflect::has(&global(), &class).unwrap_or_default() {
                    true => callback.into_js_value(),
                    false => held.insert(callback).as_ref().clone(),
                };
                let answer = Box::pin(ask(loader.get(id, &callback), request));
                let answer = match select(answer, JsFuture::from(asked)).await {
                    Either::Left((answer, _)) => return answer,
                    Either::Right((_, answer)) => answer,
                };
                let loaded = async { stream::object(&code().await?.upload()) }.await;
                match loaded {
                    Ok(code) => stream::said(resolve.call1(&JsValue::NULL, &code))?,
                    Err(error) => {
                        let _ = reject.call1(&JsValue::NULL, &error.to_string().into());
                        return Err(error);
                    }
                };
                answer.await
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Answering { answer, kept } => {
                let kept = kept.borrow_mut().entry(id.to_owned()).or_default().clone();
                let mut known = kept.lock().await;
                if known.is_none() {
                    *known = Some(code().await?);
                }
                let code = known.clone().expect("filled above");
                drop(known);
                answer(code, request).await
            }
        }
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn code_gets_no_network_and_nothing_unless_it_is_opened_and_is_asked_for_once() {
        let closed = Code::new("export default {}");
        let upload = closed.upload();
        assert_eq!(upload.get("globalOutbound"), Some(&Value::Null));
        assert_eq!(upload["env"], json!({}));
        assert!(upload.get("limits").is_none());
        let open = closed.clone().allow_network().give("KEY", 7).unwrap();
        let upload = open.cpu_ms(5).upload();
        assert!(upload.get("globalOutbound").is_none());
        assert_eq!(upload["env"], json!({"KEY": 7}));
        assert_eq!(upload["limits"], json!({"cpuMs": 5}));

        let loader = Load::answering(|code, request| async move {
            Ok(Response::ok(format!("{} {}", code.main, request.path())))
        });
        let asked = std::cell::Cell::new(0);
        let code = async || {
            asked.set(asked.get() + 1);
            Ok(Code::new(format!("v{}", asked.get())))
        };
        for path in ["/a", "/b"] {
            let answer = loader.get("one", code, Request::get(path)).await.unwrap();
            assert_eq!(answer.text_body().await.unwrap(), format!("v1 {path}"));
        }
        let slow = async || {
            asked.set(asked.get() + 1);
            tokio::task::yield_now().await;
            Ok(Code::new("slow"))
        };
        let before = asked.get();
        let (a, b) = tokio::join!(
            loader.get("slow", slow, Request::get("/a")),
            loader.get("slow", slow, Request::get("/b")),
        );
        assert!(a.is_ok() && b.is_ok());
        assert_eq!(asked.get(), before + 1);
        let failed = async || Err(spelter::Error::msg("no such plugin"));
        let refused = loader.get("two", failed, Request::get("/")).await;
        assert_eq!(refused.unwrap_err().to_string(), "no such plugin");
    }

    #[tokio::test]
    async fn a_module_is_added_by_a_name_that_cannot_be_the_main_one_or_another_language() {
        let code = |name: &str| {
            let code = Code::new("import 'lib.js'").module(name, "s3cret");
            code.give("KEY", "s3cret").unwrap()
        };
        let kept = code("lib.js").upload();
        let modules = json!({"index.js": "import 'lib.js'", "lib.js": "s3cret"});
        assert_eq!(kept["modules"], modules);
        assert_eq!(
            format!("{:?}", code("lib.js")),
            r#"Code { modules: ["index.js", "lib.js"], given: ["KEY"] }"#
        );
        let loader = Load::answering(|_, _| async { Ok(Response::ok("ran")) });
        for name in ["index.js", "lib.py", "lib", ".js", ""] {
            let says = format!(
                "loaded code cannot have a module named {name:?}: name it like \"lib.js\", a .js file other than index.js, which is the main module"
            );
            let loaded = loader.load(code(name), Request::get("/")).await;
            assert_eq!(loaded.unwrap_err().to_string(), says);
            let got = loader.get(name, async || Ok(code(name)), Request::get("/"));
            assert_eq!(got.await.unwrap_err().to_string(), says);
        }
    }
}
