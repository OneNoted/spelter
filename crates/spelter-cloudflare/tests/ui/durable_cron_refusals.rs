use std::time::Duration;

use spelter::Result;
use spelter_cloudflare::durable::{self, State, cron};

pub struct Shop(State);

#[durable::object]
impl durable::Object for Shop {
    const CLASS: &'static str = "Shop";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        let jobs = state.jobs::<Self>();
        jobs.sweep("all").every(Duration::from_secs(600))?;
        jobs.sweep("a").cron(cron!("61 9 * * *"))?;
        jobs.sweep("b").cron(cron!("0 9 * * 1"))?;
        jobs.sweep("c").cron(cron!("0 0 30 2 *", "Europe/Stockholm"))?;
        Ok(Shop(state))
    }

    #[job]
    async fn sweep(&self, _: &()) -> Result<()> {
        Ok(())
    }
}

fn main() {}
