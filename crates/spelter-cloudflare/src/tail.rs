//! Tail Workers: a Worker that is handed what happened in other Workers.
//!
//! A Worker names its consumer with
//! [`Draft::tailed_by`](crate::worker::Draft::tailed_by), and a consumer is a
//! Worker with a handler that takes [`Events`]. Cloudflare hands it [each
//! invocation of the other Worker](https://developers.cloudflare.com/workers/observability/logs/tail-workers/)
//! once it has ended: how it went, what it logged and what it threw.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{analytics, tail, worker::{Request, Response, Worker}};
//!
//! declare! {
//!     pub Watch: Worker<()> = Worker::new("Watch").handler(watch);
//!     pub Api: Worker<()> = Worker::new("Api").handler(fetch).tailed_by::<Watch>();
//! }
//!
//! async fn fetch(_: &(), _: Request) -> Result<Response> {
//!     Ok(Response::ok("hello"))
//! }
//!
//! async fn watch(_: &(), events: tail::Events) -> Result<()> {
//!     for run in events {
//!         for thrown in &run.exceptions {
//!             spelter_cloudflare::log!("{}: {} {}", run.worker, thrown.name, thrown.message);
//!         }
//!     }
//!     Ok(())
//! }
//! ```

use std::collections::BTreeMap;

use serde_json::Value;
use spelter::prelude::*;
use spelter::{Bindings, Given};
#[cfg(not(spelter_function))]
use spelter::{Grant, Input, StackInfo};
use wasm_bindgen::{JsCast, JsValue};

use crate::worker::{Answer, Respond, Trigger, Worker, slot};

/// What ended in the Workers this one is the consumer of, in one delivery.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Events(pub Vec<Invocation>);

impl IntoIterator for Events {
    type Item = Invocation;
    type IntoIter = std::vec::IntoIter<Invocation>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// One run of a Worker, as [`TraceItem`](https://github.com/cloudflare/workerd/blob/main/src/workerd/api/trace.h)
/// describes it. A run in a Durable Object is one of its own. Times are
/// milliseconds since the Unix epoch. Where a part of it does not read, the
/// reason stands in its place, and the rest is there.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Invocation {
    /// The script's name on Cloudflare, such as `web-api-prod-…`. Empty in
    /// local Wrangler.
    pub worker: String,
    /// The class or entrypoint that ran. `None` for the Worker's own handlers.
    pub entrypoint: Option<String>,
    pub durable_object_id: Option<String>,
    /// The ID of the version that ran.
    pub version: Option<String>,
    /// `stateless`, `durableObject` or another word of Cloudflare's.
    pub execution_model: String,
    pub cause: Cause,
    pub outcome: Outcome,
    pub at: f64,
    pub logs: Vec<Log>,
    pub exceptions: Vec<Exception>,
    pub cpu_ms: f64,
    pub wall_ms: f64,
    /// Cloudflare left logs out, since there were too many.
    pub truncated: bool,
}

/// What started an [`Invocation`].
#[derive(Clone, Debug, PartialEq)]
pub enum Cause {
    Request(Request),
    /// A call to a Durable Object or an entrypoint. A call Spelter makes has
    /// the method `spelterCall`.
    Call {
        method: String,
    },
    Queue {
        /// The queue's name on Cloudflare.
        queue: String,
        messages: u64,
    },
    Cron {
        cron: String,
        due: f64,
    },
    Alarm {
        due: f64,
    },
    /// Anything else, as Cloudflare describes it: a WebSocket message, an
    /// email, or what is new since. `Null` when it says nothing.
    Other(Value),
}

impl Default for Cause {
    fn default() -> Self {
        Cause::Other(Value::Null)
    }
}

/// A request as a consumer sees it. Cloudflare writes `REDACTED` for the
/// parts of the URL and the headers that [look like a credential](https://developers.cloudflare.com/workers/runtime-apis/handlers/tail/#tailrequest),
/// which is a guess that can miss one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Request {
    pub method: String,
    pub url: String,
    /// By lowercase name.
    pub headers: BTreeMap<String, String>,
    /// Of the response. `None` when the Worker answered nothing.
    pub status: Option<u16>,
    raw: Option<Raw>,
}

