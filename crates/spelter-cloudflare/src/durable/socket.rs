use std::fmt;
use std::future::Future;
use std::rc::Rc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};

use ::worker::js_sys::{Function, Promise};
use ::worker::wasm_bindgen_futures::{JsFuture, future_to_promise};
use ::worker::worker_sys::{DurableObjectState, WebSocketRequestResponsePair};
use ::worker::{WebSocket, WebSocketPair, web_sys};

#[cfg(all(feature = "testing", not(spelter_function)))]
use super::Message;
use super::storage::{JsStorage, Steps};
use crate::container::{Container, Declared};
use crate::refusal;
use crate::worker::{Response, StatusCode};

/// What Cloudflare hands an object when it starts: its [database](State::sql)
/// and [keys](State::kv), its alarm, its ID, its WebSockets and its
/// [container](State::container). A clone is of the same object.
#[derive(Clone)]
pub struct State {
    pub(super) place: Place,
    pub(super) steps: Rc<Steps>,
    pub(super) container: Declared,
}

#[derive(Clone)]
pub(super) enum Place {
    Live(Rc<DurableObjectState>, JsStorage),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Rc<super::memory::Kept>),
}

pub(super) fn refused(error: JsValue) -> spelter::Error {
    spelter::Error::invalid(refusal::message(&error))
}

impl State {
    pub(crate) fn new(
        raw: DurableObjectState,
        container: Declared,
        (schema, has_jobs): super::Keeps,
    ) -> Self {
        let storage = raw.storage().map(JsValue::from).unwrap_or_default();
        State {
            place: Place::Live(Rc::new(raw), storage.unchecked_into()),
            steps: Rc::new(Steps::of(schema, has_jobs)),
            container,
        }
    }

    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub(super) fn kept(
        kept: Rc<super::memory::Kept>,
        container: Declared,
        (schema, has_jobs): super::Keeps,
    ) -> Self {
        State {
            place: Place::Memory(kept),
            steps: Rc::new(Steps::of(schema, has_jobs)),
            container,
        }
    }

