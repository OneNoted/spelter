//! Feature flags: values an operator changes [within seconds](https://developers.cloudflare.com/flagship/concepts/#flag-propagation)
//! and without a deploy, for everyone or for some.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::flags::{App, Flag, Read, Who};
//! use spelter_cloudflare::worker::{Request, Response, Worker};
//!
//! declare! {
//!     pub Flags: App = App::new("Flags");
//!     pub NewCheckout: Flag<bool, Flags> = |cx: &Scope| Flag::new(cx, "NewCheckout", false);
//!     pub Api: Worker<ApiDeps> = Worker::new("Api").handler(checkout);
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     new_checkout: Read<NewCheckout>,
//! }
//!
//! async fn checkout(deps: &ApiDeps, _: Request) -> Result<Response> {
//!     let who = Who::new("user-42").with("country", "SE");
//!     Ok(Response::ok(match deps.new_checkout.get(&who).await? {
//!         true => "the new checkout",
//!         false => "the old checkout",
//!     }))
//! }
//! ```
//!
//! The program owns a flag's key, its type and its default. Its switch and its
//! rules belong to whoever operates it, in Cloudflare's dashboard or with
//! `wrangler flagship`: a deploy leaves them as they are, and drift does not
//! report them.

use std::collections::BTreeMap;
use std::marker::PhantomData;

use ::worker::js_sys::{self, Promise};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use spelter::prelude::*;
use spelter::{Bindings, Data, Declaration, Grant, Input};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

use crate::binding::{Allow, binding_name_of};
use crate::worker::{Env, Worker};

#[spelter::attrs]
pub struct AppAttrs {
    /// A UUID.
    pub id: String,
    pub name: String,
    /// `None` in local development.
    pub account_id: Option<String>,
}

/// A set of flags. A Worker that reads one flag of it can read them all.
#[spelter::resource("Cloudflare.Flagship.App", attrs = AppAttrs, provider = crate::Cloudflare)]
pub struct App {
    /// Letters, digits, `-` and `_`. Generated from the stack, stage and ID if
    /// omitted. Cloudflare lets two apps have one name.
    pub name: Option<String>,
}

#[derive(Deserialize)]
struct Record {
    key: String,
    app_id: String,
    account_id: Option<String>,
}

#[spelter::attrs]
#[serde(from = "Record")]
pub struct FlagAttrs {
    pub key: String,
    #[doc(hidden)]
    pub name: String,
    pub app_id: String,
    /// `None` in local development.
    pub account_id: Option<String>,
}

impl From<Record> for FlagAttrs {
    fn from(record: Record) -> Self {
        FlagAttrs {
            name: record.key.clone(),
            key: record.key,
            app_id: record.app_id,
            account_id: record.account_id,
        }
    }
}

/// A flag of the app `A` whose values are `T`: `bool`, text, a number, or
/// anything else JSON writes as an object or an array.
pub struct Flag<T, A> {
    declaration: Declaration,
    key: String,
    default: Value,
    variations: BTreeMap<String, Value>,
    types: PhantomData<fn() -> (T, A)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlagProps {
    pub app_id: String,
    /// The flag's key.
    pub name: String,
    pub kind: Kind,
    pub default: Value,
    pub variations: BTreeMap<String, Value>,
    pub description: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Boolean,
    String,
    Number,
    Json,
    /// Cloudflare takes no flag whose value is `null`.
    Null,
}

fn kind(value: &Value) -> Kind {
    match value {
        Value::Null => Kind::Null,
        Value::Bool(_) => Kind::Boolean,
        Value::String(_) => Kind::String,
        Value::Number(_) => Kind::Number,
        Value::Array(_) | Value::Object(_) => Kind::Json,
    }
}

const DEFAULT: &str = "default";

#[cfg(not(spelter_function))]
fn default_variation(default: &Value) -> &'static str {
    match default {
        Value::Bool(true) => "on",
        Value::Bool(false) => "off",
        _ => DEFAULT,
    }
}