#[derive(Clone, PartialEq)]
struct Raw(JsValue);

impl std::fmt::Debug for Raw {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("..")
    }
}

impl Request {
    /// For a native test.
    pub fn new(method: &str, url: &str, status: u16) -> Self {
        Request {
            method: method.to_owned(),
            url: url.to_owned(),
            status: Some(status),
            ..Request::default()
        }
    }

    /// The request with every credential and token it carried, in its URL and
    /// its headers. In a native test, the request as it is.
    pub fn unredacted(&self) -> spelter::Result<Request> {
        let Some(Raw(raw)) = &self.raw else {
            return Ok(self.clone());
        };
        let method = crate::js(::worker::js_sys::Reflect::get(raw, &"getUnredacted".into()))?;
        let method = ::worker::js_sys::Function::from(method);
        let request = plain(&crate::js(method.call0(raw))?)?;
        Ok(Request {
            raw: self.raw.clone(),
            ..Request::read(&request, self.status)
        })
    }

    fn read(request: &Value, status: Option<u16>) -> Request {
        let headers = request["headers"].as_object().into_iter().flatten();
        Request {
            method: text(&request["method"]),
            url: text(&request["url"]),
            headers: headers
                .map(|(name, value)| (name.clone(), text(value)))
                .collect(),
            status,
            raw: None,
        }
    }
}

/// How an [`Invocation`] ended, which is [not the status of its response](https://developers.cloudflare.com/workers/runtime-apis/handlers/tail/#tailitems).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Outcome {
    #[default]
    Ok,
    Exception,
    ExceededCpu,
    ExceededMemory,
    /// The client left before it ended.
    Canceled,
    ResponseStreamDisconnected,
    ScriptNotFound,
    /// Another of [the runtime's words](https://github.com/cloudflare/workerd/blob/main/src/workerd/io/outcome.capnp),
    /// such as `internalError`, or one that is new.
    Other(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Level {
    Debug,
    Info,
    #[default]
    Log,
    Warn,
    Error,
    Other(String),
}

/// One line written with [`log!`](crate::log) or `console`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Log {
    pub level: Level,
    pub at: f64,
    /// Each argument of the call.
    pub values: Vec<Value>,
}

impl std::fmt::Display for Log {
    /// The values with a space between them, text without quotes.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, value) in self.values.iter().enumerate() {
            let space = if index == 0 { "" } else { " " };
            match value {
                Value::Null => write!(f, "{space}null")?,
                value => write!(f, "{space}{}", text(value))?,
            }
        }
        Ok(())
    }
}

/// An error nothing in the Worker caught.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exception {
    pub name: String,
    pub message: String,
    pub stack: Option<String>,
    pub at: f64,
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or_default()
}

fn plain(value: &JsValue) -> spelter::Result<Value> {
    let json = crate::js(::worker::js_sys::JSON::stringify(value))?;
    let Some(json) = json.as_string() else {
        return Ok(Value::Null);
    };
    Ok(serde_json::from_str(&whole(&json))?)
}

// JSON.stringify writes half of a surrogate pair, as in an emoji cut in two, as an escape
// that no Rust text can hold.
// https://tc39.es/ecma262/#sec-quotejsonstring
fn whole(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut rest = json;
    while let Some(at) = rest.find('\\') {
        let (before, escape) = rest.split_at(at);
        let half = escape.starts_with("\\ud");
        let (escaped, after) = escape.split_at(if half { 6 } else { 2 });
        out.push_str(before);
        out.push_str(if half { "\\ufffd" } else { escaped });
        rest = after;
    }
    out + rest
}

fn get(of: &JsValue, name: &JsValue) -> JsValue {
    ::worker::js_sys::Reflect::get(of, name).unwrap_or_default()
}

