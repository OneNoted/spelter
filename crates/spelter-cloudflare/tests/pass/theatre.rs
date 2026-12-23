use std::time::Duration;

use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Alarm, State};

pub struct Theatre(State);

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Seat {
    id: u32,
    who: Option<String>,
}

#[durable::object]
impl durable::Object for Theatre {
    const CLASS: &'static str = "Theatre";
    const SCHEMA: &'static [&'static str] = &[
        include_str!("seats.sql"),
        "ALTER TABLE seats ADD COLUMN paid INTEGER NOT NULL DEFAULT 0",
    ];
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Theatre(state))
    }

    #[call]
    pub async fn hold(&self, _: &(), seat: u32, who: String) -> Result<()> {
        self.0.transaction(|| {
            let hold = "UPDATE seats SET who = ?2 WHERE id = ?1 AND who IS NULL";
            if self.0.sql().execute(hold, &[seat.into(), who.into()])? == 0 {
                return Err(spelter::Error::conflict(format!("seat {seat} is taken")));
            }
            self.0.set_alarm_in(Duration::from_secs(900))
        })
    }

    #[call]
    pub async fn free(&self, _: &()) -> Result<Vec<Seat>> {
        self.0.sql().query("SELECT id, who FROM seats WHERE who IS NULL", &[])
    }

    #[call]
    pub async fn visit(&self, _: &()) -> Result<u64> {
        let visits = self.0.kv().get("visits")?.unwrap_or(0) + 1;
        self.0.kv().put("visits", &visits)?;
        Ok(visits)
    }

    async fn alarm(&self, _: &(), _: Alarm) -> Result<()> {
        let give_up = "UPDATE seats SET who = NULL WHERE paid = ?1";
        self.0.sql().execute(give_up, &[false.into()]).map(drop)
    }
}

#[cfg(feature = "testing")]
use spelter_cloudflare::durable::Objects;

#[cfg(feature = "testing")]
async fn a_seat_nobody_pays_for_is_free_again() -> Result<()> {
    let theatres = Objects::<Theatre>::running(());
    let royal = theatres.named("royal")?;
    royal.hold(1, "ada".to_owned()).await?;
    assert_eq!(royal.free().await?.len(), 2);

    theatres.restart(&royal)?;
    theatres.advance(Duration::from_secs(900)).await?;
    assert_eq!(royal.free().await?.len(), 3);
    Ok(())
}

#[cfg(not(feature = "testing"))]
fn main() {}

#[cfg(feature = "testing")]
#[tokio::main]
async fn main() {
    a_seat_nobody_pays_for_is_free_again().await.unwrap();
}