impl<T: Serialize, A> Flag<T, A>
where
    A: Declare<Resource = App> + Default + 'static,
{
    /// `id` is also the flag's key, unless [`Flag::key`] sets one. The
    /// `default` is what everyone gets until someone adds a rule, and what a
    /// Worker gets when Cloudflare cannot tell it the flag.
    pub fn new(cx: &Scope, id: impl Into<String>, default: T) -> Self {
        let id = id.into();
        let default = serde_json::to_value(default).unwrap_or_default();
        let mut declaration = Declaration::new(id.clone());
        let app = cx.resolve::<A>();
        declaration.set::<String>("app_id", Input::from(&app.id));
        declaration.set::<String>("name", id.clone());
        declaration.set::<Kind>("kind", kind(&default));
        declaration.set::<Value>("default", default.clone());
        let variations = match kind(&default) {
            Kind::Boolean => [("off", false), ("on", true)]
                .map(|(name, value)| (name.to_owned(), Value::Bool(value)))
                .into(),
            _ => BTreeMap::from([(DEFAULT.to_owned(), default.clone())]),
        };
        let mut flag = Flag {
            declaration,
            key: id,
            default,
            variations,
            types: PhantomData,
        };
        flag.vary();
        flag
    }

    /// Letters, digits, `-` and `_`, at most 64. Changing it makes a new flag,
    /// and the rules of the old one go with it.
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = key.into();
        self.declaration.set::<String>("name", self.key.clone());
        self
    }

    /// Another value a rule can serve, by the name rules give it. An operator
    /// can add more.
    pub fn variant(mut self, name: impl Into<String>, value: T) -> Self {
        let value = serde_json::to_value(value).unwrap_or_default();
        self.variations.insert(name.into(), value);
        self.vary();
        self
    }

    /// For the operator, at most 512 characters.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        let description: String = description.into();
        self.declaration.set::<String>("description", description);
        self
    }

    fn vary(&mut self) {
        let variations = self.variations.clone();
        self.declaration
            .set::<BTreeMap<String, Value>>("variations", variations);
    }
}

impl<T, A> Clone for Flag<T, A> {
    fn clone(&self) -> Self {
        Flag {
            declaration: self.declaration.clone(),
            key: self.key.clone(),
            default: self.default.clone(),
            variations: self.variations.clone(),
            types: PhantomData,
        }
    }
}

impl<T, A> std::fmt::Debug for Flag<T, A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.declaration.fmt(f)
    }
}

impl<T: 'static, A: 'static> Resource for Flag<T, A> {
    const TYPE: &'static str = "Cloudflare.Flagship.Flag";
    const ORIGIN: &'static str = env!("CARGO_PKG_NAME");
    type Props = FlagProps;
    type Secrets = ();
    type Attrs = FlagAttrs;
    type Provider = crate::Cloudflare;

    fn declaration(&self) -> &Declaration {
        &self.declaration
    }

    fn declaration_mut(&mut self) -> &mut Declaration {
        &mut self.declaration
    }

    fn secrets(_: Data) -> spelter::Result<()> {
        Ok(())
    }

    fn immutable_props() -> &'static [&'static str] {
        &["app_id", "name", "kind"]
    }
}

spelter::__listed!(Flag<(), ()>);

#[cfg(not(spelter_function))]
mod deploy {
    use serde_json::{Map, Value, json};
    use spelter::{Apply, Result};

    use super::{App, Flag, FlagAttrs, FlagProps, Kind, default_variation, kind};
    use crate::remote::plain::{Paging, Plain, Update};

