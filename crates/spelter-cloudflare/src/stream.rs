//! Bytes and options in and out of bindings that take JavaScript's.

use ::worker::js_sys::{JSON, Promise, Uint8Array};
use ::worker::wasm_bindgen_futures::JsFuture;
use bytes::Bytes;
use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::worker::Body;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = Response)]
    type Held;

    #[wasm_bindgen(constructor, js_class = "Response")]
    fn new(body: &JsValue) -> Held;

    #[wasm_bindgen(method, getter)]
    fn body(this: &Held) -> JsValue;

    #[wasm_bindgen(method, js_name = arrayBuffer)]
    fn array_buffer(this: &Held) -> Promise;
}

/// The bytes are let go of here, so they are not held twice.
pub(crate) fn of(bytes: Bytes) -> JsValue {
    let copied = Uint8Array::from(&bytes[..]);
    drop(bytes);
    Held::new(&copied).body()
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = IdentityTransformStream)]
    type Piped;

    #[wasm_bindgen(constructor, js_class = "IdentityTransformStream")]
    fn new() -> Piped;
}

/// The body as the kind of stream a request of Cloudflare's has. The chunks of
/// one that is streamed in do not come into the module.
pub(crate) fn body(body: Body) -> JsValue {
    match body.into_stream() {
        Ok(None) => of(Bytes::new()),
        Ok(Some(stream)) => stream.pipe_through(Piped::new().unchecked_ref()).into(),
        Err(bytes) => of(bytes),
    }
}

pub(crate) async fn read(stream: &JsValue) -> spelter::Result<Bytes> {
    let buffer = settled(Ok(Held::new(stream).array_buffer())).await?;
    Ok(Uint8Array::new(&buffer).to_vec().into())
}

pub(crate) fn object(options: &Value) -> spelter::Result<JsValue> {
    said(JSON::parse(&options.to_string()))
}

pub(crate) fn said<T>(result: Result<T, JsValue>) -> spelter::Result<T> {
    result.map_err(|error| spelter::Error::msg(crate::refusal::message(&error)))
}

pub(crate) async fn settled(started: Result<Promise, JsValue>) -> spelter::Result<JsValue> {
    said(JsFuture::from(said(started)?).await)
}
