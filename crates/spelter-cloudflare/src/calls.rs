use std::future::Future;

use ::worker::wasm_bindgen_futures::JsFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::wasm_bindgen;

pub(crate) mod finite;

// The classes from `durable()` and `entrypoint()` in entry.mjs answer calls with one public method, which Workers RPC exposes.
// https://developers.cloudflare.com/workers/runtime-apis/rpc/
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(extends = ::worker::js_sys::Object)]
    #[derive(Clone)]
    pub(crate) type Rpc;

    #[wasm_bindgen(method, catch, js_name = spelterCall)]
    fn spelter_call(
        this: &Rpc,
        name: &str,
        arguments: &str,
        build: Option<String>,
    ) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
}

#[cfg(all(feature = "testing", not(spelter_function)))]
pub(crate) type Answer = std::sync::Arc<
    dyn Fn(
        &'static str,
        String,
    ) -> spelter::futures::future::LocalBoxFuture<'static, spelter::Result<String>>,
>;

pub(crate) enum Wire {
    Live(Rpc, Option<String>),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(Answer),
}

impl Wire {
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub(crate) fn answering(
        answer: impl Fn(
            &'static str,
            String,
        )
            -> spelter::futures::future::LocalBoxFuture<'static, spelter::Result<String>>
        + 'static,
    ) -> Self {
        Wire::Answering(std::sync::Arc::new(answer))
    }

    fn build(&self) -> Option<&str> {
        match self {
            Wire::Live(_, build) => build.as_deref(),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Wire::Answering(_) => None,
        }
    }

    async fn call(
        &self,
        subject: &str,
        name: &'static str,
        arguments: String,
    ) -> spelter::Result<String> {
        match self {
            Wire::Live(rpc, build) => {
                let thrown = |error: JsValue| {
                    unanswered(
                        subject,
                        crate::refusal::worker(::worker::Error::from(error)),
                    )
                };
                let promise = rpc.spelter_call(name, &arguments, build.clone());
                let promise = promise.map_err(thrown)?;
                let reply = JsFuture::from(promise).await.map_err(thrown)?;
                reply.as_string().ok_or_else(|| {
                    spelter::Error::not_ready(format!(
                        "{subject} answered the call {name} with no text: {SKEW}"
                    ))
                })
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Wire::Answering(answer) => answer(name, arguments).await,
        }
    }
}

fn unanswered(subject: &str, error: spelter::Error) -> spelter::Error {
    match error.to_string().contains("spelterCall") {
        true => spelter::Error::not_ready(format!("{subject} answers no calls: {SKEW}")),
        false => error,
    }
}

const SKEW: &str = "it can run the code of another deploy for a short while after a deploy";

fn mismatch(same: bool, what: String) -> spelter::Error {
    match same {
        true => spelter::Error::msg(format!(
            "{what}, though the caller runs the same build, so this is a defect and not a rollout"
        )),
        false => spelter::Error::not_ready(format!(
            "{what}: the two sides run the code of two deploys, as they can for a short while after a deploy"
        )),
    }
}

fn kind_name(kind: spelter::ErrorKind) -> &'static str {
    match kind {
        spelter::ErrorKind::NotFound => "not_found",
        spelter::ErrorKind::Conflict => "conflict",
        spelter::ErrorKind::NotReady => "not_ready",
        spelter::ErrorKind::Invalid => "invalid",
        _ => "other",
    }
}