    fn spelled(name: &str) -> bool {
        (1..=64).contains(&name.len())
            && (name.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }

    impl Plain for App {
        const KIND: &'static str = "flag-apps";
        const PATH: &'static str = "flagship/apps";
        const ID: &'static str = "id";
        const LONGEST: usize = 64;
        const UPDATE: Update = Update::Put;
        const PAGING: Paging = Paging::Whole;
        const TAKES: Option<(&'static str, &'static str, &'static str, &'static str)> =
            Some(("flags", "key", "flag", <Flag<(), ()> as Plain>::KIND));

        fn check(props: &super::AppProps) -> Option<String> {
            let name = props.name.as_ref().filter(|name| !spelled(name))?;
            Some(format!(
                "the name {name:?} is not one Cloudflare takes: write 1 to 64 letters, digits, '-' and '_'"
            ))
        }

        fn refusal(_: u64, said: &str) -> Option<String> {
            let (_, scripts) = said.split_once("referenced by Worker script(s): ")?;
            Some(format!(
                "a Worker still reads its flags: {scripts}. Take that binding away first"
            ))
        }
    }

    /// What the operator owns, and what an API that replaces the whole flag
    /// has to be given back.
    const THEIRS: [&str; 4] = ["rules", "enabled", "metadata", "public"];

    impl<T: 'static, A: 'static> Plain for Flag<T, A> {
        const KIND: &'static str = "flags";
        const PATH: &'static str = "flagship/apps/{app_id}/flags";
        const ID: &'static str = "key";
        const LONGEST: usize = 64;
        const HOLDS: Option<&'static str> = Some("the rules someone gave it");
        const UPDATE: Update = Update::Put;
        const PAGING: Paging = Paging::Cursor;
        const KEYED: bool = true;
        const SHARED: bool = true;

        fn check(props: &FlagProps) -> Option<String> {
            if !spelled(&props.name) {
                return Some(format!(
                    "the key {:?} is not one Cloudflare takes: write 1 to 64 letters, digits, '-' and '_', with .key()",
                    props.name
                ));
            }
            if props.kind == Kind::Null {
                return Some("its default is null in JSON, which no flag can be. Give the type another value for nothing".to_owned());
            }
            let own = default_variation(&props.default);
            if props.variations.get(own) != Some(&props.default) {
                return Some(format!(
                    "the name {own} is the one of its default. Give that .variant() another name"
                ));
            }
            let other = (props.variations.iter()).find(|(_, value)| kind(value) != props.kind);
            other.map(|(name, _)| {
                format!("its value {name} is another kind of JSON than its default, and Cloudflare keeps one kind in a flag")
            })
        }

        fn shaped(body: &mut Map<String, Value>) {
            let Some(default) = body.remove("default") else {
                return;
            };
            let key = body.remove("name");
            body.remove("kind");
            body.extend([
                ("key".to_owned(), json!(key)),
                (
                    "default_variation".to_owned(),
                    default_variation(&default).into(),
                ),
                ("enabled".to_owned(), true.into()),
                ("rules".to_owned(), json!([])),
            ]);
        }

        fn joined(
            wanted: &mut Map<String, Value>,
            held: &Value,
            prior: Option<&FlagProps>,
        ) -> Option<String> {
            for field in THEIRS {
                match held.get(field).filter(|value| !value.is_null()) {
                    Some(value) if field != "public" || value == true => {
                        wanted.insert(field.to_owned(), value.clone());
                    }
                    _ => {}
                }
            }
            let ours = wanted.get_mut("variations")?.as_object_mut()?;
            for (name, value) in held["variations"].as_object().into_iter().flatten() {
                let dropped = prior.is_some_and(|prior| prior.variations.contains_key(name));
                if !dropped && !ours.contains_key(name) {
                    ours.insert(name.clone(), value.clone());
                }
            }
            let rules = held["rules"].as_array().into_iter().flatten();
            let mut served = rules.filter_map(|rule| rule["serve_variation"].as_str());
            served.find(|name| !ours.contains_key(*name)).map(|name| {
                format!("a rule on Cloudflare serves the value {name}, which the program no longer gives. Change that rule first, or keep .variant({name:?}, …)")
            })
        }

        fn kept_locally(request: &Apply<'_, Self>, attrs: &FlagAttrs) -> Result<()> {
            let props = request.props;
            let values = props.variations.iter().map(|(name, value)| match value {
                Value::String(text) => format!("{name}={text}"),
                other => format!("{name}={other}"),
            });
            let flag = json!({
                "key": attrs.key, "type": props.kind, "default": default_variation(&props.default),
                "values": values.collect::<Vec<_>>(),
            });
            crate::local::keep_flag(&attrs.app_id, &attrs.key, &flag)
        }

        fn forgotten_locally(attrs: &FlagAttrs) -> Result<()> {
            crate::local::forget_flag(&attrs.app_id, &attrs.key)
        }
    }
}

/// Who a flag is asked for. Rules tell people apart by what is said here, and
/// a share of them, such as 5%, is taken by `id`: the same `id` always gets
/// the same answer.
#[derive(Clone, Debug)]
pub struct Who {
    said: Map<String, Value>,
    refused: Option<String>,
}

/// What [Cloudflare takes a share by](https://developers.cloudflare.com/flagship/targeting/percentage-rollouts/#sticky-bucketing)
/// unless the rule names another attribute.
const BY: &str = "targetingKey";

impl Who {
    /// Such as a user's ID. Rules know it as `targetingKey`.
    pub fn new(id: impl Into<String>) -> Self {
        Who {
            said: Map::from_iter([(BY.to_owned(), Value::String(id.into()))]),
            refused: None,
        }
    }

