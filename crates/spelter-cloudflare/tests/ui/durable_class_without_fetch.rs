use spelter_cloudflare::durable::{self, State};

pub struct Counter;

impl durable::Object for Counter {
    const CLASS: &'static str = "Counter";
    type Given = ();

    async fn start(_: State, _: &()) -> spelter::Result<Self> {
        Ok(Counter)
    }
}

fn main() {}
