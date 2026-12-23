use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Objects, State};
use spelter_cloudflare::worker::{Request, Response};

pub struct Room {
    state: State,
}

#[durable::object]
impl durable::Object for Room {
    const CLASS: &'static str = "Room";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Room { state })
    }

    async fn fetch(&self, _: &(), _: Request) -> Result<Response> {
        Ok(Response::ok(self.state.id()))
    }

    /// Say a line in the room. Answers how many lines it has heard.
    #[call]
    pub async fn say(&self, _: &(), line: String) -> Result<u64> {
        Ok(line.len() as u64)
    }

    #[call]
    pub async fn said(
        &self,
        _: &(),
        n: u32,
        mut from: Option<u64>,
    ) -> Result<Result<Vec<String>, String>> {
        from.take();
        Ok(Ok(vec![n.to_string()]))
    }
}

pub struct Bell;

#[durable::object]
impl durable::Object for Bell {
    const CLASS: &'static str = "Bell";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(Bell)
    }

    #[call]
    pub async fn ring(&self, _: &()) -> Result<()> {
        Ok(())
    }

    #[call]
    pub async fn named(&self, _: &(), given: String, _: u64, argument0: u64) -> Result<u64> {
        Ok(given.len() as u64 + argument0)
    }
}

pub async fn caller(rooms: &Objects<Room>, request: Request) -> Result<Response> {
    let room = rooms.named("lobby")?;
    let heard: u64 = room.say("hello".to_owned()).await?;
    let said: Result<Vec<String>, String> = room.said(10, Some(heard)).await?;
    drop(said);
    room.fetch(request).await
}
