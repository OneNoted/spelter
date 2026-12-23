use std::time::Duration;

use spelter::prelude::*;
use spelter_cloudflare::{
    cron,
    durable::{self, State},
};

pub struct Shop(State);

#[durable::object]
impl durable::Object for Shop {
    const CLASS: &'static str = "Shop";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        let jobs = state.jobs::<Self>();
        jobs.sweep("all").every(Duration::from_secs(600))?;
        jobs.report("daily").cron(cron!("0 9 * * MON-FRI", "Europe/Stockholm"), 7)?;
        Ok(Shop(state))
    }

    #[job]
    async fn sweep(&self, _: &()) -> Result<()> {
        self.0.kv().delete("old").map(drop)
    }

    #[job]
    async fn report(&self, _: &(), days: u32) -> Result<()> {
        self.0.kv().put("report", &days)
    }
}

fn main() {}
