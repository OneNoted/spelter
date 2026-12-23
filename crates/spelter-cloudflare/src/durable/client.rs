use std::cell::{Cell, RefCell};
use std::rc::Rc;

use spelter::Error;

use super::memory::{Kept, World};
use super::socket::{Close, Socket};
use super::{Message, Running};

/// Both ends of a WebSocket in a native test.
#[derive(Debug, Default)]
pub(super) struct Pair {
    pub(super) tags: Vec<String>,
    pub(super) attached: RefCell<Option<String>>,
    heard: RefCell<Vec<Message>>,
    over: RefCell<Option<Close>>,
    /// The object closed it, and the client has not answered yet.
    unanswered: Cell<bool>,
}

impl PartialEq for Pair {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for Pair {}

impl Pair {
    pub(super) fn tagged(tags: Vec<String>) -> Self {
        Pair {
            tags,
            ..Pair::default()
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.over.borrow().is_none()
    }

    // https://github.com/cloudflare/workerd/blob/main/src/workerd/api/web-socket.c++
    pub(super) fn say(&self, message: Message) -> spelter::Result<()> {
        if !self.is_open() {
            return Err(Error::invalid("Can't call WebSocket send() after close()."));
        }
        self.heard.borrow_mut().push(message);
        Ok(())
    }

    pub(super) fn close(&self, close: &Close) {
        if self.is_open() {
            self.over.replace(Some(close.clone()));
            self.unanswered.set(true);
        }
    }

    pub(super) fn cut(&self) {
        self.over.borrow_mut().get_or_insert(gone());
        self.unanswered.set(false);
    }

    pub(super) fn answer(&self) -> Option<Close> {
        let unanswered = self.unanswered.replace(false);
        unanswered.then(|| self.over.borrow().clone()).flatten()
    }
}

fn gone() -> Close {
    let reason = "WebSocket disconnected without sending Close frame.";
    Close::received(1006, reason.to_owned(), false)
}

/// What [`State::accept`](super::State::accept) puts into its response.
#[derive(Clone)]
pub(crate) struct Opened {
    pub(super) kept: Rc<Kept>,
    pub(super) world: Rc<World>,
    pub(super) pair: Rc<Pair>,
}

/// The client's end of a WebSocket to an object of
/// [`Objects::running`](super::Objects::running), from
/// [`Response::client`](crate::worker::Response::client).
///
/// Nothing here waits for time to pass. Once [`send`](Client::send) comes back, the
/// object is done with the message, so whatever it told anybody is there.
pub struct Client(Opened);

impl Client {
    pub(crate) fn new(opened: Opened) -> Self {
        Client(opened)
    }

    /// Send a text, and wait until the object's
    /// [`websocket_message`](super::Object::websocket_message) is done with it. The
    /// error it returns, which Cloudflare only logs, is the error here.
    ///
    /// It does not wait for an alarm or a job the object set, which
    /// [`Objects::advance`](super::Objects::advance) runs, nor for work of another
    /// object that the handler did not await itself.
    ///
    /// Two sent at once with `join` run beside each other as on Cloudflare: where the
    /// handler of one awaits something, the other may come in between, unless
    /// [`State::exclusively`](super::State::exclusively) keeps it out.
    pub async fn send(&self, text: impl Into<String>) -> spelter::Result<()> {
        self.say(Message::String(text.into())).await
    }

    /// [`Client::send`] with bytes.
    pub async fn send_bytes(&self, bytes: impl Into<Vec<u8>>) -> spelter::Result<()> {
        self.say(Message::Binary(bytes.into())).await
    }

    async fn say(&self, message: Message) -> spelter::Result<()> {
        if let Some(over) = self.closed() {
            return Err(Error::invalid(format!(
                "nothing can be sent on this WebSocket any more: {over}"
            )));
        }
        let Opened { kept, world, pair } = &self.0;
        if let Message::String(text) = &message
            && let Some((_, reply)) = kept.auto_reply(text)
        {
            return pair.say(Message::String(reply));
        }
        let socket = Socket::from(pair.clone());
        let run = async |running: Rc<dyn Running>| running.message(socket, message).await;
        world.visit(&kept.id, run).await?
    }