pub enum Outcome {
    Answered(String),
    Failed(spelter::Error),
    Unwritable(&'static str),
    Changed { ours: &'static str, theirs: String },
    Unknown,
    Unread(String),
}

/// Reads what a caller sent: the call's shape as its build has it on the first
/// line, then its arguments in order.
pub fn arguments<T: DeserializeOwned>(
    text: &str,
    ours: &'static str,
) -> std::result::Result<T, Outcome> {
    let (theirs, arguments) = text.split_once('\n').unwrap_or(("", text));
    if theirs != ours {
        return Err(Outcome::Changed {
            ours,
            theirs: theirs.to_owned(),
        });
    }
    serde_json::from_str(arguments).map_err(|error| Outcome::Unread(error.to_string()))
}

pub fn answer<T: Serialize>(answer: spelter::Result<T>) -> Outcome {
    match answer {
        Ok(answer) => match finite::unwritable(&answer) {
            Some(why) => Outcome::Unwritable(why),
            None => match serde_json::to_string(&answer) {
                Ok(answer) => Outcome::Answered(answer),
                Err(error) => Outcome::Failed(error.into()),
            },
        },
        Err(error) => Outcome::Failed(error),
    }
}

#[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
pub(crate) fn reply(
    subject: &str,
    name: &str,
    (ours, theirs): (Option<&str>, Option<&str>),
    outcome: Outcome,
) -> String {
    let same = ours == theirs;
    let refused = |error: spelter::Error| {
        let error =
            serde_json::json!({"kind": kind_name(error.kind()), "message": error.to_string()});
        serde_json::json!({ "error": error }).to_string()
    };
    let reply = match outcome {
        Outcome::Answered(answer) => format!("{{\"ok\":{answer}}}"),
        Outcome::Failed(error) => refused(error),
        Outcome::Unwritable(why) => refused(spelter::Error::invalid(format!(
            "the call {name} of {subject} cannot send its answer: it holds {why}"
        ))),
        Outcome::Changed { ours, theirs } => refused(mismatch(
            same,
            format!(
                "{subject} takes the call {name} as `{ours}`, and the caller sends it as `{theirs}`"
            ),
        )),
        Outcome::Unknown => refused(mismatch(same, format!("{subject} answers no call {name}"))),
        Outcome::Unread(error) => refused(mismatch(
            same,
            format!("{subject} cannot read the arguments of the call {name} ({error})"),
        )),
    };
    format!(
        "{{\"build\":{},\"reply\":{reply}}}",
        serde_json::json!(ours)
    )
}

pub(crate) fn read<T: DeserializeOwned>(
    subject: &str,
    name: &str,
    ours: Option<&str>,
    reply: &str,
) -> spelter::Result<T> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Reply<T> {
        Ok(T),
        Error { kind: String, message: String },
    }
    #[derive(serde::Deserialize)]
    struct Envelope<T> {
        reply: Reply<T>,
    }
    #[derive(serde::Deserialize)]
    struct Build {
        build: Option<String>,
    }
    match serde_json::from_str(reply) {
        Ok(Envelope {
            reply: Reply::Ok(answer),
        }) => Ok(answer),
        Ok(Envelope {
            reply: Reply::Error { kind, message },
        }) => {
            let kind = [
                spelter::ErrorKind::NotFound,
                spelter::ErrorKind::Conflict,
                spelter::ErrorKind::NotReady,
                spelter::ErrorKind::Invalid,
            ]
            .into_iter()
            .find(|known| kind_name(*known) == kind)
            .unwrap_or_default();
            Err(spelter::Error::new(kind, message))
        }
        Err(error) => {
            let theirs = serde_json::from_str::<Build>(reply).ok();
            let same = theirs.is_some_and(|theirs| theirs.build.as_deref() == ours);
            Err(mismatch(
                same,
                format!("the answer of {subject} to the call {name} cannot be read ({error})"),
            ))
        }
    }
}

pub(crate) fn send<'a, A: Serialize, T: DeserializeOwned>(
    wire: &'a Wire,
    subject: String,
    (name, shape): (&'static str, &'static str),
    arguments: A,
) -> impl Future<Output = spelter::Result<T>> + use<'a, A, T> {
    let arguments = match finite::unwritable(&arguments) {
        None => serde_json::to_string(&arguments)
            .map(|arguments| format!("{shape}\n{arguments}"))
            .map_err(spelter::Error::from),
        Some(why) => Err(spelter::Error::invalid(format!(
            "the call {name} of {subject} cannot send its arguments: they hold {why}"
        ))),
    };
    async move {
        let reply = wire.call(&subject, name, arguments?).await?;
        read(&subject, name, wire.build(), &reply)
    }
}

