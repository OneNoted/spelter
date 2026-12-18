//! What a handler is told when a binding refuses a call: the message the
//! service gave, as a JavaScript Worker reads it in `error.message`.
//!
//! workers-rs writes some JavaScript errors with their `Debug` form, which
//! carries the stack: the paths of the module on the machine that built
//! it, and the runtime's internals. A handler sees none of that, and a
//! form in memory can give the same words.

use ::worker::js_sys;
use ::worker::wasm_bindgen::{JsCast, JsValue};

/// The `message` of a thrown JavaScript value.
fn message(value: &JsValue) -> String {
    if let Some(error) = value.dyn_ref::<js_sys::Error>() {
        return String::from(error.message());
    }
    value.as_string().unwrap_or_else(|| format!("{value:?}"))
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
            spelter::Error::msg(String::from(thrown.message()))
        }
        ::worker::Error::UnknownJsError { message, .. } => spelter::Error::msg(message),
        ::worker::Error::JsError(message) => spelter::Error::msg(message),
        ::worker::Error::Internal(value) => spelter::Error::msg(message(&value)),
        other => spelter::Error::from(other),
    }
}
