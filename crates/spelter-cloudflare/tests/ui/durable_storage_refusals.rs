use spelter::prelude::*;
use spelter_cloudflare::durable::State;

fn pasted(state: &State, name: &str) -> Result<u64> {
    let sql = format!("DELETE FROM seats WHERE who = '{name}'");
    state.sql().execute(&*sql, &[])
}

async fn waits(state: &State) -> Result<()> {
    state.transaction(|| {
        state.alarm_time().await?;
        Ok(())
    })
}

async fn is_async(state: &State) -> Result<()> {
    state.transaction(|| async { Ok(()) })
}

fn main() {}