/// The value, with the reason in place of each part that does not read. `depth`
/// says how far down to look for the parts that do.
fn readable(value: &JsValue, depth: u8) -> Value {
    use ::worker::js_sys::{Array, Object};
    let error = match plain(value) {
        Ok(value) => return value,
        Err(error) => error,
    };
    if depth > 0 && Array::is_array(value) {
        let parts = Array::from(value);
        return parts
            .iter()
            .map(|part| readable(&part, depth - 1))
            .collect();
    }
    if depth > 0 && value.is_object() {
        let object: &Object = value.unchecked_ref();
        let names = Object::keys(object);
        let parts = names.iter().map(|name| {
            let part = readable(&get(value, &name), depth - 1);
            (name.as_string().unwrap_or_default(), part)
        });
        return Value::Object(parts.collect());
    }
    Value::String(format!("could not be read: {error}"))
}

/// As far as one value of a line in the logs of an invocation.
const A_LOGGED_VALUE: u8 = 4;

impl Events {
    #[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
    pub(crate) fn new(events: &::worker::js_sys::Array) -> Events {
        let read = events.iter().map(|event| {
            let mut run = Invocation::read(&readable(&event, A_LOGGED_VALUE));
            if let Cause::Request(request) = &mut run.cause {
                let raw = get(&get(&event, &"event".into()), &"request".into());
                request.raw = Some(Raw(raw));
            }
            run
        });
        Events(read.collect())
    }
}

impl Invocation {
    /// For a native test, which sets the fields it reads.
    pub fn new(worker: &str, cause: Cause) -> Self {
        Invocation {
            worker: worker.to_owned(),
            cause,
            ..Invocation::default()
        }
    }

    fn read(item: &Value) -> Invocation {
        let list = |name: &str| item[name].as_array().into_iter().flatten();
        let optional = |value: &Value| value.as_str().map(str::to_owned);
        Invocation {
            worker: text(&item["scriptName"]),
            entrypoint: optional(&item["entrypoint"]).filter(|name| name != "default"),
            durable_object_id: optional(&item["durableObjectId"]),
            version: optional(&item["scriptVersion"]["id"]),
            execution_model: text(&item["executionModel"]),
            cause: Cause::read(&item["event"]),
            outcome: match text(&item["outcome"]).as_str() {
                "ok" => Outcome::Ok,
                "exception" => Outcome::Exception,
                "exceededCpu" => Outcome::ExceededCpu,
                "exceededMemory" => Outcome::ExceededMemory,
                "canceled" => Outcome::Canceled,
                "responseStreamDisconnected" => Outcome::ResponseStreamDisconnected,
                "scriptNotFound" => Outcome::ScriptNotFound,
                other => Outcome::Other(other.to_owned()),
            },
            at: number(&item["eventTimestamp"]),
            logs: list("logs")
                .map(|log| Log {
                    level: match text(&log["level"]).as_str() {
                        "debug" => Level::Debug,
                        "info" => Level::Info,
                        "log" => Level::Log,
                        "warn" => Level::Warn,
                        "error" => Level::Error,
                        other => Level::Other(other.to_owned()),
                    },
                    at: number(&log["timestamp"]),
                    values: match &log["message"] {
                        Value::Array(values) => values.clone(),
                        one => vec![one.clone()],
                    },
                })
                .collect(),
            exceptions: list("exceptions")
                .map(|thrown| Exception {
                    name: text(&thrown["name"]),
                    message: text(&thrown["message"]),
                    stack: optional(&thrown["stack"]),
                    at: number(&thrown["timestamp"]),
                })
                .collect(),
            cpu_ms: number(&item["cpuTime"]),
            wall_ms: number(&item["wallTime"]),
            truncated: item["truncated"] == true,
        }
    }
}

