use std::time::Duration;

use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Alarm, State};

/// Schedules jobs and notes which run, and when.
pub struct Errands(State);

impl Errands {
    fn note(&self, what: &str) -> Result<()> {
        let mut noted: Vec<String> = self.0.kv().get("noted")?.unwrap_or_default();
        noted.push(what.to_owned());
        self.0.kv().put("noted", &noted)
    }
}

const TICK: Duration = Duration::from_millis(300);

#[durable::object]
impl durable::Object for Errands {
    const CLASS: &'static str = "Errands";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Errands(state))
    }

    async fn alarm(&self, _: &(), alarm: Alarm) -> Result<()> {
        let unset = self.0.alarm_time().await?.is_none();
        self.note(&format!("alarm {} {unset}", alarm.retries))?;
        match alarm.retries {
            0 => Err(spelter::Error::msg("the alarm fails once")),
            _ => Ok(()),
        }
    }

    #[job]
    async fn errand(&self, _: &(), what: String, last: bool) -> Result<()> {
        self.note(&what)?;
        match last {
            true => self
                .0
                .jobs::<Self>()
                .errand("after")
                .after(TICK, "the next".to_owned(), false),
            false => Ok(()),
        }
    }

    #[job]
    async fn fail(&self, _: &()) -> Result<()> {
        let failed = self.0.kv().get("failed")?.unwrap_or(0) + 1;
        self.0.kv().put("failed", &failed)?;
        let kept = self.0.jobs::<Self>().fail("x").stored()?;
        let kept = kept.map(|job| (job.failed, job.error));
        self.note(&format!("fail {failed} {kept:?}"))?;
        match failed {
            1 => Err(spelter::Error::msg("the job fails once")),
            _ => Ok(()),
        }
    }

    #[job]
    async fn die(&self, _: &()) -> Result<()> {
        let before = self
            .0
            .jobs::<Self>()
            .die("x")
            .stored()?
            .map(|job| job.failed);
        match before {
            Some(1) => panic!("the job die of Errands panics on purpose"),
            _ => self.note(&format!("died {before:?}")),
        }
    }

    #[job]
    async fn wipe(&self, _: &()) -> Result<()> {
        self.0.delete_all().await?;
        let new = self.0.jobs::<Self>().errand("new");
        new.after(TICK, "new".to_owned(), false)
    }

    #[call]
    pub async fn go(&self, _: &()) -> Result<()> {
        let jobs = self.0.jobs::<Self>();
        jobs.errand("b").after(TICK * 3, "third".to_owned(), true)?;
        jobs.errand("a").after(TICK, "replaced".to_owned(), false)?;
        jobs.errand("a")
            .after(TICK * 2, "second".to_owned(), false)?;
        jobs.errand("c")
            .after(TICK, "cancelled".to_owned(), false)?;
        jobs.errand("c").cancel()?;
        jobs.fail("x").after(TICK * 4)?;
        self.0.set_alarm_in(TICK)?;
        let undone = self.0.transaction(|| {
            jobs.errand("d").after(TICK, "undone".to_owned(), false)?;
            self.0.set_alarm_in(TICK * 9)?;
            Err::<(), _>(spelter::Error::msg("undone"))
        });
        self.note(&format!(
            "{} stored, {}",
            jobs.all()?.len(),
            undone.is_err()
        ))
    }

    #[call]
    pub async fn die_once(&self, _: &()) -> Result<()> {
        self.0.jobs::<Self>().die("x").after(Duration::ZERO)
    }

    #[call]
    pub async fn wipe_once(&self, _: &()) -> Result<()> {
        let jobs = self.0.jobs::<Self>();
        jobs.wipe("x").after(Duration::ZERO)?;
        jobs.errand("old").after(TICK, "old".to_owned(), false)
    }

    #[call]
    pub async fn noted(&self, _: &()) -> Result<(Vec<String>, usize)> {
        let noted = self.0.kv().get("noted")?.unwrap_or_default();
        Ok((noted, self.0.jobs::<Self>().all()?.len()))
    }
}
