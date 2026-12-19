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
