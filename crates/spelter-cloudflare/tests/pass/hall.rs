use std::time::Duration;

use spelter::prelude::*;
use spelter_cloudflare::durable::{self, State};

pub struct Hall(State);

#[durable::object]
impl durable::Object for Hall {
    const CLASS: &'static str = "Hall";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Hall(state))
    }

    #[job]
    async fn give_up(&self, _: &(), seat: u32) -> Result<()> {
        self.0.kv().delete(&format!("seat-{seat}")).map(drop)
    }

    #[call]
    pub async fn hold(&self, _: &(), seat: u32, who: String) -> Result<()> {
        let id = format!("seat-{seat}");
        self.0.transaction(|| {
            self.0.kv().put(&id, &who)?;
            let minutes = Duration::from_secs(15 * 60);
            self.0.jobs::<Self>().give_up(&id).after(minutes, seat)
        })
    }

    #[call]
    pub async fn pay(&self, _: &(), seat: u32) -> Result<bool> {
        self.0
            .jobs::<Self>()
            .give_up(format!("seat-{seat}"))
            .cancel()
    }
}

#[tokio::test]
async fn a_seat_nobody_pays_for_is_given_up_by_its_job() {
    let halls = durable::Objects::<Hall>::running(());
    let one = halls.named("one").unwrap();
    one.hold(4, "ada".to_owned()).await.unwrap();
    assert!(one.pay(4).await.unwrap());
    assert!(!one.pay(4).await.unwrap());
    one.hold(5, "bob".to_owned()).await.unwrap();
    halls.advance(Duration::from_secs(900)).await.unwrap();
    assert!(!one.pay(5).await.unwrap());
}