impl Cause {
    // The shape says which event it is, since no field names it.
    // https://github.com/cloudflare/workerd/blob/main/src/workerd/api/trace.h
    fn read(event: &Value) -> Cause {
        let status = event["response"]["status"].as_u64();
        let due = || match &event["scheduledTime"] {
            Value::String(date) => ::worker::js_sys::Date::parse(date),
            time => number(time),
        };
        let word = |name: &str| event[name].as_str().map(str::to_owned);
        if event["request"].is_object() {
            let status = status.and_then(|status| status.try_into().ok());
            Cause::Request(Request::read(&event["request"], status))
        } else if let Some(method) = word("rpcMethod") {
            Cause::Call { method }
        } else if let (Some(queue), Some(messages)) = (word("queue"), event["batchSize"].as_u64()) {
            Cause::Queue { queue, messages }
        } else if let Some(cron) = word("cron") {
            Cause::Cron { cron, due: due() }
        } else if !event["scheduledTime"].is_null() {
            Cause::Alarm { due: due() }
        } else {
            Cause::Other(event.clone())
        }
    }
}

impl Trigger for Events {
    type Slot = slot::Tail;
    type Out = ();

    fn attach<B: 'static>(worker: &mut Worker<B>, respond: Respond<B, Self, ()>) {
        worker.handlers.tail = Some(respond);
    }
}

impl Answer<Events> for spelter::Result<()> {
    fn answer(self) -> spelter::Result<()> {
        self
    }
}

#[cfg(not(spelter_function))]
const TAIL: &str = "Cloudflare.Worker.Tail";

/// A Worker named as a consumer, by its declared type.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct Consumer {
    path: &'static str,
    #[cfg(spelter_function)]
    resolve: fn(&Scope),
    #[cfg(not(spelter_function))]
    name: &'static str,
    #[cfg(not(spelter_function))]
    grant: fn(&Scope, &str) -> spelter::Result<Given>,
    #[cfg(not(spelter_function))]
    tailed_by: fn(&StackInfo) -> Vec<Consumer>,
}

/// A Worker made with `declare!`, which another can name as its consumer.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a declared Worker",
    label = "cannot be handed a Worker's events",
    note = "name the type `declare!` made for a Worker whose handler takes `tail::Events`"
)]
pub trait Watches: 'static {
    #[doc(hidden)]
    fn consumer() -> Consumer;
}

impl<W, B> Watches for W
where
    W: Declare<Resource = Worker<B>> + Default + 'static,
    B: Bindings<Worker>,
{
    fn consumer() -> Consumer {
        Consumer {
            path: std::any::type_name::<W>(),
            #[cfg(spelter_function)]
            resolve: |cx| drop(cx.resolve::<W>()),
            #[cfg(not(spelter_function))]
            name: crate::binding::declared_name::<W>(),
            #[cfg(not(spelter_function))]
            grant: grant::<W, B>,
            #[cfg(not(spelter_function))]
            tailed_by: |info| W::default().declare(info).tails,
        }
    }
}

impl Consumer {
    pub(crate) fn is(&self, other: &Consumer) -> bool {
        self.path == other.path
    }
}

/// The running Worker only declares them: naming one may be all that does.
#[cfg(spelter_function)]
pub(crate) fn given(cx: &Scope, _: &str, consumers: &[Consumer]) -> spelter::Result<Given> {
    consumers.iter().for_each(|consumer| (consumer.resolve)(cx));
    Ok(Given::default())
}

#[cfg(not(spelter_function))]
pub(crate) fn given(cx: &Scope, worker: &str, consumers: &[Consumer]) -> spelter::Result<Given> {
    if let Some(refusal) = circle(cx.info(), consumers, &mut Vec::new(), &mut Vec::new()) {
        return Err(spelter::Error::invalid(refusal));
    }
    let mut all = Given::default();
    for (index, consumer) in consumers.iter().enumerate() {
        let before = consumers[..index].iter();
        let field = match before.filter(|other| other.name == consumer.name).count() {
            0 => consumer.name.to_owned(),
            namesakes => format!("{}#{}", consumer.name, namesakes + 1),
        };
        all = all.join((consumer.grant)(cx, worker)?.nest(&field)?)?;
    }
    Ok(all)
}