    /// Close it, and wait until the object's
    /// [`websocket_close`](super::Object::websocket_close) is done. The object has
    /// answered the close before that runs.
    pub async fn close(&self, close: &Close) -> spelter::Result<()> {
        self.end(close.clone()).await
    }

    /// Lose the connection, as a client without a network does: the object gets a
    /// [`Close`] that [is lost](Close::is_lost). Only dropping a `Client` tells the
    /// object nothing.
    pub async fn lose(&self) -> spelter::Result<()> {
        self.end(gone()).await
    }

    async fn end(&self, close: Close) -> spelter::Result<()> {
        let Opened { kept, world, pair } = &self.0;
        if !pair.is_open() {
            return Ok(());
        }
        pair.over.replace(Some(close.clone()));
        let socket = Socket::from(pair.clone());
        let run = async |running: Rc<dyn Running>| running.close(socket, close).await;
        world.visit(&kept.id, run).await?
    }

    /// The texts since this was last asked, none if there are none. An error when
    /// bytes came as well: [`heard_bytes`](Client::heard_bytes) has those.
    pub fn heard(&self) -> spelter::Result<Vec<String>> {
        self.take(|message| match message {
            Message::String(text) => Ok(text.clone()),
            Message::Binary(bytes) => Err(format!(
                "{} bytes came over this WebSocket, and not only text: ask Client::heard_bytes",
                bytes.len()
            )),
        })
    }

    /// The bytes since this was last asked. An error when texts came as well.
    pub fn heard_bytes(&self) -> spelter::Result<Vec<Vec<u8>>> {
        self.take(|message| match message {
            Message::Binary(bytes) => Ok(bytes.clone()),
            Message::String(text) => Err(format!(
                "the text {text:?} came over this WebSocket, and not only bytes: ask Client::heard"
            )),
        })
    }

    fn take<T>(&self, one: impl Fn(&Message) -> Result<T, String>) -> spelter::Result<Vec<T>> {
        let mut heard = self.0.pair.heard.borrow_mut();
        let all: Result<Vec<T>, String> = heard.iter().map(one).collect();
        let all = all.map_err(Error::invalid)?;
        heard.clear();
        Ok(all)
    }

