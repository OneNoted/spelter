//! workers-rs formats some JavaScript errors with [`Debug`](https://github.com/cloudflare/workers-rs/blob/fcc2fae203cf6d3f9f1e074713772cfafc9793e5/worker/src/error.rs#L248-L255). wasm-bindgen
//! [includes the stack](https://github.com/wasm-bindgen/wasm-bindgen/blob/c93b8ae848d4d9e6beaeaf9516e18a7cadd818a2/crates/cli-support/src/js/mod.rs#L7179-L7181), which can expose build paths and runtime internals.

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
// both message and cause.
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

pub(crate) fn kv(error: ::worker::kv::KvError) -> spelter::Error {
    match error {
        ::worker::kv::KvError::JavaScript(value) => spelter::Error::msg(message(&value)),
        other => spelter::Error::msg(other.to_string()),
    }
}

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

#[cfg(not(spelter_function))]
pub(crate) fn changed(step: &str, ran_by: &str, another: &str) -> spelter::Error {
    spelter::Error::conflict(format!(
        "{step} was changed after {ran_by} ran it. Put it back as it was, and add another {another} for the change"
    ))
}
