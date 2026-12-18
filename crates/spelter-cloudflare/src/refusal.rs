//! What a handler is told when a binding refuses a call: the message the
//! service gave, as a JavaScript Worker reads it in `error.message`.
//!
//! workers-rs writes some JavaScript errors with their `Debug` form, which
//! carries the stack: the paths of the module on the machine that built
//! it, and the runtime's internals. A handler sees none of that, and a
//! form in memory can give the same words.

use ::worker::js_sys;
use ::worker::wasm_bindgen::JsValue;

fn property(value: &JsValue, key: &str) -> Option<JsValue> {
    js_sys::Reflect::get(value, &key.into())
        .ok()
        .filter(|v| !v.is_null_or_undefined())
}

fn detail(value: &JsValue) -> Option<String> {
    value
        .as_string()
        .or_else(|| value.as_f64().map(|n| n.to_string()))
        .or_else(|| value.as_bool().map(|b| b.to_string()))
        .or_else(|| property(value, "message")?.as_string())
        .map(|mut text| {
            if let Some(stack) = text.find("\n    at ") {
                text.truncate(stack);
            }
            text
        })
}

// https://developers.cloudflare.com/d1/observability/debug-d1/ describes
// both message and cause. Read only diagnostic fields, never the stack.
pub fn message(value: &JsValue) -> String {
    let mut text = detail(value).unwrap_or_default();
    for key in ["cause", "code"] {
        if let Some(extra) = property(value, key).and_then(|v| detail(&v))
            && !text.contains(&extra)
        {
            if !text.is_empty() {
                text.push_str(": ");
            }
            text.push_str(&extra);
        }
    }
    if text.is_empty() {
        return "the binding failed without a message".into();
    }
    text
}

/// A refusal from a KV binding.
pub(crate) fn kv(error: ::worker::kv::KvError) -> spelter::Error {
    match error {
        ::worker::kv::KvError::JavaScript(value) => spelter::Error::msg(message(&value)),
        other => spelter::Error::msg(other.to_string()),
    }
}

/// A refusal from any other binding.
pub(crate) fn worker(error: ::worker::Error) -> spelter::Error {
    match error {
        ::worker::Error::KvError(error) => kv(error),
        ::worker::Error::D1(error) => {
            let thrown: &js_sys::Error = error.as_ref();
            spelter::Error::msg(message(thrown.as_ref()))
        }
        ::worker::Error::UnknownJsError { .. }
        | ::worker::Error::JsError(_)
        | ::worker::Error::Internal(_) => spelter::Error::msg(message(&error.to_js_value())),
        other => spelter::Error::from(other),
    }
}
