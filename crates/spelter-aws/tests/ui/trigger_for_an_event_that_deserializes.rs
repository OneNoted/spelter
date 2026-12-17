//! A type that implements `Deserialize` is already an event: a caller
//! invokes the function with it as JSON. It cannot be a trigger of its own
//! as well. Deserialize a private type and convert it in `serve`, as the
//! `Trigger` documentation shows.

use serde::Deserialize;
use spelter::futures::future::LocalBoxFuture;
use spelter_aws::lambda::{self, Respond, Trigger};

#[derive(Deserialize)]
pub struct Tick {
    pub time: String,
}

impl Trigger for Tick {
    type Out = ();
    type Options = ();

    fn serve<B: Send + Sync + 'static>(
        given: B,
        respond: Respond<B, Self, ()>,
    ) -> LocalBoxFuture<'static, spelter::Result<()>> {
        lambda::serve_events(given, |tick: Tick| tick, respond)
    }
}

fn main() {}
