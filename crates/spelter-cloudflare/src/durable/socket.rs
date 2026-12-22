use std::fmt;
use std::ops::Deref;

use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::{JsCast, JsValue};

use ::worker::worker_sys::{DurableObjectState, WebSocketRequestResponsePair};
use ::worker::{WebSocket, WebSocketPair, web_sys};

use crate::container::{Container, Declared};
use crate::refusal;
use crate::worker::{Response, StatusCode};

/// What Cloudflare hands an object when it starts: its
/// [storage](::worker::durable::State::storage), its ID, its WebSockets and its
/// [container](State::container).
pub struct State {
    state: ::worker::durable::State,
    raw: DurableObjectState,
    container: Declared,
}

impl Deref for State {
    type Target = ::worker::durable::State;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

fn refused(error: JsValue) -> spelter::Error {
    spelter::Error::invalid(refusal::message(&error))
}

impl State {
    pub(crate) fn new(raw: DurableObjectState, container: Declared) -> Self {
        let state = JsValue::clone(raw.as_ref()).unchecked_into::<DurableObjectState>();
        State {
            state: state.into(),
            raw,
            container,
        }
    }

    /// The container beside this object, as its class declares it in
    /// [`Object::CONTAINER`](super::Object::CONTAINER). The one behind the
    /// [`Deref`] follows no declaration.
    pub fn container(&self) -> spelter::Result<Container> {
        Container::new(self.container, self.state.container())
    }

    /// Take part in a WebSocket. The response goes back to the client that
    /// [asked for one](crate::worker::Request::wants_websocket). What it sends
    /// comes to [`Object::websocket_message`](super::Object::websocket_message),
    /// also when the object [hibernated](https://developers.cloudflare.com/durable-objects/best-practices/websockets/)
    /// in between. Tags find it again with [`State::sockets_tagged`]: at most
    /// 10, of at most 256 characters.
    pub fn accept(&self, tags: &[&str]) -> spelter::Result<(Socket, Response)> {
        let pair = WebSocketPair::new().map_err(refusal::worker)?;
        let tags = tags.iter().map(|tag| JsValue::from(*tag)).collect();
        (self.raw)
            .accept_websocket_with_tags(pair.server.as_ref(), tags)
            .map_err(refused)?;
        let mut response = Response::new(StatusCode::SWITCHING_PROTOCOLS, "");
        response.extensions_mut().insert(pair.client);
        Ok((Socket(pair.server), response))
    }

    /// Every WebSocket the object accepted that is still open.
    pub fn sockets(&self) -> spelter::Result<Vec<Socket>> {
        self.raw.get_websockets().map(open).map_err(refused)
    }

    /// Those accepted with this tag.
    pub fn sockets_tagged(&self, tag: &str) -> spelter::Result<Vec<Socket>> {
        let tagged = self.raw.get_websockets_with_tag(tag);
        tagged.map(open).map_err(refused)
    }

    pub fn tags(&self, socket: &Socket) -> spelter::Result<Vec<String>> {
        self.raw.get_tags(socket.0.as_ref()).map_err(refused)
    }

    /// Answer each message that is exactly `message` with `reply`, [without
    /// waking the object](https://developers.cloudflare.com/durable-objects/api/state/#setwebsocketautoresponse).
    pub fn auto_reply(&self, message: &str, reply: &str) -> spelter::Result<()> {
        let pair = WebSocketRequestResponsePair::new(message, reply).map_err(refused)?;
        (self.raw)
            .set_websocket_auto_response(&pair)
            .map_err(refused)
    }
}

// Cloudflare still lists one that is closing, and sending to it throws.
// https://developers.cloudflare.com/workers/runtime-apis/websockets/#state-and-error-behavior
fn open(sockets: Vec<web_sys::WebSocket>) -> Vec<Socket> {
    sockets
        .into_iter()
        .filter(|socket| socket.ready_state() == web_sys::WebSocket::OPEN)
        .map(|socket| Socket(socket.into()))
        .collect()
}

/// The object's end of a WebSocket it accepted with [`State::accept`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Socket(WebSocket);

impl From<web_sys::WebSocket> for Socket {
    fn from(socket: web_sys::WebSocket) -> Self {
        Socket(socket.into())
    }
}

impl Socket {
    pub fn send(&self, text: impl AsRef<str>) -> spelter::Result<()> {
        self.0.send_with_str(text).map_err(refusal::worker)
    }

    pub fn send_bytes(&self, bytes: impl AsRef<[u8]>) -> spelter::Result<()> {
        self.0.send_with_bytes(bytes).map_err(refusal::worker)
    }

    /// Nothing can be sent after it. Closing twice does nothing.
    pub fn close(&self, close: &Close) -> spelter::Result<()> {
        let reason = close.code.map(|_| &close.reason);
        self.0.close(close.code, reason).map_err(refusal::worker)
    }

    /// Keep a value with the WebSocket while the object hibernates, in place
    /// of an earlier one. At most 16,384 bytes.
    pub fn attach(&self, value: &impl Serialize) -> spelter::Result<()> {
        (self.0.serialize_attachment(value)).map_err(refusal::worker)
    }

    /// What [`Socket::attach`] kept.
    pub fn attached<T: DeserializeOwned>(&self) -> spelter::Result<Option<T>> {
        self.0.deserialize_attachment().map_err(refusal::worker)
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