    /// Something a rule can ask about, such as a country or a plan. A rule
    /// about a name that is not given here matches nobody, and nothing says
    /// so.
    pub fn with(mut self, name: &str, value: impl Serialize) -> Self {
        match serde_json::to_value(value) {
            _ if name == BY => {
                self.refused = Some(format!("{BY} is the id given to Who::new"));
            }
            Ok(value) => {
                self.said.insert(name.to_owned(), value);
            }
            Err(error) => self.refused = Some(format!("{name} is not JSON: {error}")),
        }
        self
    }

    pub fn id(&self) -> &str {
        self.said[BY].as_str().unwrap_or_default()
    }

    /// What [`Who::with`] was given under this name.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.said.get(name)
    }
}

/// The capability to read the flag `F`. The binding is named after the flag's
/// app, whose other flags it reaches too.
pub struct Read<F> {
    source: Source,
    wired: Wired,
    flag: PhantomData<fn() -> F>,
}

enum Source {
    Live(JsFlags),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(std::sync::Arc<dyn Fn(&Who) -> Value>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Wired {
    binding: String,
    key: String,
    default: Value,
}

/// Before the flag and its app.
const READS: &str = "read a flag and the rest of its app:";

#[wasm_bindgen]
extern "C" {
    type JsFlags;

    #[wasm_bindgen(method, catch, js_name = getBooleanDetails)]
    fn boolean(this: &JsFlags, key: &str, or: &JsValue, who: &JsValue) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = getStringDetails)]
    fn string(this: &JsFlags, key: &str, or: &JsValue, who: &JsValue) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = getNumberDetails)]
    fn number(this: &JsFlags, key: &str, or: &JsValue, who: &JsValue) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = getObjectDetails)]
    fn json(this: &JsFlags, key: &str, or: &JsValue, who: &JsValue) -> Result<Promise, JsValue>;
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Details {
    value: Value,
    variant: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
}

