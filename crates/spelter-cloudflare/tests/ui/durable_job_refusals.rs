use spelter::Result;
use spelter_cloudflare::durable::{self, State};

pub struct Answers(State);

#[durable::object]
impl durable::Object for Answers {
    const CLASS: &'static str = "Answers";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Answers(state))
    }

    #[job]
    async fn count(&self, _: &(), seat: u32) -> Result<u32> {
        Ok(seat)
    }
}

pub struct Both(State);

#[durable::object]
impl durable::Object for Both {
    const CLASS: &'static str = "Both";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Both(state))
    }

    #[call]
    #[job]
    async fn give_up(&self, _: &(), seat: u32) -> Result<()> {
        self.0.kv().put("seat", &seat)
    }
}

pub struct Borrows(State);

#[durable::object]
impl durable::Object for Borrows {
    const CLASS: &'static str = "Borrows";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Borrows(state))
    }

    #[job]
    async fn tell(&self, _: &(), who: &str) -> Result<()> {
        self.0.kv().put("who", who)
    }
}

pub struct All(State);

#[durable::object]
impl durable::Object for All {
    const CLASS: &'static str = "All";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(All(state))
    }

    #[job]
    async fn all(&self, _: &()) -> Result<()> {
        Ok(())
    }
}

fn main() {}
