//! Schedules: a Worker whose handler takes a [`Tick`] runs on the cron
//! schedules given with [`Draft::cron`](crate::worker::Draft::cron).
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{cron, worker::Worker};
//!
//! async fn tidy(_deps: &(), tick: cron::Tick) -> Result<()> {
//!     spelter_cloudflare::log!("{} fired", tick.cron);
//!     Ok(())
//! }
//!
//! declare! {
//!     pub Tidy: Worker<()> = Worker::new("Tidy").handler(tidy).cron(cron!("0 * * * *"));
//! }
//! ```

pub(crate) use expression::civil;
pub use expression::{Cron, InUtc, ZonedCron};

use crate::worker::{Answer, Respond, Trigger, Worker, slot};

mod expression;

/// One run of a schedule.
#[derive(Clone, Debug, PartialEq)]
pub struct Tick {
    /// As declared.
    pub cron: String,
    /// When it was due, in [milliseconds since the Unix epoch](https://developers.cloudflare.com/workers/runtime-apis/handlers/scheduled/#properties).
    pub scheduled_time: f64,
}

impl Tick {
    /// For calling a handler in a test.
    pub fn new(cron: impl Into<String>, scheduled_time: f64) -> Self {
        Tick {
            cron: cron.into(),
            scheduled_time,
        }
    }
}

impl From<::worker::ScheduledEvent> for Tick {
    fn from(event: ::worker::ScheduledEvent) -> Self {
        Tick {
            cron: event.cron(),
            scheduled_time: event.schedule(),
        }
    }
}

impl Trigger for Tick {
    type Slot = slot::Schedule;
    type Out = ();

    fn attach<B: 'static>(worker: &mut Worker<B>, respond: Respond<B, Self, ()>) {
        worker.handlers.scheduled = Some(respond);
    }
}

impl Answer<Tick> for spelter::Result<()> {
    fn answer(self) -> spelter::Result<()> {
        self
    }
}
