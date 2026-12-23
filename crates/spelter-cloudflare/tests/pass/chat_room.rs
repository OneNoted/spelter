use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Close, Message, Objects, Socket, State};
use spelter_cloudflare::worker::{Request, Response, Worker};

declare! {
    pub Chat: Worker<ChatDeps> = Worker::new("Chat").handler(join).hosts::<Room>().public();
}

#[derive(Bindings)]
pub struct ChatDeps {
    rooms: Objects<Room>,
}

async fn join(deps: &ChatDeps, request: Request) -> Result<Response> {
    if !request.wants_websocket() {
        return Ok(Response::error("open a WebSocket at /ROOM/NAME", 426));
    }
    let room = request.path().split('/').nth(1).unwrap_or_default();
    deps.rooms.named(room)?.fetch(request).await
}

pub struct Room(State);

impl Room {
    fn tell(&self, from: &Socket, said: &str) -> Result<()> {
        let name: String = from.attached()?.unwrap_or_default();
        for socket in self.0.sockets()? {
            socket.send(format!("{name}: {said}"))?;
        }
        Ok(())
    }
}

impl durable::Object for Room {
    const CLASS: &'static str = "Room";
    type Given = ChatDeps;

    async fn start(state: State, _: &ChatDeps) -> Result<Self> {
        Ok(Room(state))
    }

    async fn fetch(&self, _: &ChatDeps, request: Request) -> Result<Response> {
        let name = request.path().rsplit('/').next().unwrap_or_default();
        let (socket, response) = self.0.accept(&[name])?;
        socket.attach(&name)?;
        Ok(response)
    }

    async fn websocket_message(&self, _: &ChatDeps, from: Socket, said: Message) -> Result<()> {
        match said {
            Message::String(line) => self.tell(&from, &line),
            Message::Binary(_) => from.close(&Close::new(4000, "this room takes only text")?),
        }
    }

    async fn websocket_close(&self, _: &ChatDeps, from: Socket, close: Close) -> Result<()> {
        self.tell(&from, &close.to_string())
    }
}

#[cfg(not(feature = "testing"))]
fn main() {}

#[cfg(feature = "testing")]
async fn everyone_in_the_room_hears_what_is_said() -> Result<()> {
    let rooms = Objects::<Room>::running_with(|rooms| ChatDeps { rooms });
    let deps = ChatDeps { rooms: rooms.clone() };
    let ada = join(&deps, Request::websocket("/lobby/ada")).await?.client()?;
    let bob = join(&deps, Request::websocket("/lobby/bob")).await?.client()?;

    ada.send("hello").await?;
    assert_eq!(bob.heard()?, ["ada: hello"]);

    rooms.hibernate(&rooms.named("lobby")?)?;
    bob.send("still there?").await?;
    assert_eq!(ada.heard()?, ["ada: hello", "bob: still there?"]);

    ada.close(&Close::new(1000, "bye")?).await?;
    assert_eq!(bob.heard()?, ["bob: still there?", "ada: closed with 1000: bye"]);
    Ok(())
}

#[cfg(feature = "testing")]
#[tokio::main]
async fn main() {
    everyone_in_the_room_hears_what_is_said().await.unwrap();
}