/// The scripts a Worker's plan names, in order. `None` while one is not known.
#[cfg(not(spelter_function))]
pub(crate) fn consumers<L>(
    given: &BTreeMap<String, spelter_core::Given<L>>,
) -> Option<Vec<String>> {
    use spelter_core::Tree;
    let mut consumers = Vec::new();
    for entry in given.values().filter(|entry| entry.capability == TAIL) {
        let Tree::List(allowed) = &entry.allow else {
            return None;
        };
        for allowed in allowed {
            match allowed {
                Tree::Map(fields) => match fields.get("service") {
                    Some(Tree::String(service)) => consumers.push(service.clone()),
                    _ => return None,
                },
                _ => return None,
            }
        }
    }
    consumers.sort_unstable();
    Some(consumers)
}

/// Nothing where there is none, as in a stage recorded before there were any.
#[cfg(not(spelter_function))]
pub(crate) fn recorded(consumers: Vec<String>) -> Option<Vec<String>> {
    Some(consumers).filter(|consumers| !consumers.is_empty())
}

#[cfg(not(spelter_function))]
fn circle(
    info: &StackInfo,
    next: &[Consumer],
    path: &mut Vec<Consumer>,
    clear: &mut Vec<Consumer>,
) -> Option<String> {
    for consumer in next {
        if let Some(start) = path.iter().position(|seen| seen.is(consumer)) {
            let round: Vec<&str> = path[start..].iter().map(|worker| worker.name).collect();
            return Some(format!(
                "the Worker {} is tailed by {}, so each batch of events would cause another without end; remove one .tailed_by()",
                round[0],
                [&round[1..], &round[..1]]
                    .concat()
                    .join(", which is tailed by ")
            ));
        }
        if clear.iter().any(|seen| seen.is(consumer)) {
            continue;
        }
        path.push(*consumer);
        let found = circle(info, &(consumer.tailed_by)(info), path, clear);
        path.pop();
        if found.is_some() {
            return found;
        }
        clear.push(*consumer);
    }
    None
}