#[cfg(not(spelter_function))]
thread_local! {
    static CALLING: std::cell::RefCell<Option<Vec<(String, String)>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn record(_binding: &str, _subject: impl FnOnce() -> String) {
    #[cfg(not(spelter_function))]
    CALLING.with_borrow_mut(|calling| {
        if let Some(calling) = calling {
            calling.push((_binding.to_owned(), _subject()));
        }
    });
}

#[cfg(not(spelter_function))]
pub(crate) fn calling<T>(given: impl FnOnce() -> T) -> (T, Vec<(String, String)>) {
    CALLING.with_borrow_mut(|calling| *calling = Some(Vec::new()));
    let given = given();
    (
        given,
        CALLING.with_borrow_mut(Option::take).unwrap_or_default(),
    )
}

// Durable Object stubs and service bindings support RPC from this compatibility date, on the Worker that holds them.
// https://developers.cloudflare.com/workers/configuration/compatibility-flags/
#[cfg(not(spelter_function))]
const RPC: &str = "2024-04-03";

#[cfg(not(spelter_function))]
pub(crate) fn too_early(
    calling: &[(String, String)],
    date: &str,
    flags: &[String],
) -> Option<String> {
    let (binding, subject) = calling.first()?;
    let flag = |name: &str| flags.iter().any(|flag| flag == name);
    if flag("no_rpc") {
        return Some(format!(
            "the binding {binding} makes calls to {subject}, which need RPC, and the Worker turns it off with the compatibility flag no_rpc: remove that flag"
        ));
    }
    (date < RPC && !flag("rpc")).then(|| format!(
        "the binding {binding} makes calls to {subject}, which need a compatibility date of {RPC} or later, and the Worker has {date}: write .compatibility_date(\"{RPC}\") or a later date, or turn RPC on with .compatibility_flags([\"rpc\"])"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUBJECTS: [&str; 2] = [
        "the Durable Object class Room",
        "the Worker entrypoint Accounts",
    ];

    #[test]
    fn a_call_one_side_cannot_follow_is_a_rollout_only_between_two_builds() {
        let ours = Some("one");
        for subject in SUBJECTS {
            let unknown = |builds| {
                let reply = reply(subject, "shout", builds, Outcome::Unknown);
                read::<()>(subject, "shout", ours, &reply).unwrap_err()
            };
            let defect = unknown((ours, ours));
            assert_eq!(defect.kind(), spelter::ErrorKind::Other);
            assert_eq!(
                defect.to_string(),
                format!(
                    "{subject} answers no call shout, though the caller runs the same build, so this is a defect and not a rollout"
                )
            );
            let rollout = unknown((Some("two"), ours));
            assert_eq!(rollout.kind(), spelter::ErrorKind::NotReady);
            assert_eq!(
                rollout.to_string(),
                format!(
                    "{subject} answers no call shout: the two sides run the code of two deploys, as they can for a short while after a deploy"
                )
            );
            let defect = reply(subject, "say", (ours, ours), answer(Ok("three")));
            let defect = read::<u64>(subject, "say", ours, &defect).unwrap_err();
            assert_eq!(defect.kind(), spelter::ErrorKind::Other);
            let unread = format!("the answer of {subject} to the call say cannot be read (");
            assert!(defect.to_string().starts_with(&unread), "{defect}");
            let rollout = reply(subject, "say", (Some("two"), ours), answer(Ok("three")));
            let rollout = read::<u64>(subject, "say", ours, &rollout).unwrap_err();
            assert_eq!(rollout.kind(), spelter::ErrorKind::NotReady);
            assert!(rollout.to_string().ends_with(
                "): the two sides run the code of two deploys, as they can for a short while after a deploy"
            ));
            let unread = "say(line: String) -> ()\n[3]";
            let unread = arguments::<(String,)>(unread, "say(line: String) -> ()")
                .err()
                .unwrap();
            let unread = reply(subject, "say", (ours, ours), unread);
            let unread = read::<()>(subject, "say", ours, &unread).unwrap_err();
            let said = format!("{subject} cannot read the arguments of the call say (");
            assert!(unread.to_string().starts_with(&said), "{unread}");
            assert_eq!(unread.kind(), spelter::ErrorKind::Other);
            let infinite = reply(subject, "say", (ours, ours), answer(Ok(f64::NAN)));
            let infinite = read::<f64>(subject, "say", ours, &infinite).unwrap_err();
            assert_eq!(infinite.kind(), spelter::ErrorKind::Invalid);
            assert_eq!(
                infinite.to_string(),
                format!(
                    "the call say of {subject} cannot send its answer: it holds a number that is not finite, which JSON cannot carry"
                )
            );
        }
    }

    #[test]
    fn a_callee_without_the_call_method_runs_another_deploy() {
        let missing = "The RPC receiver does not implement the method \"spelterCall\".";
        for subject in SUBJECTS {
            let read = unanswered(subject, spelter::Error::msg(missing));
            assert_eq!(read.kind(), spelter::ErrorKind::NotReady);
            assert_eq!(
                read.to_string(),
                format!(
                    "{subject} answers no calls: it can run the code of another deploy for a short while after a deploy"
                )
            );
        }
        let other = unanswered(
            SUBJECTS[1],
            spelter::Error::msg("internal error; reference = 1"),
        );
        assert_eq!(
            (other.kind(), other.to_string()),
            (
                spelter::ErrorKind::Other,
                "internal error; reference = 1".to_owned()
            )
        );
    }

    #[test]
    fn a_call_whose_shape_changed_is_a_rollout_only_between_two_builds() {
        let ours = "move(from: String, to: String) -> ()";
        let sent = "move(to: String, from: String) -> ()\n[\"a\", \"b\"]";
        let changed = arguments::<(String, String)>(sent, ours).err().unwrap();
        let subject = SUBJECTS[1];
        let rollout = reply(subject, "move", (Some("two"), Some("one")), changed);
        let rollout = read::<()>(subject, "move", Some("one"), &rollout).unwrap_err();
        assert_eq!(rollout.kind(), spelter::ErrorKind::NotReady);
        assert_eq!(
            rollout.to_string(),
            "the Worker entrypoint Accounts takes the call move as `move(from: String, to: String) -> ()`, and the caller sends it as `move(to: String, from: String) -> ()`: the two sides run the code of two deploys, as they can for a short while after a deploy"
        );
        let same = "move(from: String, to: String) -> ()\n[\"a\", \"b\"]";
        let read = arguments::<(String, String)>(same, ours).ok().unwrap();
        assert_eq!(read, ("a".to_owned(), "b".to_owned()));
    }

    #[test]
    fn a_reply_reads_back_as_the_answer_or_the_error_with_its_kind() {
        let subject = SUBJECTS[0];
        let answered = reply(subject, "said", (None, None), answer(Ok(["a", "b"])));
        let lines: Vec<String> = read(subject, "said", None, &answered).unwrap();
        assert_eq!(lines, ["a", "b"]);
        let closed = spelter::Error::conflict("the room is closed");
        let refused = reply(subject, "said", (None, None), Outcome::Failed(closed));
        let refused = read::<Vec<String>>(subject, "said", None, &refused).unwrap_err();
        assert_eq!(refused.kind(), spelter::ErrorKind::Conflict);
        assert_eq!(refused.to_string(), "the room is closed");
        let older = r#"{"build": "one", "reply": {"ok": "three"}}"#;
        let older = read::<u64>(subject, "say", Some("two"), older).unwrap_err();
        assert_eq!(older.kind(), spelter::ErrorKind::NotReady);
        let before = read::<u64>(subject, "say", Some("two"), r#"{"ok": 3}"#).unwrap_err();
        assert_eq!(before.kind(), spelter::ErrorKind::NotReady);
    }

    #[test]
    fn a_binding_that_makes_calls_needs_rpc_from_its_date_or_its_flags() {
        let flags = |flags: &[&str]| {
            flags
                .iter()
                .map(|flag| flag.to_string())
                .collect::<Vec<_>>()
        };
        for subject in SUBJECTS {
            let calling = [("API_ACCOUNTS".to_owned(), subject.to_owned())];
            assert_eq!(too_early(&calling, "2024-04-03", &[]), None);
            assert_eq!(
                too_early(&calling, "2024-04-02", &[]).unwrap(),
                format!(
                    "the binding API_ACCOUNTS makes calls to {subject}, which need a compatibility date of 2024-04-03 or later, and the Worker has 2024-04-02: write .compatibility_date(\"2024-04-03\") or a later date, or turn RPC on with .compatibility_flags([\"rpc\"])"
                )
            );
            assert_eq!(too_early(&calling, "2024-04-02", &flags(&["rpc"])), None);
            assert_eq!(
                too_early(&calling, "2026-10-01", &flags(&["nodejs_compat", "no_rpc"])).unwrap(),
                format!(
                    "the binding API_ACCOUNTS makes calls to {subject}, which need RPC, and the Worker turns it off with the compatibility flag no_rpc: remove that flag"
                )
            );
            assert_eq!(too_early(&[], "2024-04-02", &flags(&["no_rpc"])), None);
        }
    }
}
