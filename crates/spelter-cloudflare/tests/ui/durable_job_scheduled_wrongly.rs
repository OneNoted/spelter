use std::time::Duration;

use spelter::Result;
use spelter_cloudflare::durable::{self, State};

pub struct Theatre(State);

#[durable::object]
impl durable::Object for Theatre {
    const CLASS: &'static str = "Theatre";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Theatre(state))
    }

    #[job]
    async fn give_up(&self, _: &(), seat: u32) -> Result<()> {
        self.0.kv().put("seat", &seat)
    }

    #[call]
    pub async fn hold(&self, _: &(), seat: String) -> Result<()> {
        let jobs = self.0.jobs::<Self>();
        jobs.give_up("seat-4").after(Duration::from_secs(900), seat)?;
        jobs.give_up("seat-4").after(Duration::from_secs(900))?;
        jobs.give_in("seat-4").cancel()?;
        Ok(())
    }
}

fn main() {}