impl<F, T, A> Bindings<Worker> for Read<F>
where
    F: Declare<Resource = Flag<T, A>> + Default + 'static,
    T: 'static,
    A: Declare<Resource = App> + Default + 'static,
{
    type Wiring = Wired;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, Wired>> {
        let binding = binding_name_of::<A>();
        let flag = F::default().declare_in(cx);
        let (declared, app) = (cx.resolve::<F>(), cx.resolve::<A>());
        for (prop, own) in [
            ("name", flag.key.clone().into()),
            ("default", flag.default.clone()),
        ] {
            let key = flag.key.clone();
            cx.require(&declared, prop, move |id, bound| {
                (bound != Some(&own)).then(|| {
                    format!("a Worker reads the flag {key} by the key and default of its own type, and this scope binds it to {id}, which has others. Read {id} by its type instead")
                })
            });
        }
        let wired = Wired {
            binding: binding.clone(),
            key: flag.key,
            default: flag.default,
        };
        cx.require_from(&declared, "app_id", &app, |flag, app| {
            format!("a Worker reads the flag {flag} through the app {app}, which is not the app of that flag. Bind the flag's app in this scope too, or declare the flag beside {app}")
        });
        let id = [("app_id", Input::from(&app.id).erase())];
        Ok(Grant::new("Cloudflare.Flagship.Read", wired)
            .may(READS, &declared)
            .may(READS, &app)
            .allow(Allow::binding(&binding, "flagship", id)))
    }

    async fn connect(wired: Wired, env: &Env) -> spelter::Result<Self> {
        let flags = crate::binding::object(env, &wired.binding, "an app of flags")?;
        Ok(Read {
            source: Source::Live(flags.unchecked_into()),
            wired,
            flag: PhantomData,
        })
    }
}

impl<F, T, A> Read<F>
where
    F: Declare<Resource = Flag<T, A>>,
    T: Serialize + DeserializeOwned + 'static,
    A: 'static,
{
    /// A flag that answers each reader with `answer`, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering(answer: impl Fn(&Who) -> T + 'static) -> Self {
        Read {
            source: Source::Answering(std::sync::Arc::new(move |who| {
                serde_json::to_value(answer(who)).unwrap_or_default()
            })),
            wired: Wired {
                binding: String::new(),
                key: F::NAME.to_owned(),
                default: Value::Null,
            },
            flag: PhantomData,
        }
    }

    /// The flag's value for `who`. When Cloudflare does not know the flag, as
    /// for [up to 30 seconds](https://developers.cloudflare.com/flagship/concepts/#flag-propagation)
    /// after it is made, or cannot answer, it is the program's default and the
    /// Worker's log says why. A value that is not a `T` is an error.
    pub async fn get(&self, who: &Who) -> spelter::Result<T> {
        if let Some(why) = &who.refused {
            return Err(spelter::Error::invalid(format!(
                "the flag {} was asked for someone it cannot be: {why}",
                self.wired.key
            )));
        }
        let details = match &self.source {
            Source::Live(flags) => match self.asked(flags, who).await {
                Ok(details) => details,
                Err(error) => Details {
                    error_code: Some("GENERAL".to_owned()),
                    error_message: Some(error.to_string()),
                    ..Details::default()
                },
            },
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Source::Answering(answer) => Details {
                value: answer(who),
                ..Details::default()
            },
        };
        decided(&self.wired, details)
    }

    async fn asked(&self, flags: &JsFlags, who: &Who) -> spelter::Result<Details> {
        let js = |value: &str| crate::js(js_sys::JSON::parse(value));
        let default = js(&self.wired.default.to_string())?;
        let said = js(&serde_json::to_string(&who.said)?)?;
        let key = &self.wired.key;
        let asked = match kind(&self.wired.default) {
            Kind::Boolean => flags.boolean(key, &default, &said),
            Kind::String => flags.string(key, &default, &said),
            Kind::Number => flags.number(key, &default, &said),
            Kind::Json | Kind::Null => flags.json(key, &default, &said),
        };
        let told = ::worker::wasm_bindgen_futures::JsFuture::from(crate::js(asked)?).await;
        let told: String = crate::js(js_sys::JSON::stringify(&crate::js(told)?))?.into();
        Ok(serde_json::from_str(&told)?)
    }
}

