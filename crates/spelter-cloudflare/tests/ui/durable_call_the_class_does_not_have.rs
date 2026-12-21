use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Objects, State};

pub struct Room;

#[durable::object]
impl durable::Object for Room {
    const CLASS: &'static str = "Room";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(Room)
    }

    #[call]
    pub async fn say(&self, _: &(), line: String) -> Result<u64> {
        Ok(line.len() as u64)
    }
}

pub async fn caller(rooms: &Objects<Room>) -> Result<()> {
    let room = rooms.named("lobby")?;
    room.shout("hello".to_owned()).await?;
    let heard: String = room.say(5).await?;
    Ok(())
}

fn main() {}