#[cfg(not(spelter_function))]
fn grant<W, B>(cx: &Scope, worker: &str) -> spelter::Result<Given>
where
    W: Declare<Resource = Worker<B>> + Default + 'static,
    B: Bindings<Worker>,
{
    let target = cx.resolve::<W>();
    let worker = worker.to_owned();
    cx.require(&target, "events", move |id, events| {
        let events = events.and_then(|events| events.as_array());
        let takes = events.is_some_and(|events| events.iter().any(|event| event == "tail"));
        (!takes).then(|| {
            format!(
                "the Worker {worker} is tailed by the Worker {id}, which has no handler for its events; give it one that takes tail::Events, or name a Worker that has one"
            )
        })
    });
    let fields = [
        ("type", Input::from("tail_consumer".to_owned()).erase()),
        ("service", Input::from(&target.name).erase()),
    ];
    Given::grant::<Worker, String>(
        cx,
        Grant::new(TAIL, String::new())
            .may("send its events to", &target)
            .allow(Input::fields(fields)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_invocation_reads_as_cloudflare_sent_it() {
        let run = Invocation::read(&json!({
            "wallTime": 34, "cpuTime": 2, "truncated": false, "executionModel": "durableObject",
            "outcome": "ok", "durableObjectId": "2b2a", "scriptVersion": {"id": "ffec"},
            "entrypoint": "Room", "scriptName": "web-api-prod-x", "diagnosticsChannelEvents": [],
            "exceptions": [{"timestamp": 3, "name": "TypeError", "message": "on purpose"}],
            "logs": [{"message": ["hello", {"a": 1}], "level": "warn", "timestamp": 2},
                     {"message": [null, "", "end"], "level": "log", "timestamp": 2}],
            "eventTimestamp": 1, "event": {"rpcMethod": "hi"},
        }));
        let method = "hi".to_owned();
        assert_eq!(run.cause, Cause::Call { method });
        assert_eq!((run.at, run.cpu_ms, run.wall_ms), (1.0, 2.0, 34.0));
        assert_eq!(run.durable_object_id.as_deref(), Some("2b2a"));
        assert_eq!(run.version.as_deref(), Some("ffec"));
        assert_eq!(run.entrypoint.as_deref(), Some("Room"));
        assert_eq!(run.logs[0].level, Level::Warn);
        assert_eq!(run.logs[0].to_string(), r#"hello {"a":1}"#);
        assert_eq!(run.logs[1].to_string(), "null  end");
        assert_eq!(run.exceptions[0].message, "on purpose");
        let cron = json!({"entrypoint": "default", "event": {"cron": "* * * * *"}});
        assert_eq!(Invocation::read(&cron).entrypoint, None);
    }

    #[test]
    fn a_consumer_two_others_share_is_looked_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOOKED: AtomicUsize = AtomicUsize::new(0);
        fn worker(path: &'static str, tailed_by: fn(&StackInfo) -> Vec<Consumer>) -> Consumer {
            Consumer {
                path,
                name: path,
                grant: |_, _| Ok(Given::default()),
                tailed_by,
            }
        }
        fn last(_: &StackInfo) -> Vec<Consumer> {
            LOOKED.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        }
        let both = |_: &StackInfo| vec![worker("last", last)];
        let next = [worker("left", both), worker("right", both)];
        let info = StackInfo {
            name: "web".to_owned(),
            stage: "prod".to_owned(),
        };
        assert_eq!(circle(&info, &next, &mut Vec::new(), &mut Vec::new()), None);
        assert_eq!(LOOKED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn half_an_emoji_reads_as_the_replacement_character_and_nothing_else_changes() {
        let said = r#"{"a\ud83d":["cut \udE00!","\\ud83d","\n\u0001\"é😀"]}"#;
        let read: Value = serde_json::from_str(&whole(said)).unwrap();
        let expected = json!({"a\u{fffd}": ["cut \u{fffd}!", "\\ud83d", "\n\u{1}\"é😀"]});
        assert_eq!(read, expected);
        let unread = "could not be read: no";
        let run = Invocation::read(&json!({"scriptName": "api", "event": unread}));
        assert_eq!(run.worker, "api");
        assert_eq!(run.cause, Cause::Other(unread.into()));
    }

    #[test]
    fn each_cause_is_told_by_its_shape_and_a_new_one_is_kept() {
        let request = json!({
            "request": {"method": "GET", "url": "https://a/REDACTED", "headers": {"cookie": "REDACTED"}},
            "response": {"status": 503},
        });
        let Cause::Request(request) = Cause::read(&request) else {
            panic!("a request")
        };
        assert_eq!(
            (request.method.as_str(), request.status),
            ("GET", Some(503))
        );
        assert_eq!(request.headers["cookie"], "REDACTED");
        assert_eq!(request.unredacted().unwrap(), request);
        let queue = Cause::read(&json!({"queue": "jobs", "batchSize": 3}));
        let jobs = "jobs".to_owned();
        assert_eq!(
            queue,
            Cause::Queue {
                queue: jobs,
                messages: 3
            }
        );
        let cron = Cause::read(&json!({"cron": "0 3 * * *", "scheduledTime": 5}));
        let nightly = "0 3 * * *".to_owned();
        assert_eq!(
            cron,
            Cause::Cron {
                cron: nightly,
                due: 5.0
            }
        );
        let alarm = Cause::read(&json!({"scheduledTime": 7}));
        assert_eq!(alarm, Cause::Alarm { due: 7.0 });
        let new = json!({"telepathy": true});
        assert_eq!(Cause::read(&new), Cause::Other(new));
        let odd = Invocation::read(&json!({"outcome": "abducted", "event": null}));
        assert_eq!(odd.outcome, Outcome::Other("abducted".to_owned()));
        assert_eq!(odd.cause, Cause::Other(Value::Null));
    }
}