    /// How it ended, once it did: what one side closed it with, or a [`Close`] that
    /// [is lost](Close::is_lost), such as after
    /// [`Objects::restart`](super::Objects::restart).
    pub fn closed(&self) -> Option<Close> {
        self.0.pair.over.borrow().clone()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use spelter::futures::future::join;
    use tokio::sync::Notify;

    use super::Client;
    use crate::durable::{Alarm, Close, Message, Object, Objects, Socket, State, object};
    use crate::worker::{Request, Response};

    /// Remembers in a field who said something.
    struct Party {
        state: State,
        spoke: RefCell<Vec<String>>,
        go: Rc<Notify>,
    }

    impl Party {
        fn tell(&self, said: &str) -> spelter::Result<()> {
            self.state
                .sockets()?
                .iter()
                .try_for_each(|one| one.send(said))
        }
    }

    #[object]
    impl Object for Party {
        const CLASS: &'static str = "Party";
        type Given = ();

        async fn start(state: State, _: &()) -> spelter::Result<Self> {
            let starts: u32 = state.kv().get("starts")?.unwrap_or(0);
            state.kv().put("starts", &(starts + 1))?;
            state.auto_reply("ping", "pong")?;
            let (spoke, go) = (RefCell::default(), Rc::default());
            Ok(Party { state, spoke, go })
        }

        async fn fetch(&self, _: &(), request: Request) -> spelter::Result<Response> {
            if !request.wants_websocket() {
                return Ok(Response::error("only a WebSocket", 426));
            }
            Ok(self.state.accept(&["guest", "guest"])?.1)
        }

        async fn alarm(&self, _: &(), _: Alarm) -> spelter::Result<()> {
            self.tell("the alarm")?;
            let all = self.state.sockets()?;
            all.iter()
                .try_for_each(|one| one.close(&Close::new(4000, "late")?))
        }

        async fn websocket_message(
            &self,
            _: &(),
            socket: Socket,
            message: Message,
        ) -> spelter::Result<()> {
            let Message::String(said) = message else {
                return socket.send_bytes([1, 2]);
            };
            match &*said {
                "tags" => return socket.send(self.state.tags(&socket)?.join(" ")),
                "long ping" => return self.state.auto_reply(&"p".repeat(2049), ""),
                "throw me out" => return socket.close(&Close::new(4000, "badly")?),
                "all out" => {
                    let all = self.state.sockets()?;
                    let badly = Close::new(4000, "badly")?;
                    return all.iter().try_for_each(|one| one.close(&badly));
                }
                "fail" => return Err(spelter::Error::msg("the party is over")),
                "later" => return self.state.set_alarm_in(Duration::from_secs(60)),
                "wait" => {
                    self.tell("waits")?;
                    self.go.notified().await;
                }
                "wait alone" => {
                    let wait = async {
                        self.tell("waits alone")?;
                        tokio::task::yield_now().await;
                        self.tell("waited alone")
                    };
                    self.state.exclusively(wait).await?;
                }
                "go" => self.go.notify_one(),
                _ => {}
            }
            self.spoke.borrow_mut().push(said);
            self.tell(&self.spoke.borrow().join(", "))
        }

        async fn websocket_close(&self, _: &(), _: Socket, close: Close) -> spelter::Result<()> {
            let count = self.state.kv().get::<u32>("closed")?.unwrap_or(0);
            self.state.kv().put("closed", &(count + 1))?;
            match close.reason() {
                "badly" => Err(spelter::Error::msg("nobody says goodbye like this")),
                _ => Ok(()),
            }
        }

        #[call]
        async fn starts(&self, _: &()) -> spelter::Result<(u32, u32)> {
            let count = |key: &str| self.state.kv().get(key).map(Option::unwrap_or_default);
            Ok((count("starts")?, count("closed")?))
        }
    }

    async fn come(parties: &Objects<Party>) -> Client {
        let party = parties.named("one").unwrap();
        let came = party.fetch(Request::websocket("/")).await.unwrap();
        came.client().unwrap()
    }

    #[tokio::test]
    async fn a_field_is_forgotten_in_a_sleep_and_a_ping_wakes_nobody() {
        let parties = Objects::<Party>::running(());
        let (ada, bob) = (come(&parties).await, come(&parties).await);
        let one = parties.named("one").unwrap();
        ada.send("a").await.unwrap();
        bob.send("b").await.unwrap();
        assert_eq!(ada.heard().unwrap(), ["a", "a, b"]);
        parties.hibernate(&one).unwrap();
        ada.send("ping").await.unwrap();
        assert_eq!(ada.heard().unwrap(), ["pong"]);
        parties.hibernate(&one).unwrap();
        bob.send("c").await.unwrap();
        assert_eq!(ada.heard().unwrap(), ["c"]);
        assert_eq!(one.starts().await.unwrap(), (2, 0));
        assert!(ada.heard().unwrap().is_empty() && ada.closed().is_none());
    }

    #[tokio::test]
    async fn a_restart_cuts_the_clients_off_and_runs_no_close() {
        let parties = Objects::<Party>::running(());
        let ada = come(&parties).await;
        let one = parties.named("one").unwrap();
        parties.restart(&one).unwrap();
        assert!(ada.closed().unwrap().is_lost());
        let refused = ada.send("a").await.unwrap_err().to_string();
        assert_eq!(
            refused,
            "nothing can be sent on this WebSocket any more: the connection was lost"
        );
        ada.close(&Close::default()).await.unwrap();
        let bob = come(&parties).await;
        bob.send("b").await.unwrap();
        assert_eq!(bob.heard().unwrap(), ["b"]);
        assert_eq!(
            parties.named("one").unwrap().starts().await.unwrap(),
            (2, 0)
        );
    }

    #[tokio::test]
    async fn what_a_handler_returns_reaches_the_test() {
        let parties = Objects::<Party>::running(());
        let ada = come(&parties).await;
        let failed = ada.send("fail").await.unwrap_err().to_string();
        assert_eq!(failed, "the party is over");
        let failed = ada.send("long ping").await.unwrap_err().to_string();
        assert_eq!(
            failed,
            "Request cannot be larger than 2048 bytes. A request of size 2049 was provided."
        );
        ada.send("tags").await.unwrap();
        assert_eq!(ada.heard().unwrap(), ["guest"]);
        ada.send("a").await.unwrap();
        ada.send_bytes([0]).await.unwrap();
        let mixed = ada.heard().unwrap_err().to_string();
        assert_eq!(
            mixed,
            "2 bytes came over this WebSocket, and not only text: ask Client::heard_bytes"
        );
        let mixed = ada.heard_bytes().unwrap_err().to_string();
        assert_eq!(
            mixed,
            "the text \"a\" came over this WebSocket, and not only bytes: ask Client::heard"
        );
        let bad = Close::new(4000, "badly").unwrap();
        let failed = ada.close(&bad).await.unwrap_err().to_string();
        assert_eq!(failed, "nobody says goodbye like this");
        assert_eq!(ada.closed(), Some(bad.clone()));
        let bob = come(&parties).await;
        let failed = bob.send("throw me out").await.unwrap_err().to_string();
        assert_eq!(failed, "nobody says goodbye like this");
        assert_eq!(bob.closed(), Some(bad));

        let one = parties.named("one").unwrap();
        let refused = one.fetch(Request::get("/")).await.unwrap().client().err();
        let says = "the response 426 Upgrade Required opens no WebSocket";
        assert_eq!(refused.unwrap().to_string(), says);
    }

    #[tokio::test]
    async fn a_close_that_fails_keeps_no_other_back() {
        let parties = Objects::<Party>::running(());
        let (ada, bob) = (come(&parties).await, come(&parties).await);
        let failed = ada.send("all out").await.unwrap_err().to_string();
        assert_eq!(failed, "nobody says goodbye like this");
        assert!(ada.closed().is_some() && bob.closed().is_some());
        let one = parties.named("one").unwrap();
        assert_eq!(one.starts().await.unwrap(), (1, 2));
    }

    #[tokio::test]
    async fn an_alarm_waits_for_time_to_pass_and_may_close_them_all() {
        let parties = Objects::<Party>::running(());
        let (ada, bob) = (come(&parties).await, come(&parties).await);
        ada.send("later").await.unwrap();
        assert!(bob.heard().unwrap().is_empty());
        parties.advance(Duration::from_secs(60)).await.unwrap();
        for client in [ada, bob] {
            assert_eq!(client.heard().unwrap(), ["the alarm"]);
            assert_eq!(client.closed(), Some(Close::new(4000, "late").unwrap()));
        }
        assert_eq!(
            parties.named("one").unwrap().starts().await.unwrap(),
            (1, 2)
        );
    }

    #[tokio::test]
    async fn one_message_comes_between_where_the_other_waits_and_not_into_a_section() {
        let parties = Objects::<Party>::running(());
        let (ada, bob) = (come(&parties).await, come(&parties).await);
        let (waited, went) = join(ada.send("wait"), async {
            let busy = parties.hibernate(&parties.named("one").unwrap());
            assert_eq!(
                busy.unwrap_err().to_string(),
                "an object of the class Party hibernates only while it has nothing to do, and an event of it is not over"
            );
            bob.send("go").await
        })
        .await;
        waited.and(went).unwrap();
        assert_eq!(ada.heard().unwrap(), ["waits", "go", "go, wait"]);

        let (alone, after) = join(ada.send("wait alone"), bob.send("b")).await;
        alone.and(after).unwrap();
        let heard = ada.heard().unwrap();
        assert_eq!(heard[..2], ["waits alone", "waited alone"], "{heard:?}");
        assert_eq!(heard.len(), 4, "{heard:?}");
    }
}
