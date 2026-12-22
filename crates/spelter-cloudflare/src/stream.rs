//! Options in and answers out of bindings that take JavaScript's.

use ::worker::js_sys::{JSON, Promise};
use ::worker::wasm_bindgen_futures::JsFuture;
use serde_json::Value;
use wasm_bindgen::JsValue;

pub(crate) fn object(options: &Value) -> spelter::Result<JsValue> {
    said(JSON::parse(&options.to_string()))
}

pub(crate) fn said<T>(result: Result<T, JsValue>) -> spelter::Result<T> {
    result.map_err(|error| spelter::Error::msg(crate::refusal::message(&error)))
}

pub(crate) async fn settled(started: Result<Promise, JsValue>) -> spelter::Result<JsValue> {
    said(JsFuture::from(said(started)?).await)
}