    /// The object's ID, as 64 hexadecimal digits.
    pub fn id(&self) -> String {
        match &self.place {
            Place::Live(raw, _) => {
                let id = raw.id().and_then(|id| id.to_string());
                id.unwrap_or_default()
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => kept.id.clone(),
        }
    }

    /// The name the object was reached by. `None` when it was reached by its
    /// ID, or its name is [longer than 1,024 bytes](https://developers.cloudflare.com/durable-objects/api/id/#name).
    pub fn name(&self) -> Option<String> {
        match &self.place {
            Place::Live(raw, _) => raw.id().ok()?.name(),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => kept.name.clone(),
        }
    }

    /// Go on with `work` after the event that started it is answered. It keeps
    /// the object from being stopped [for up to 15 minutes](https://developers.cloudflare.com/durable-objects/api/state/#waituntil).
    /// An error is in the Worker's log.
    pub fn wait_until(
        &self,
        work: impl Future<Output = spelter::Result<()>> + 'static,
    ) -> spelter::Result<()> {
        let work = async move {
            if let Err(error) = work.await {
                crate::log!("what an object went on with failed: {error}");
            }
        };
        match &self.place {
            Place::Live(raw, _) => {
                let work = future_to_promise(async move {
                    work.await;
                    Ok(JsValue::UNDEFINED)
                });
                raw.wait_until(&work).map_err(refused)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => {
                kept.go_on(Box::pin(work));
                Ok(())
            }
        }
    }

    /// Let no other event of the object in while `work` runs, also while it waits
    /// for something. Other events wait, and so does what is still running of
    /// earlier ones, even beside it in the same event.
    ///
    /// SQL, keys and [`State::transaction`] never wait, so they need none of this.
    /// It is for work that asks something outside the object and relies on what
    /// it read before.
    ///
    /// **What `work` waits for has to begin in it.** A future that was polled
    /// before, or a call to this very object, cannot go on until `work` is over.
    /// After [30 seconds](https://developers.cloudflare.com/durable-objects/api/state/#blockconcurrencywhile)
    /// Cloudflare resets the object. So keep it short.
    ///
    /// An error `work` returns comes back, and the object lives on. A panic
    /// resets it, as any panic does.
    pub async fn exclusively<T>(
        &self,
        work: impl Future<Output = spelter::Result<T>>,
    ) -> spelter::Result<T> {
        let raw = match &self.place {
            Place::Live(raw, _) => raw,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => return kept.exclusively(work).await,
        };
        let (begun, begin) = signal();
        let (ended, end) = signal();
        let section = Closure::once_into_js(move || {
            drop(begin);
            ended
        });
        let section = (raw.block_concurrency_while(section.unchecked_ref())).map_err(refused)?;
        let section = JsFuture::from(section);
        JsFuture::from(begun).await.map_err(refused)?;
        let done = work.await;
        drop(end);
        section.await.map_err(refused)?;
        done
    }

    pub(super) fn class(&self) -> &'static str {
        self.container.class()
    }

    /// Stop the object now, and start it again with its next event. What its
    /// storage holds is on disk before. What it held in memory is gone.
    ///
    /// This returns only an error, so a handler can end with it:
    ///
    /// ```
    /// # use spelter_cloudflare::durable::State;
    /// async fn renew(state: &State) -> spelter::Result<u32> {
    ///     state.restart("a new plan was bought").await?
    /// }
    /// ```
    ///
    /// Every event the object is in ends here. Each caller gets an error with
    /// `reason`, and none gets an answer. Its [`Stub`](super::Stub) gives that
    /// error [from then on](https://developers.cloudflare.com/durable-objects/best-practices/error-handling/):
    /// take a new one to reach the object again. An alarm that ends so
    /// [rings again](https://developers.cloudflare.com/durable-objects/api/state/#abort).
    pub async fn restart(&self, reason: &str) -> spelter::Result<!> {
        self.synced().await?;
        let class = self.class();
        self.stop(&format!(
            "an object of the class {class} restarted: {reason}"
        ))
        .await
    }

    pub(super) async fn stop(&self, reason: &str) -> ! {
        match &self.place {
            Place::Live(raw, _) => {
                // Called from Rust it would leave the module of every object in
                // the middle of this call.
                // https://developers.cloudflare.com/durable-objects/api/state/#abort
                let raw: &JsState = raw.unchecked_ref();
                queue_microtask(&raw.abort().bind1(raw, &reason.into()));
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => kept.stop(reason),
        }
        std::future::pending().await
    }

    /// The container beside this object, as its class declares it in
    /// [`Object::CONTAINER`](super::Object::CONTAINER).
    pub fn container(&self) -> spelter::Result<Container> {
        match &self.place {
            Place::Live(raw, _) => {
                let raw: &JsValue = (**raw).as_ref();
                let state = raw.clone().unchecked_into::<DurableObjectState>();
                let state = ::worker::durable::State::from(state);
                Container::new(self.container, state.container())
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(_) => Container::untested(self.container),
        }
    }

    /// Take part in a WebSocket. The response goes back to the client that
    /// [asked for one](crate::worker::Request::wants_websocket). What it sends
    /// comes to [`Object::websocket_message`](super::Object::websocket_message),
    /// also when the object [hibernated](https://developers.cloudflare.com/durable-objects/best-practices/websockets/)
    /// in between. Tags find it again with [`State::sockets_tagged`]: at most
    /// 10, of at most 256 characters.
    pub fn accept(&self, tags: &[&str]) -> spelter::Result<(Socket, Response)> {
        let raw = match &self.place {
            Place::Live(raw, _) => raw,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => {
                let opened = super::memory::World::accept(kept, tags)?;
                let socket = Socket::from(opened.pair.clone());
                let mut response = Response::new(StatusCode::SWITCHING_PROTOCOLS, "");
                let opened = std::sync::Arc::new(::worker::send::SendWrapper(opened));
                response.extensions_mut().insert(opened);
                return Ok((socket, response));
            }
        };
        let pair = WebSocketPair::new().map_err(refusal::worker)?;
        let tags = tags.iter().map(|tag| JsValue::from(*tag)).collect();
        raw.accept_websocket_with_tags(pair.server.as_ref(), tags)
            .map_err(refused)?;
        let mut response = Response::new(StatusCode::SWITCHING_PROTOCOLS, "");
        response.extensions_mut().insert(pair.client);
        Ok((Socket(End::Live(pair.server)), response))
    }

    /// Every WebSocket the object accepted that is still open.
    pub fn sockets(&self) -> spelter::Result<Vec<Socket>> {
        match &self.place {
            Place::Live(raw, _) => raw.get_websockets().map(open).map_err(refused),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => Ok(kept.sockets(None)),
        }
    }

    /// Those accepted with this tag.
    pub fn sockets_tagged(&self, tag: &str) -> spelter::Result<Vec<Socket>> {
        match &self.place {
            Place::Live(raw, _) => {
                let tagged = raw.get_websockets_with_tag(tag);
                tagged.map(open).map_err(refused)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => Ok(kept.sockets(Some(tag))),
        }
    }

    pub fn tags(&self, socket: &Socket) -> spelter::Result<Vec<String>> {
        match (&self.place, &socket.0) {
            (Place::Live(raw, _), End::Live(socket)) => {
                raw.get_tags(socket.as_ref()).map_err(refused)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            (_, End::Held(held)) => Ok(held.tags.clone()),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            (Place::Memory(_), End::Live(_)) => Ok(Vec::new()),
        }
    }

    /// Answer each message that is exactly `message` with `reply`, [without
    /// waking the object](https://developers.cloudflare.com/durable-objects/api/state/#setwebsocketautoresponse).
    pub fn auto_reply(&self, message: &str, reply: &str) -> spelter::Result<()> {
        match &self.place {
            Place::Live(raw, _) => {
                let pair = WebSocketRequestResponsePair::new(message, reply).map_err(refused)?;
                raw.set_websocket_auto_response(&pair).map_err(refused)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => kept.reply_to(message, reply),
        }
    }
}

#[wasm_bindgen]
extern "C" {
    type JsState;

    #[wasm_bindgen(method, getter)]
    fn abort(this: &JsState) -> Function;

    #[wasm_bindgen(js_name = queueMicrotask)]
    fn queue_microtask(run: &JsValue);
}

struct Signal(Function);

impl Drop for Signal {
    fn drop(&mut self) {
        let _ = self.0.call0(&JsValue::UNDEFINED);
    }
}

fn signal() -> (Promise, Signal) {
    let mut resolve = None;
    let promise = Promise::new(&mut |done, _| resolve = Some(done));
    (promise, Signal(resolve.unwrap_or_default()))
}

// Cloudflare still lists one that is closing, and sending to it throws.
// https://developers.cloudflare.com/workers/runtime-apis/websockets/#state-and-error-behavior
fn open(sockets: Vec<web_sys::WebSocket>) -> Vec<Socket> {
    sockets
        .into_iter()
        .filter(|socket| socket.ready_state() == web_sys::WebSocket::OPEN)
        .map(|socket| Socket(End::Live(socket.into())))
        .collect()
}

/// The object's end of a WebSocket it accepted with [`State::accept`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Socket(End);

#[derive(Clone, Debug, PartialEq, Eq)]
enum End {
    Live(WebSocket),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Held(Rc<super::client::Pair>),
}

#[cfg(all(feature = "testing", not(spelter_function)))]
impl From<Rc<super::client::Pair>> for Socket {
    fn from(pair: Rc<super::client::Pair>) -> Self {
        Socket(End::Held(pair))
    }
}

impl From<web_sys::WebSocket> for Socket {
    fn from(socket: web_sys::WebSocket) -> Self {
        Socket(End::Live(socket.into()))
    }
}

#[cfg(all(feature = "testing", not(spelter_function)))]
const LARGEST_ATTACHMENT: usize = 16_384;

impl Socket {
    pub fn send(&self, text: impl AsRef<str>) -> spelter::Result<()> {
        match &self.0 {
            End::Live(socket) => socket.send_with_str(text).map_err(refusal::worker),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            End::Held(held) => held.say(Message::String(text.as_ref().to_owned())),
        }
    }

    pub fn send_bytes(&self, bytes: impl AsRef<[u8]>) -> spelter::Result<()> {
        match &self.0 {
            End::Live(socket) => socket.send_with_bytes(bytes).map_err(refusal::worker),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            End::Held(held) => held.say(Message::Binary(bytes.as_ref().to_vec())),
        }
    }

    /// Nothing can be sent after it. Closing twice does nothing.
    pub fn close(&self, close: &Close) -> spelter::Result<()> {
        match &self.0 {
            End::Live(socket) => {
                let reason = close.code.map(|_| &close.reason);
                socket.close(close.code, reason).map_err(refusal::worker)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            End::Held(held) => {
                held.close(close);
                Ok(())
            }
        }
    }

    /// Keep a value with the WebSocket while the object hibernates, in place
    /// of an earlier one. At most 16,384 bytes.
    pub fn attach(&self, value: &impl Serialize) -> spelter::Result<()> {
        match &self.0 {
            End::Live(socket) => (socket.serialize_attachment(value)).map_err(refusal::worker),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            End::Held(held) => {
                let value = serde_json::to_string(value)?;
                if value.len() > LARGEST_ATTACHMENT {
                    return Err(spelter::Error::invalid(format!(
                        "A WebSocket 'attachment' cannot be larger than {LARGEST_ATTACHMENT} bytes.'attachment' was {} bytes.",
                        value.len()
                    )));
                }
                held.attached.replace(Some(value));
                Ok(())
            }
        }
    }

    /// What [`Socket::attach`] kept.
    pub fn attached<T: DeserializeOwned>(&self) -> spelter::Result<Option<T>> {
        match &self.0 {
            End::Live(socket) => socket.deserialize_attachment().map_err(refusal::worker),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            End::Held(held) => {
                let attached = held.attached.borrow();
                Ok(attached.as_deref().map(serde_json::from_str).transpose()?)
            }
        }
    }
}

/// Why a WebSocket closed, or is to close. One a client sent can be given to
/// [`Socket::close`] as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Close {
    code: Option<u16>,
    reason: String,
    lost: bool,
}

const LONGEST_REASON: usize = 123;

// https://www.rfc-editor.org/rfc/rfc6455#section-7.4.1
fn can_be_sent(code: usize) -> bool {
    (1000..5000).contains(&code) && ![1004, 1005, 1006, 1015].contains(&code)
}

impl Close {
    /// 1000 is a normal end, and [4000 through 4999](https://www.rfc-editor.org/rfc/rfc6455#section-7.4.2)
    /// are the program's own. The reason is at most 123 bytes.
    pub fn new(code: u16, reason: impl Into<String>) -> spelter::Result<Self> {
        let reason = reason.into();
        if !can_be_sent(code.into()) {
            return Err(spelter::Error::invalid(format!(
                "a WebSocket cannot be closed with the code {code}: use 1000 for a normal end, or one of your own from 4000 through 4999"
            )));
        }
        if reason.len() > LONGEST_REASON {
            return Err(spelter::Error::invalid(format!(
                "the reason a WebSocket closes with is at most {LONGEST_REASON} bytes, and this one has {}",
                reason.len()
            )));
        }
        Ok(Close {
            code: Some(code),
            reason,
            lost: false,
        })
    }

    pub(super) fn unsupported(mut reason: String) -> Self {
        while reason.len() > LONGEST_REASON {
            reason.pop();
        }
        Close {
            code: Some(1003),
            reason,
            lost: false,
        }
    }

    #[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
    pub(crate) fn received(code: usize, reason: String, clean: bool) -> Self {
        Close {
            code: can_be_sent(code).then_some(code as u16),
            reason,
            lost: !clean,
        }
    }

    #[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
    pub(crate) fn lost(reason: String) -> Self {
        Close {
            code: None,
            reason,
            lost: true,
        }
    }

    /// `None` when the client gave none.
    pub fn code(&self) -> Option<u16> {
        self.code
    }

    /// The client's own, or what Cloudflare says of a connection that was lost.
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// The connection ended without a close: the client lost its network, or
    /// broke the protocol, such as with a message over [32 MiB](https://developers.cloudflare.com/workers/runtime-apis/websockets/#events).
    pub fn is_lost(&self) -> bool {
        self.lost
    }
}

impl fmt::Display for Close {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.lost, self.code) {
            (true, _) => f.write_str("the connection was lost"),
            (false, None) => f.write_str("closed"),
            (false, Some(code)) if self.reason.is_empty() => write!(f, "closed with {code}"),
            (false, Some(code)) => write!(f, "closed with {code}: {}", self.reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_holds_only_what_can_be_sent_back() {
        for code in [0, 999, 1004, 1005, 1006, 1015, 5000] {
            let says = format!(
                "a WebSocket cannot be closed with the code {code}: use 1000 for a normal end, or one of your own from 4000 through 4999"
            );
            assert_eq!(Close::new(code, "").unwrap_err().to_string(), says);
            let received = Close::received(code.into(), String::new(), true);
            assert_eq!(received, Close::default());
        }
        let long = Close::new(4000, "é".repeat(62)).unwrap_err().to_string();
        let says = "the reason a WebSocket closes with is at most 123 bytes, and this one has 124";
        assert_eq!(long, says);
        let done = Close::received(4001, "done".to_owned(), true);
        assert_eq!(done, Close::new(4001, "done").unwrap());
        assert_eq!(done.to_string(), "closed with 4001: done");
        let lost = Close::received(1006, "no close".to_owned(), false);
        assert_eq!((lost.code(), lost.is_lost()), (None, true));
        assert_eq!(lost.to_string(), "the connection was lost");
        assert_eq!(lost, Close::lost("no close".to_owned()));
        assert_eq!(Close::unsupported("é".repeat(62)).reason().len(), 122);
    }
}
