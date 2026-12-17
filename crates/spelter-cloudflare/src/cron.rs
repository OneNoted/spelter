//! Schedules: a Worker whose handler takes a [`Tick`] runs on the cron
//! schedules given with [`Draft::cron`](crate::worker::Draft::cron).
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{cron, worker::{self, Worker}};
//!
//! async fn tidy(_: &(), tick: cron::Tick) -> worker::Result<()> {
//!     spelter_cloudflare::log!("{} fired", tick.cron);
//!     Ok(())
//! }
//!
//! declare! {
//!     pub Tidy: Worker<()> = Worker::new("Tidy").handler(tidy).cron("0 * * * *");
//! }
//! ```

use crate::worker::{self, Answer, Error, Respond, Trigger, Worker, slot};

/// One run of a schedule.
#[derive(Clone, Debug, PartialEq)]
pub struct Tick {
    /// The schedule that fired, as declared.
    pub cron: String,
    /// When it was due, in milliseconds since the Unix epoch.
    pub scheduled_time: f64,
}

impl Tick {
    /// A tick of `cron` due at `scheduled_time`, to call a handler in a
    /// test.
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

impl<Err: Into<Error>> Answer<Tick> for std::result::Result<(), Err> {
    fn answer(self) -> worker::Result<()> {
        self.map_err(Into::into)
    }
}

impl Answer<Tick> for () {
    fn answer(self) -> worker::Result<()> {
        Ok(())
    }
}