fn decided<T: DeserializeOwned>(wired: &Wired, details: Details) -> spelter::Result<T> {
    let (key, why) = (&wired.key, details.error_message.unwrap_or_default());
    let value = match details.error_code.as_deref() {
        None => details.value,
        Some("TYPE_MISMATCH") => {
            return Err(spelter::Error::invalid(format!(
                "the flag {key} on Cloudflare holds another type than the program's: {why}"
            )));
        }
        Some("INVALID_CONTEXT") => {
            return Err(spelter::Error::invalid(format!(
                "Cloudflare does not take what was said about who asks for the flag {key}: {why}"
            )));
        }
        Some(code) => {
            crate::log!(
                "the flag {key} is the program's default, since Cloudflare answered {code}: {why}"
            );
            wired.default.clone()
        }
    };
    serde_json::from_value(value).map_err(|error| {
        let variant = details.variant.unwrap_or_default();
        spelter::Error::invalid(format!(
            "the flag {key} serves the value {variant}, which is not a {}: {error}",
            std::any::type_name::<T>()
        ))
    })
}

#[cfg(all(test, feature = "testing", not(spelter_function)))]
mod tests {
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};
    use spelter::prelude::*;
    use spelter::{Action, MemoryState, Options, Stack};

    use super::{App, Details, Flag, Read, Who, Wired, decided};
    use crate::Cloudflare;
    use crate::remote::simulator::{self, ACCOUNT, Account};

    type Shared = std::sync::Arc<std::sync::Mutex<Account>>;
    type Program = fn(&mut Scope);

    spelter::declare! {
        pub Flags: App = App::new("Flags");
        pub NewCheckout: Flag<bool, Flags> = |cx: &Scope| Flag::new(cx, "NewCheckout", false);
        pub Colour: Flag<Shade, Flags> = |cx: &Scope| {
            Flag::new(cx, "Colour", Shade::Blue).key("colour").variant("warm", Shade::Red)
        };
    }

    #[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum Shade {
        Blue,
        Red,
    }

    fn app(server: &wiremock::MockServer, state: &MemoryState, program: Program) -> spelter::App {
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |mut cx| async move {
                program(&mut cx);
                Ok(())
            })
    }

    fn options() -> Options {
        Options::stage("prod")
    }

    fn apps(account: &Shared) -> Vec<Value> {
        let account = account.lock().unwrap();
        account
            .plain
            .get("flagship/apps")
            .cloned()
            .unwrap_or_default()
    }

    fn with_flags<T>(account: &Shared, look: impl FnOnce(&mut Vec<Value>) -> T) -> T {
        let app = apps(account)[0]["id"].as_str().unwrap().to_owned();
        let mut account = account.lock().unwrap();
        look(
            account
                .plain
                .entry(format!("flagship/apps/{app}/flags"))
                .or_default(),
        )
    }

    const CHECKOUT: Program = |cx| {
        cx.add(NewCheckout);
    };

    #[tokio::test]
    async fn a_deploy_leaves_an_operators_rules_and_switch_and_reports_no_drift() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let both: Program = |cx| {
            cx.add(NewCheckout);
            cx.add(Colour);
        };
        app(&server, &state, both).deploy(&options()).await.unwrap();
        let made = with_flags(&account, |flags| flags.clone());
        assert_eq!(
            made.iter().find(|flag| flag["key"] == "NewCheckout"),
            Some(&json!({
                "key": "NewCheckout", "enabled": true, "rules": [],
                "default_variation": "off", "variations": {"off": false, "on": true},
            }))
        );
        assert_eq!(
            made.iter().find(|flag| flag["key"] == "colour"),
            Some(&json!({
                "key": "colour", "enabled": true, "rules": [],
                "default_variation": "default", "variations": {"default": "blue", "warm": "red"},
            }))
        );
        let rules = json!([{"priority": 1, "conditions": [], "serve_variation": "deep", "rollout": {"percentage": 5}}]);
        with_flags(&account, |flags| {
            let colour = flags
                .iter_mut()
                .find(|flag| flag["key"] == "colour")
                .unwrap();
            colour["rules"] = rules.clone();
            colour["enabled"] = json!(false);
            colour["variations"]["deep"] = json!("red");
            colour["updated_by"] = json!("someone");
            colour["public"] = json!(false);
        });
        let forced = Options {
            force: true,
            ..options()
        };
        let writes = |account: &Shared| account.lock().unwrap().writes.len();
        let before = writes(&account);
        let plan = app(&server, &state, both).plan(&forced).await.unwrap();
        assert!(
            !plan.to_string().contains("on Cloudflare; this deploy"),
            "{plan}"
        );
        app(&server, &state, both).deploy(&forced).await.unwrap();
        assert_eq!(writes(&account), before);

        let turned: Program = |cx| {
            cx.add(NewCheckout);
            let colour = Flag::<Shade, Flags>::new(cx, "Colour", Shade::Red).key("colour");
            cx.add(colour.description("Of the button"));
        };
        app(&server, &state, turned)
            .deploy(&options())
            .await
            .unwrap();
        let colour = with_flags(&account, |flags| {
            flags
                .iter()
                .find(|flag| flag["key"] == "colour")
                .cloned()
                .unwrap()
        });
        assert_eq!(
            colour,
            json!({
                "key": "colour", "enabled": false, "rules": rules, "description": "Of the button",
                "default_variation": "default", "variations": {"default": "red", "deep": "red"},
            })
        );
    }

    #[tokio::test]
    async fn a_value_a_rule_still_serves_is_not_taken_away() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let warm: Program = |cx| {
            cx.add(Colour);
        };
        app(&server, &state, warm).deploy(&options()).await.unwrap();
        with_flags(&account, |flags| {
            flags[0]["rules"] =
                json!([{"priority": 1, "conditions": [], "serve_variation": "warm"}]);
        });
        let without: Program = |cx| {
            cx.add(Flag::<Shade, Flags>::new(cx, "Colour", Shade::Blue).key("colour"));
        };
        let refused = app(&server, &state, without).plan(&options()).await;
        let refused = refused.map(|_| ()).unwrap_err().to_string();
        assert!(
            refused.contains(
                "a rule on Cloudflare serves the value warm, which the program no longer gives"
            ),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn a_flag_made_by_hand_is_taken_only_with_adopt_and_keeps_its_rules() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let alone: Program = |cx| {
            cx.add(Flags);
        };
        account.lock().unwrap().lose_next_create = true;
        app(&server, &state, alone)
            .deploy(&options())
            .await
            .unwrap_err();
        app(&server, &state, alone)
            .deploy(&options())
            .await
            .unwrap();
        assert_eq!(apps(&account).len(), 1);
        let rules = json!([{"priority": 1, "conditions": [], "serve_variation": "on"}]);
        with_flags(&account, |flags| {
            flags.push(json!({
                "key": "NewCheckout", "enabled": true, "rules": rules,
                "default_variation": "on", "variations": {"off": false, "on": true},
            }));
        });
        let refused = app(&server, &state, CHECKOUT).plan(&options()).await;
        let refused = refused.map(|_| ()).unwrap_err().to_string();
        assert!(refused.contains("--adopt"), "{refused}");
        let adopting = Options {
            adopt: true,
            ..options()
        };
        app(&server, &state, CHECKOUT)
            .deploy(&adopting)
            .await
            .unwrap();
        let flag = with_flags(&account, |flags| flags[0].clone());
        assert_eq!(
            (&flag["default_variation"], &flag["rules"]),
            (&json!("off"), &rules)
        );
    }

    #[tokio::test]
    async fn an_app_says_which_flags_go_with_it_over_every_page() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        app(&server, &state, CHECKOUT)
            .deploy(&options())
            .await
            .unwrap();
        with_flags(&account, |flags| {
            for key in ["by-hand", "another"] {
                let mut flag = flags[0].clone();
                flag["key"] = json!(key);
                flags.push(flag);
            }
        });
        account.lock().unwrap().per_page_cap = Some(1);
        let plan = app(&server, &state, |_| {}).plan(&options()).await.unwrap();
        let text = plan.to_string();
        assert!(
            text.contains("/by-hand") && text.contains("/another"),
            "{text}"
        );
        assert!(text.contains("the rules someone gave it"), "{text}");
        assert_eq!(plan.change("NewCheckout").unwrap().action, Action::Delete);
        app(&server, &state, |_| {})
            .deploy(&options())
            .await
            .unwrap();
        assert!(apps(&account).is_empty());
    }

    #[tokio::test]
    async fn what_no_flag_can_be_is_refused_before_it_is_sent() {
        let (server, account) = simulator::account().await;
        for (program, why) in [
            (
                (|cx| {
                    cx.add(Flag::<bool, Flags>::new(cx, "New", true).key("new checkout"));
                }) as Program,
                "the key \"new checkout\" is not one Cloudflare takes",
            ),
            (
                |cx| {
                    cx.add(Flag::<Option<u8>, Flags>::new(cx, "New", None));
                },
                "its default is null in JSON",
            ),
            (
                |cx| {
                    cx.add(
                        Flag::<Value, Flags>::new(cx, "New", json!(1)).variant("default", json!(2)),
                    );
                },
                "the name default is the one of its default",
            ),
            (
                |cx| {
                    cx.add(
                        Flag::<Value, Flags>::new(cx, "New", json!(1)).variant("two", json!("2")),
                    );
                },
                "its value two is another kind of JSON than its default",
            ),
        ] {
            let app = app(&server, &MemoryState::new(), program);
            let refused = app.deploy(&options()).await.map(|_| ()).unwrap_err();
            assert!(refused.to_string().contains(why), "{refused}");
        }
        let account = account.lock().unwrap();
        assert!(!account.writes.iter().any(|write| write.ends_with("/flags")));
    }

    #[test]
    fn what_cloudflare_cannot_tell_is_the_default_and_what_is_wrong_is_an_error() {
        let wired = Wired {
            binding: "FLAGS".to_owned(),
            key: "colour".to_owned(),
            default: json!("blue"),
        };
        let told = |value: Value, code: Option<&str>| Details {
            value,
            variant: Some("deep".to_owned()),
            error_code: code.map(str::to_owned),
            error_message: code.map(|_| "why".to_owned()),
        };
        let shade = |details| decided::<Shade>(&wired, details);
        assert_eq!(shade(told(json!("red"), None)).unwrap(), Shade::Red);
        for code in ["FLAG_NOT_FOUND", "GENERAL", "PARSE_ERROR"] {
            assert_eq!(shade(told(json!("red"), Some(code))).unwrap(), Shade::Blue);
        }
        for (details, why) in [
            (
                told(json!("blue"), Some("TYPE_MISMATCH")),
                "holds another type than the program's: why",
            ),
            (
                told(json!("blue"), Some("INVALID_CONTEXT")),
                "does not take what was said about who asks",
            ),
            (
                told(json!("green"), None),
                "the flag colour serves the value deep, which is not a",
            ),
        ] {
            let refused = shade(details).unwrap_err().to_string();
            assert!(refused.contains(why), "{refused}");
        }
    }

    #[tokio::test]
    async fn a_native_test_answers_by_who_asks() {
        let flag = Read::<NewCheckout>::answering(|who| {
            who.id() == "user-42" || who.get("country") == Some(&json!("SE"))
        });
        assert!(flag.get(&Who::new("user-42")).await.unwrap());
        assert!(
            flag.get(&Who::new("user-1").with("country", "SE"))
                .await
                .unwrap()
        );
        assert!(!flag.get(&Who::new("user-1")).await.unwrap());
        let twice = flag
            .get(&Who::new("user-1").with("targetingKey", "user-2"))
            .await;
        assert!(
            twice
                .unwrap_err()
                .to_string()
                .ends_with("targetingKey is the id given to Who::new")
        );
    }
}
