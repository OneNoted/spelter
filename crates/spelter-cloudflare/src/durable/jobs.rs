use std::marker::PhantomData;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use spelter::{Error, Result};

use super::storage::{Alarm, milliseconds};
use super::{Object, State};
use crate::calls::{Outcome, finite};
use crate::cron::{ZonedCron, civil};
use crate::d1::Value;

const TABLE: &str = "CREATE TABLE IF NOT EXISTS spelter_jobs (
    n INTEGER PRIMARY KEY,
    job TEXT NOT NULL,
    id TEXT NOT NULL,
    arguments TEXT NOT NULL,
    first INTEGER NOT NULL,
    due INTEGER NOT NULL,
    failed INTEGER NOT NULL DEFAULT 0,
    since INTEGER,
    error TEXT,
    UNIQUE (job, id)
)";

/// The object's own alarm, among its jobs.
const ALARM: &str = "";

/// Is kept while more than one job runs, and always due. A ring that finds it
/// knows that the one before stopped halfway.
const MARK: &str = "INSERT INTO spelter_jobs (n, job, id, arguments, first, due)
    VALUES (0, '', 'ring', '', ?1, ?1)";

/// [As often as Cloudflare](https://developers.cloudflare.com/durable-objects/api/alarms/).
const MOST_RETRIES: u32 = 6;

const LONGEST_PAUSE: u64 = 3600;

/// How a job runs again after it is done, stored behind its arguments.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Repeats {
    Every(u64),
    Cron(String, Option<String>),
}

impl Repeats {
    /// The first time after `now`, so that those missed meanwhile are one.
    fn next(&self, first: u64, now: u64) -> Result<u64> {
        match self {
            Repeats::Every(pause) => Ok(first + pause * ((now.max(first) - first) / pause + 1)),
            Repeats::Cron(text, zone) => {
                let cron = ZonedCron::stored(text.clone(), zone.clone());
                cron.after(now as i64).map(|next| next as u64)
            }
        }
    }

    fn shown(&self) -> String {
        match self {
            Repeats::Every(pause) => format!("every {:?}", Duration::from_millis(*pause)),
            Repeats::Cron(text, zone) => ZonedCron::stored(text.clone(), zone.clone()).to_string(),
        }
    }
}

/// The jobs of an object of the class `C`, from [`State::jobs`]. Each method
/// marked `#[job]` is one here, by its name: give it the ID, then say when.
pub struct Jobs<C> {
    state: State,
    class: PhantomData<fn() -> C>,
}

/// A job as the object keeps it, from [`Jobs::all`].
#[derive(Clone)]
pub struct Stored {
    /// The method.
    pub job: String,
    pub id: String,
    /// When it runs next.
    pub due: SystemTime,
    /// How often it failed since it last succeeded or was scheduled.
    pub failed: u32,
    /// When it failed first.
    pub since: Option<SystemTime>,
    /// Why it failed last.
    pub error: Option<String>,
    /// How it runs again once it is done, such as `every 60s` or `0 9 * * * in
    /// UTC`.
    pub repeats: Option<String>,
    n: u64,
    state: State,
}

impl std::fmt::Debug for Stored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stored")
            .field("job", &self.job)
            .field("id", &self.id)
            .field("due", &self.due)
            .field("failed", &self.failed)
            .field("since", &self.since)
            .field("error", &self.error)
            .field("repeats", &self.repeats)
            .finish()
    }
}

impl Stored {
    /// Forget it. This also works for a job whose method the program no longer
    /// has. `false` when it is gone already, or was scheduled again since.
    pub fn cancel(&self) -> Result<bool> {
        self.state.forget("n = ?1", &[(self.n as i64).into()])
    }
}

/// How a ring makes sure that a job which stops the object is counted: by waiting
/// until that is on disk before each job, unless many run and none did so yet.
#[derive(Clone, Copy, PartialEq)]
enum Ring {
    One,
    Many,
    AfterOneThatStopped,
}

#[derive(Deserialize)]
struct Number {
    n: Option<u64>,
}

#[derive(Deserialize)]
struct Due {
    due: Option<u64>,
}

#[derive(Deserialize)]
struct Row {
    n: u64,
    job: String,
    id: String,
    arguments: String,
    first: u64,
    due: u64,
    failed: u32,
    since: Option<u64>,
    error: Option<String>,
}

impl Row {
    /// Its form and arguments, and how it repeats.
    fn parts(&self) -> (&str, Option<Repeats>) {
        let lines = self.arguments.match_indices('\n').nth(1);
        let Some((at, _)) = lines else {
            return (&self.arguments, None);
        };
        let repeats = serde_json::from_str(&self.arguments[at + 1..]).ok();
        (&self.arguments[..at], repeats)
    }
}

#[doc(hidden)]
pub struct Job {
    state: State,
    class: &'static str,
    name: &'static str,
    shape: &'static str,
    id: String,
}

fn moment(milliseconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(milliseconds)
}

fn written(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    let (days, second) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil(days as i64);
    let (hour, minute) = (second / 3600, second / 60 % 60);
    format!("{year}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

fn pause(failed: u32) -> u64 {
    LONGEST_PAUSE.min(1 << failed.min(12))
}

impl<C: Object> Jobs<C> {
    #[doc(hidden)]
    pub fn __job(&self, name: &'static str, shape: &'static str, id: impl Into<String>) -> Job {
        Job {
            state: self.state.clone(),
            class: C::CLASS,
            name,
            shape,
            id: id.into(),
        }
    }

    /// Every job the object keeps, the next one first. Also those whose method
    /// the program no longer has.
    pub fn all(&self) -> Result<Vec<Stored>> {
        self.state.stored("job <> '' ORDER BY due, n", &[])
    }
}

impl Job {
    pub fn at(self, time: SystemTime, arguments: impl Serialize) -> Result<()> {
        self.keep(milliseconds(time)? as u64, arguments, None)
    }

    pub fn after(self, delay: Duration, arguments: impl Serialize) -> Result<()> {
        self.keep(self.state.now() + delay.as_millis() as u64, arguments, None)
    }

    pub fn every(self, pause: Duration, arguments: impl Serialize) -> Result<()> {
        if pause < Duration::from_secs(1) {
            return Err(Error::invalid(format!(
                "the job {} cannot run every {pause:?}: a second is the least",
                self.name
            )));
        }
        let repeats = Repeats::Every(pause.as_millis() as u64);
        self.repeat(repeats, arguments)
    }

    pub fn cron(self, when: ZonedCron, arguments: impl Serialize) -> Result<()> {
        let (text, zone) = when.into_parts();
        self.repeat(Repeats::Cron(text, zone), arguments)
    }

    fn repeat(self, repeats: Repeats, arguments: impl Serialize) -> Result<()> {
        let now = self.state.now();
        self.keep(repeats.next(now, now)?, arguments, Some(repeats))
    }

    pub fn cancel(self) -> Result<bool> {
        let which = [self.name.into(), (&self.id).into()];
        self.state.forget("job = ?1 AND id = ?2", &which)
    }

    pub fn stored(self) -> Result<Option<Stored>> {
        let which = [self.name.into(), (&self.id).into()];
        let stored = self.state.stored("job = ?1 AND id = ?2", &which)?;
        Ok(stored.into_iter().next())
    }

    fn keep(&self, due: u64, arguments: impl Serialize, repeats: Option<Repeats>) -> Result<()> {
        let (name, class) = (self.name, self.state.class());
        if class != self.class {
            return Err(Error::invalid(format!(
                "an object of the class {class} cannot keep the job {name} of the class {}: write jobs::<Self>()",
                self.class
            )));
        }
        if let Some(why) = finite::unwritable(&arguments) {
            return Err(Error::invalid(format!(
                "the job {name} of the class {class} cannot keep its arguments: they hold {why}"
            )));
        }
        let arguments = serde_json::to_string(&arguments)?;
        let mut arguments = format!("{}\n{arguments}", self.shape);
        if let Some(repeats) = &repeats {
            arguments = format!("{arguments}\n{}", serde_json::to_string(repeats)?);
            // An object can say so each time it starts, and keeps its rhythm.
            let same = "job = ?1 AND id = ?2 AND arguments = ?3";
            let which = [name.into(), (&self.id).into(), (&arguments).into()];
            if !self.state.stored(same, &which)?.is_empty() {
                return Ok(());
            }
        }
        self.state.keep(name, &self.id, &arguments, due)
    }
}

impl State {
    /// The jobs of this object, to schedule, cancel and list them.
    ///
    /// A job is a method of the class marked `#[job]`, inside
    /// [`object`](super::object). It takes what a call takes and returns
    /// `Result<()>`:
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use spelter::prelude::*;
    /// # use spelter_cloudflare::durable::{self, State};
    /// pub struct Theatre(State);
    ///
    /// #[durable::object]
    /// impl durable::Object for Theatre {
    ///     const CLASS: &'static str = "Theatre";
    ///     type Given = ();
    ///
    ///     async fn start(state: State, _: &()) -> Result<Self> {
    ///         Ok(Theatre(state))
    ///     }
    ///
    ///     #[job]
    ///     async fn give_up(&self, _: &(), seat: u32) -> Result<()> {
    ///         self.0.kv().delete(&format!("seat-{seat}")).map(drop)
    ///     }
    ///
    ///     #[call]
    ///     pub async fn hold(&self, _: &(), seat: u32, who: String) -> Result<()> {
    ///         let (id, minutes) = (format!("seat-{seat}"), Duration::from_secs(900));
    ///         self.0.transaction(|| {
    ///             self.0.kv().put(&id, &who)?;
    ///             self.0.jobs::<Self>().give_up(&id).after(minutes, seat)
    ///         })
    ///     }
    ///
    ///     #[call]
    ///     pub async fn pay(&self, _: &(), seat: u32) -> Result<bool> {
    ///         self.0.jobs::<Self>().give_up(format!("seat-{seat}")).cancel()
    ///     }
    /// }
    /// ```
    ///
    /// The ID is the job's own: scheduling `give_up` for the same ID again
    /// replaces it, and another method can use the same ID.
    ///
    /// **A job runs at least once, so it can run twice.** One that fails runs
    /// again after 2 seconds, then after twice as long each time, up to once an
    /// hour, until it succeeds or is cancelled. Due jobs run one after the other.
    ///
    /// `every` and `cron` run a job until it is cancelled. **Saying the same again
    /// changes nothing**, so [`Object::start`](super::Object::start) can do it each
    /// time. One that fails is tried again as above, and at its next regular time at
    /// the latest:
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use spelter::prelude::*;
    /// # use spelter_cloudflare::{cron, durable::{self, State}};
    /// pub struct Shop(State);
    ///
    /// #[durable::object]
    /// impl durable::Object for Shop {
    ///     const CLASS: &'static str = "Shop";
    ///     type Given = ();
    ///
    ///     async fn start(state: State, _: &()) -> Result<Self> {
    ///         let jobs = state.jobs::<Self>();
    ///         jobs.sweep("all").every(Duration::from_secs(600))?;
    ///         let nine = cron!("0 9 * * MON-FRI", "Europe/Stockholm");
    ///         jobs.report("daily").cron(nine, 7)?;
    ///         Ok(Shop(state))
    ///     }
    ///
    ///     #[job]
    ///     async fn sweep(&self, _: &()) -> Result<()> {
    ///         self.0.kv().delete("old").map(drop)
    ///     }
    ///
    ///     #[job]
    ///     async fn report(&self, _: &(), days: u32) -> Result<()> {
    ///         self.0.kv().put("report", &days)
    ///     }
    /// }
    /// ```
    pub fn jobs<C: Object>(&self) -> Jobs<C> {
        Jobs {
            state: self.clone(),
            class: PhantomData,
        }
    }

    fn rows<T: DeserializeOwned>(&self, sql: &'static str, params: &[Value]) -> Result<Vec<T>> {
        self.sql().unprepared(&sql.into(), params)?.all()
    }

    fn stored(&self, which: &str, params: &[Value]) -> Result<Vec<Stored>> {
        if !self.keeps_jobs()? {
            return Ok(Vec::new());
        }
        let rows = format!("SELECT * FROM spelter_jobs WHERE {which}");
        let rows = super::Statement::unchecked(rows);
        let rows: Vec<Row> = self.sql().unprepared(&rows, params)?.all()?;
        Ok((rows.into_iter())
            .map(|row| Stored {
                repeats: row.parts().1.map(|repeats| repeats.shown()),
                job: row.job,
                id: row.id,
                due: moment(row.due),
                failed: row.failed,
                since: row.since.map(moment),
                error: row.error,
                n: row.n,
                state: self.clone(),
            })
            .collect())
    }

    /// Whether the object ever kept one, which a class can that has none now.
    pub(super) fn keeps_jobs(&self) -> Result<bool> {
        if let Some(known) = self.steps.jobs.get() {
            return Ok(known);
        }
        let table = "SELECT name FROM sqlite_master WHERE name = 'spelter_jobs'";
        let known = !self.rows::<serde::de::IgnoredAny>(table, &[])?.is_empty();
        if known {
            let last = self.rows::<Number>("SELECT MAX(n) AS n FROM spelter_jobs", &[])?;
            let last = last.first().and_then(|last| last.n).unwrap_or_default();
            let before = self.steps.last_job.get();
            self.steps.last_job.set(before.max(last));
        }
        self.steps.jobs.set(Some(known));
        Ok(known)
    }

    fn keep(&self, job: &str, id: &str, arguments: &str, due: u64) -> Result<()> {
        if !self.keeps_jobs()? {
            self.rows::<Row>(TABLE, &[])?;
            self.steps.jobs.set(Some(true));
        }
        // A job that runs, or that a program has listed, is known by its number. So
        // no other gets the same while the object runs, whatever was deleted.
        // https://sqlite.org/autoinc.html
        let n = self.steps.last_job.get() + 1;
        self.steps.last_job.set(n);
        let before = "SELECT due FROM spelter_jobs WHERE job = ?1 AND id = ?2";
        let before = self.rows::<Due>(before, &[job.into(), id.into()])?;
        let keep = "INSERT OR REPLACE INTO spelter_jobs (n, job, id, arguments, first, due)
            VALUES (?1, ?2, ?3, ?4, ?5, ?5)";
        let (n, at) = ((n as i64).into(), (due as i64).into());
        self.rows::<Row>(keep, &[n, job.into(), id.into(), arguments.into(), at])?;
        self.moved(before.first().and_then(|before| before.due), Some(due))
    }

    fn forget(&self, which: &str, params: &[Value]) -> Result<bool> {
        if !self.keeps_jobs()? {
            return Ok(false);
        }
        let forget = format!("DELETE FROM spelter_jobs WHERE {which} RETURNING due");
        let forget = super::Statement::unchecked(forget);
        let gone: Vec<Due> = self.sql().unprepared(&forget, params)?.all()?;
        let Some(gone) = gone.first() else {
            return Ok(false);
        };
        self.moved(gone.due, None)?;
        Ok(true)
    }

    /// Set the real alarm anew when a job that was due at `from`, and is now at
    /// `to`, can change which is the earliest.
    fn moved(&self, from: Option<u64>, to: Option<u64>) -> Result<()> {
        match (self.steps.real.get(), to) {
            (Some(None), to) => self.arm(to),
            (Some(Some(real)), Some(to)) if to <= real => self.arm(Some(to)),
            (Some(Some(real)), _) if from.is_none_or(|from| from > real) => Ok(()),
            _ => self.rearm(),
        }
    }

    fn arm(&self, at: Option<u64>) -> Result<()> {
        if self.steps.real.get() != Some(at) {
            self.set_real_alarm(at)?;
            self.steps.real.set(Some(at));
        }
        Ok(())
    }

    fn earliest(&self) -> Result<Option<u64>> {
        let earliest = "SELECT MIN(due) AS due FROM spelter_jobs";
        let earliest = self.rows::<Due>(earliest, &[])?;
        Ok(earliest.first().and_then(|earliest| earliest.due))
    }

    fn rearm(&self) -> Result<()> {
        match self.keeps_jobs()? {
            true => self.arm(self.earliest()?),
            false => Ok(()),
        }
    }

    /// Bring the one real alarm and the jobs together, before the object starts:
    /// an alarm from before the class had jobs, or jobs that came back with a
    /// restore.
    pub(super) async fn adopt_alarm(&self) -> Result<()> {
        if !self.steps.has_jobs {
            return Ok(());
        }
        let real = self.real_alarm().await?;
        self.steps.real.set(Some(real));
        match (self.keeps_jobs()?, real) {
            (false, Some(due)) => self.keep(ALARM, ALARM, "", due),
            _ => self.rearm(),
        }
    }

    pub(super) fn own_alarm(&self) -> Result<Option<u64>> {
        let own = "SELECT * FROM spelter_jobs WHERE job = '' AND id = ''";
        let own = self.rows::<Row>(own, &[])?.into_iter().next();
        let rings = self.steps.rings.get();
        Ok(own.filter(|own| Some(own.n) != rings).map(|own| own.due))
    }

    pub(super) fn set_own_alarm(&self, due: Option<u64>) -> Result<()> {
        match due {
            Some(due) => self.keep(ALARM, ALARM, "", due),
            None => self.forget("job = '' AND id = ''", &[]).map(drop),
        }
    }

    /// The real alarm rang: run what is due, one after the other.
    pub(super) async fn run_jobs<C: Object>(
        &self,
        object: &C,
        given: &C::Given,
        alarm: Alarm,
    ) -> Result<()> {
        let rang = alarm.scheduled.duration_since(UNIX_EPOCH);
        let until = self.now().max(rang.unwrap_or_default().as_millis() as u64);
        self.steps.real.set(None);
        let due = "SELECT n FROM spelter_jobs WHERE due <= ?1 ORDER BY due, n";
        let due = self.rows::<Number>(due, &[(until as i64).into()])?;
        let mut due: Vec<u64> = due.into_iter().filter_map(|due| due.n).collect();
        let stopped = due.contains(&0);
        due.retain(|n| *n != 0);
        let ring = match due.len() {
            _ if stopped => Ring::AfterOneThatStopped,
            0 | 1 => Ring::One,
            _ => Ring::Many,
        };
        if ring == Ring::Many {
            self.rows::<Row>(MARK, &[(until as i64).into()])?;
        }
        if ring != Ring::One {
            self.arm(Some(until))?;
        }
        if ring == Ring::Many {
            self.synced().await?;
        }
        for n in due {
            if !self.keeps_jobs()? {
                break;
            }
            let row = "SELECT * FROM spelter_jobs WHERE n = ?1 AND due <= ?2";
            let row = self.rows::<Row>(row, &[(n as i64).into(), (until as i64).into()])?;
            if let Some(row) = row.into_iter().next() {
                self.run_job(object, given, row, (until, ring)).await?;
            }
        }
        if ring != Ring::One && self.keeps_jobs()? {
            self.rows::<Row>("DELETE FROM spelter_jobs WHERE n = 0", &[])?;
        }
        self.rearm()
    }

    async fn run_job<C: Object>(
        &self,
        object: &C,
        given: &C::Given,
        row: Row,
        (until, ring): (u64, Ring),
    ) -> Result<()> {
        let own = row.job == ALARM;
        let given_up = own && row.failed > MOST_RETRIES;
        let (n, failed) = (row.n as i64, row.failed + u32::from(!given_up));
        let now = self.now().max(until);
        let since = row.since.unwrap_or(now);
        let (asked, repeats) = row.parts();
        let retry = now + pause(failed) * 1000;
        let regular = repeats.as_ref().map(|repeats| repeats.next(row.first, now));
        let (regular, unread) = match regular.transpose() {
            Ok(regular) => (regular, None),
            Err(error) => (None, Some(error)),
        };
        let retry = regular.map_or(retry, |regular| retry.min(regular));
        // An object that dies in a job finds the next try on disk.
        // https://developers.cloudflare.com/durable-objects/api/alarms/#alarm
        let begun = "UPDATE spelter_jobs SET failed = ?2, since = ?3, due = ?4,
            error = 'the object stopped before it was done' WHERE n = ?1";
        let times = [failed.into(), (since as i64).into(), (retry as i64).into()];
        if !given_up {
            self.rows::<Row>(begun, &[&[n.into()], &times[..]].concat())?;
            if ring == Ring::One {
                self.rearm()?;
            }
            if ring != Ring::Many {
                self.synced().await?;
            }
        }
        self.steps.rings.set(own.then_some(row.n));
        let done = match (own, unread) {
            (_, Some(error)) => Err(error),
            (true, _) if given_up => Err(Error::msg(row.error.clone().unwrap_or_default())),
            (true, _) => {
                let scheduled = moment(row.first);
                let retries = row.failed;
                object.alarm(given, Alarm { scheduled, retries }).await
            }
            (false, _) => ran(object.__job(given, &row.job, asked).await, &row),
        };
        self.steps.rings.set(None);
        let next = match &repeats {
            Some(repeats) if done.is_ok() => {
                (repeats.next(row.first, self.now().max(until))).map(Some)
            }
            _ => Ok(None),
        };
        let (done, next) = match next {
            Ok(next) => (done, next),
            Err(error) => (Err(error), None),
        };
        let over = done.is_ok() || (own && failed > MOST_RETRIES);
        // It can have been cancelled or scheduled anew while it ran.
        // https://sqlite.org/lang_returning.html
        let error = done.as_ref().err().map(ToString::to_string);
        let (ended, with) = match (next, over) {
            (Some(next), _) => (
                "UPDATE spelter_jobs SET first = ?2, due = ?2, failed = 0, since = NULL,
                error = NULL WHERE n = ?1 RETURNING n",
                vec![n.into(), (next as i64).into()],
            ),
            (None, true) => (
                "DELETE FROM spelter_jobs WHERE n = ?1 RETURNING n",
                vec![n.into()],
            ),
            (None, false) => (
                "UPDATE spelter_jobs SET error = ?2 WHERE n = ?1 RETURNING n",
                vec![n.into(), error.into()],
            ),
        };
        let ours = self.keeps_jobs()? && !self.rows::<Number>(ended, &with)?.is_empty();
        let error = done.err().map(|error| {
            let what = match own {
                true => format!("the alarm of the class {}", C::CLASS),
                false => format!("the job {} {:?} of the class {}", row.job, row.id, C::CLASS),
            };
            let often = match failed {
                1 => "failed".to_owned(),
                _ => format!("failed {failed} times since {}", written(since)),
            };
            let then = match (over, (retry - now).div_ceil(1000)) {
                _ if !ours => "was cancelled or scheduled anew meanwhile".to_owned(),
                (true, _) => "is given up, as Cloudflare does".to_owned(),
                (_, LONGEST_PAUSE) => "runs again in an hour".to_owned(),
                (_, 1) => "runs again in a second".to_owned(),
                (_, pause) => format!("runs again in {pause} seconds"),
            };
            let stop = match C::JOBS.iter().any(|(name, _)| *name == row.job) {
                _ if own || !ours => String::new(),
                true => format!(
                    ". To stop it, call jobs::<{}>().{}({:?}).cancel()",
                    C::CLASS,
                    row.job,
                    row.id
                ),
                false => format!(
                    ". To stop it, call cancel() on it in jobs::<{}>().all()",
                    C::CLASS
                ),
            };
            error.context(format!("{what} {often} and {then}{stop}"))
        });
        self.job_ended(&row.job, &row.id, error);
        Ok(())
    }
}

fn ran(outcome: Outcome, row: &Row) -> Result<()> {
    let stored = row.arguments.split('\n').next().unwrap_or_default();
    Err(match outcome {
        Outcome::Answered(_) => return Ok(()),
        Outcome::Failed(error) => error,
        Outcome::Unwritable(why) => Error::msg(why),
        Outcome::Unknown => Error::not_found(format!(
            "it was stored as `{stored}`, and this program has no such job"
        )),
        Outcome::Changed { ours, theirs } => Error::invalid(format!(
            "it was stored as `{theirs}`, and this program has `{ours}`"
        )),
        Outcome::Unread(error) => Error::invalid(format!(
            "it was stored as `{stored}`, and its arguments cannot be read: {error}"
        )),
    })
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;
    use crate::durable::{Bookmark, Objects, object};

    const SECOND: Duration = Duration::from_secs(1);

    /// Notes what it ran, in order.
    struct Errands(State);

    impl Errands {
        fn note(&self, what: &str) -> Result<()> {
            let mut noted: Vec<String> = self.0.kv().get("noted")?.unwrap_or_default();
            noted.push(what.to_owned());
            self.0.kv().put("noted", &noted)
        }
    }

    #[object]
    impl Object for Errands {
        const CLASS: &'static str = "Errands";
        type Given = ();

        async fn start(state: State, _: &()) -> Result<Self> {
            Ok(Errands(state))
        }

        async fn alarm(&self, _: &(), alarm: Alarm) -> Result<()> {
            let unset = self.0.alarm_time().await?.is_none();
            self.note(&format!("alarm {} {unset}", alarm.retries))?;
            match self.0.kv().get::<u64>("alarms")?.unwrap_or(0) {
                0 => Ok(()),
                99 => Err(Error::msg("the alarm is broken")),
                77 => self.0.restart("the alarm is deadly").await?,
                60 => self.0.delete_all().await,
                61 => {
                    self.0.delete_all().await?;
                    Err(Error::msg("and failed"))
                }
                50 => {
                    self.0.delete_all().await?;
                    self.0.set_alarm_in(SECOND * 2)?;
                    let set = self.0.alarm_time().await?.is_some();
                    self.note(&format!("began anew {set}"))
                }
                more => {
                    self.0.kv().put("alarms", &(more - 1))?;
                    self.0.set_alarm_in(SECOND * 2)
                }
            }
        }

        #[job]
        async fn errand(&self, _: &(), what: String) -> Result<()> {
            for _ in what.chars() {
                tokio::task::yield_now().await;
            }
            self.note(&what)
        }

        /// Fails until the time has come.
        #[job]
        async fn wait(&self, _: &(), until: u64) -> Result<()> {
            self.note("wait")?;
            match self.0.now() < until {
                true => Err(Error::conflict("too early")),
                false => Ok(()),
            }
        }

        #[job]
        async fn again(&self, _: &(), left: u32) -> Result<()> {
            self.note(&format!("again {left}"))?;
            match left {
                0 => Ok(()),
                _ => self
                    .0
                    .jobs::<Self>()
                    .again("one")
                    .after(Duration::ZERO, left - 1),
            }
        }

        /// Is cancelled or put off while it runs, and may fail then.
        #[job]
        async fn change(&self, _: &(), off: Option<u64>, fails: bool) -> Result<()> {
            self.note("change")?;
            let this = || self.0.jobs::<Self>().change("one");
            match off {
                None => drop(this().cancel()?),
                Some(seconds) => this().after(SECOND * seconds as u32, None, false)?,
            }
            match fails {
                true => Err(Error::msg("and failed")),
                false => Ok(()),
            }
        }

        /// Deletes every job, itself too, and may schedule the first of a new table.
        #[job]
        async fn begin_anew(&self, _: &(), goes_on: bool, fails: bool) -> Result<()> {
            self.0.delete_all().await?;
            if goes_on {
                let new = self.0.jobs::<Self>().errand("new");
                new.after(SECOND * 5, "new".to_owned())?;
            }
            match fails {
                true => Err(Error::msg("and failed")),
                false => Ok(()),
            }
        }

        #[call]
        async fn plan_begin_anew(&self, _: &(), goes_on: bool, fails: bool) -> Result<()> {
            let job = self.0.jobs::<Self>().begin_anew("one");
            job.after(SECOND, goes_on, fails)
        }

        #[call]
        async fn repeat_begin_anew(&self, _: &()) -> Result<()> {
            let job = self.0.jobs::<Self>().begin_anew("one");
            job.every(SECOND, false, false)
        }

        /// Stops the object as often as it is told.
        #[job]
        async fn deadly(&self, _: &(), times: u32) -> Result<()> {
            self.note("deadly")?;
            self.0.delete_alarm()?;
            let died = self.0.kv().get("died")?.unwrap_or(0);
            self.0.kv().put("died", &(died + 1))?;
            match died < times {
                true => self.0.restart("the job is deadly").await?,
                false => Ok(()),
            }
        }

        #[call]
        async fn plan_deadly(&self, _: &(), times: u32) -> Result<()> {
            self.0.jobs::<Self>().deadly("one").after(SECOND, times)
        }

        /// How often it waited for the disk until now.
        #[call]
        async fn waits(&self, _: &()) -> Result<u32> {
            Ok(self.0.waits())
        }

        #[call]
        async fn empty(&self, _: &()) -> Result<bool> {
            Ok(self.0.real_alarm().await?.is_none() && !self.0.keeps_jobs()?)
        }

        #[call]
        async fn cancel_from_before(&self, _: &()) -> Result<bool> {
            let before = self.0.jobs::<Self>().errand("old").stored()?;
            self.0.delete_all().await?;
            let new = self.0.jobs::<Self>().errand("new");
            new.after(SECOND * 5, "new".to_owned())?;
            before.unwrap().cancel()
        }

        #[call]
        async fn plan_change(&self, _: &(), off: Option<u64>, fails: bool) -> Result<()> {
            self.0
                .jobs::<Self>()
                .change("one")
                .after(SECOND, off, fails)
        }

        #[call]
        async fn repeat(&self, _: &(), what: String, seconds: u64) -> Result<()> {
            self.0
                .jobs::<Self>()
                .errand("again")
                .every(SECOND * seconds as u32, what)
        }

        #[call]
        async fn repeat_wait(&self, _: &(), seconds: u64) -> Result<()> {
            let until = self.0.now() + seconds * 1000;
            self.0
                .jobs::<Self>()
                .wait("again")
                .every(SECOND * 10, until)
        }

        #[call]
        async fn repeat_cron(&self, _: &(), cron: String, zone: Option<String>) -> Result<()> {
            let cron = crate::cron::Cron::parse(cron)?;
            let cron = match zone {
                Some(zone) => cron.zone(zone),
                None => cron.into(),
            };
            self.0
                .jobs::<Self>()
                .errand("again")
                .cron(cron, "cron".to_owned())
        }

        #[call]
        async fn when(&self, _: &(), id: String) -> Result<Option<(u64, Option<String>)>> {
            let stored = self.0.jobs::<Self>().errand(id).stored()?;
            Ok(stored.map(|job| {
                let due = job.due.duration_since(moment(self.0.now()));
                (due.unwrap_or_default().as_secs(), job.repeats)
            }))
        }

        #[call]
        async fn plan(&self, _: &(), id: String, what: String, seconds: u64) -> Result<()> {
            let after = SECOND * seconds as u32;
            self.0.jobs::<Self>().errand(id).after(after, what)
        }

        #[call]
        async fn plan_wait(&self, _: &(), id: String, seconds: u64) -> Result<()> {
            let until = self.0.now() + seconds * 1000;
            self.0
                .jobs::<Self>()
                .wait(id)
                .at(moment(self.0.now()), until)
        }

        #[call]
        async fn plan_again(&self, _: &(), left: u32) -> Result<()> {
            self.0.jobs::<Self>().again("one").after(SECOND, left)
        }

        #[call]
        async fn undone(&self, _: &()) -> Result<()> {
            self.0.transaction(|| {
                self.0
                    .jobs::<Self>()
                    .errand("undone")
                    .after(SECOND, "undone".to_owned())?;
                self.0.set_alarm_in(SECOND)?;
                Err(Error::msg("changed its mind"))
            })
        }

        #[call]
        async fn alarms(&self, _: &(), more: u64) -> Result<()> {
            self.0.kv().put("alarms", &more)?;
            self.0.set_alarm_in(SECOND)
        }

        #[call]
        async fn no_alarm(&self, _: &()) -> Result<()> {
            self.0.delete_alarm()
        }

        /// As an object did before its class had jobs.
        #[call]
        async fn real_alarm(&self, _: &()) -> Result<()> {
            self.0.set_real_alarm(Some(self.0.now() + 1000))
        }

        #[call]
        async fn plan_from_before(&self, _: &(), schedule: String) -> Result<()> {
            let arguments = format!("errand(what: String)\n[\"old\"]\n{schedule}");
            self.0.keep("errand", "again", &arguments, self.0.now())
        }

        /// As a program did that had this job.
        #[call]
        async fn plan_gone(&self, _: &(), job: String, shape: String) -> Result<()> {
            self.0
                .keep(&job, "old", &format!("{shape}\n[7]"), self.0.now())
        }

        #[call]
        async fn cancel(&self, _: &(), id: String) -> Result<bool> {
            self.0.jobs::<Self>().errand(id).cancel()
        }

        #[call]
        async fn cancel_all(&self, _: &()) -> Result<Vec<bool>> {
            let all = self.0.jobs::<Self>().all()?;
            all.iter().map(Stored::cancel).collect()
        }

        #[call]
        async fn noted(&self, _: &()) -> Result<Vec<String>> {
            let noted = self.0.kv().get("noted")?.unwrap_or_default();
            self.0.kv().delete("noted")?;
            Ok(noted)
        }

        #[call]
        async fn list(&self, _: &()) -> Result<Vec<(String, String, u32, Option<String>)>> {
            let all = self.0.jobs::<Self>().all()?;
            let all = all
                .into_iter()
                .map(|job| (job.job, job.id, job.failed, job.error));
            Ok(all.collect())
        }

        #[call]
        async fn alone(&self, _: &(), id: String) -> Result<Option<u32>> {
            let stored = self.0.jobs::<Self>().errand(id).stored()?;
            Ok(stored.map(|job| job.failed))
        }

        #[call]
        async fn elsewhere(&self, _: &()) -> Result<()> {
            self.0.jobs::<Other>().other("x").after(SECOND)
        }

        #[call]
        async fn mark(&self, _: &()) -> Result<Bookmark> {
            self.0.bookmark().await
        }

        #[call]
        async fn back(&self, _: &(), to: Bookmark) -> Result<()> {
            self.0.restore(&to, async |_| Ok(())).await?
        }
    }

    struct Other;

    #[object]
    impl Object for Other {
        const CLASS: &'static str = "Other";
        type Given = ();

        async fn start(_: State, _: &()) -> Result<Self> {
            Ok(Other)
        }

        #[job]
        async fn other(&self, _: &()) -> Result<()> {
            Ok(())
        }
    }

    fn errands() -> Objects<Errands> {
        Objects::running(())
    }

    #[tokio::test]
    async fn an_alarm_rings_before_between_and_after_the_jobs() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        one.alarms(2).await.unwrap();
        one.plan("b".into(), "fourth second".into(), 4)
            .await
            .unwrap();
        one.plan("a".into(), "second second".into(), 2)
            .await
            .unwrap();
        errands.restart(&one).unwrap();
        errands.advance(SECOND * 10).await.unwrap();
        assert_eq!(
            one.noted().await.unwrap(),
            [
                "alarm 0 true",
                "second second",
                "alarm 0 true",
                "fourth second",
                "alarm 0 true"
            ]
        );

        one.alarms(0).await.unwrap();
        one.plan("a".into(), "alone".into(), 2).await.unwrap();
        one.no_alarm().await.unwrap();
        errands.advance(SECOND * 10).await.unwrap();
        assert_eq!(one.noted().await.unwrap(), ["alone"]);
    }

    #[tokio::test]
    async fn an_alarm_from_before_the_class_had_jobs_still_rings_beside_them() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        one.real_alarm().await.unwrap();
        errands.restart(&one).unwrap();
        one.plan("a".into(), "job".into(), 2).await.unwrap();
        errands.advance(SECOND * 2).await.unwrap();
        assert_eq!(one.noted().await.unwrap(), ["alarm 0 true", "job"]);
    }

    #[tokio::test]
    async fn an_alarm_that_fails_among_jobs_is_given_up_as_on_cloudflare_and_they_are_not() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        one.plan_wait("w".into(), 100_000).await.unwrap();
        one.alarms(99).await.unwrap();
        let failed = errands
            .advance(SECOND * 1000)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            failed.contains("the alarm of the class Errands failed 7 times since "),
            "{failed}"
        );
        assert!(
            failed.ends_with(" and is given up, as Cloudflare does: the alarm is broken"),
            "{failed}"
        );
        let noted = one.noted().await.unwrap();
        let alarms = noted
            .iter()
            .filter(|line| line.starts_with("alarm"))
            .count();
        assert_eq!((alarms, noted.len() - alarms), (7, 9));
    }

    #[tokio::test]
    async fn an_id_is_one_job_of_each_method_and_scheduling_it_again_replaces_it() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        one.plan("seat".into(), "first".into(), 1).await.unwrap();
        one.plan("seat".into(), "second".into(), 2).await.unwrap();
        one.plan_wait("seat".into(), 0).await.unwrap();
        one.plan("other".into(), "cancelled".into(), 1)
            .await
            .unwrap();
        assert_eq!(one.list().await.unwrap().len(), 3);
        assert_eq!(one.alone("seat".into()).await.unwrap(), Some(0));
        assert!(one.cancel("other".into()).await.unwrap());
        assert!(!one.cancel("other".into()).await.unwrap());
        assert_eq!(
            one.undone().await.unwrap_err().to_string(),
            "changed its mind"
        );
        errands.advance(SECOND * 3).await.unwrap();
        assert_eq!(one.noted().await.unwrap(), ["wait", "second"]);
        assert_eq!(one.list().await.unwrap(), []);
        assert_eq!(one.alone("seat".into()).await.unwrap(), None);

        one.plan_again(2).await.unwrap();
        errands.advance(SECOND).await.unwrap();
        assert_eq!(
            one.noted().await.unwrap(),
            ["again 2", "again 1", "again 0"]
        );
        assert_eq!(
            one.elsewhere().await.unwrap_err().to_string(),
            "an object of the class Errands cannot keep the job other of the class Other: write jobs::<Self>()"
        );
    }

    #[tokio::test]
    async fn a_job_cancelled_or_put_off_while_it_runs_stays_so() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        for fails in [false, true] {
            let ended = |ended: Result<()>| match fails {
                false => ended.unwrap(),
                true => assert_eq!(
                    ended.unwrap_err().to_string(),
                    "the job change \"one\" of the class Errands failed and was cancelled or scheduled anew meanwhile: and failed"
                ),
            };
            one.plan_change(None, fails).await.unwrap();
            ended(errands.advance(SECOND * 100).await);
            assert_eq!(one.noted().await.unwrap(), ["change"]);

            one.plan_change(Some(10), fails).await.unwrap();
            ended(errands.advance(SECOND * 5).await);
            assert_eq!(one.noted().await.unwrap(), ["change"]);
            assert_eq!(
                one.list().await.unwrap(),
                [("change".to_owned(), "one".to_owned(), 0, None)]
            );
            errands.advance(SECOND * 100).await.unwrap();
            assert_eq!(one.noted().await.unwrap(), ["change"]);
            assert_eq!(one.list().await.unwrap(), []);
        }
    }

    #[tokio::test]
    async fn what_was_known_before_delete_all_never_means_a_job_kept_after_it() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        let new = ("errand".to_owned(), "new".to_owned(), 0, None);
        for fails in [false, true] {
            one.plan_begin_anew(true, fails).await.unwrap();
            assert_eq!(errands.advance(SECOND).await.is_err(), fails);
            assert_eq!(one.list().await.unwrap(), std::slice::from_ref(&new));
            errands.advance(SECOND * 5).await.unwrap();
            assert_eq!(one.noted().await.unwrap(), ["new"]);
            assert_eq!(one.list().await.unwrap(), []);
        }
        one.plan("old".into(), "old".into(), 1).await.unwrap();
        assert!(!one.cancel_from_before().await.unwrap());
        assert_eq!(one.list().await.unwrap(), [new]);

        let two = errands.named("two").unwrap();
        two.alarms(50).await.unwrap();
        errands.advance(SECOND).await.unwrap();
        assert_eq!(two.noted().await.unwrap(), ["began anew true"]);
        errands.advance(SECOND * 2).await.unwrap();
        assert_eq!(two.noted().await.unwrap(), ["alarm 0 true"]);
    }

    #[tokio::test]
    async fn who_deletes_all_is_done_and_leaves_nothing() {
        let errands = errands();
        for fails in [false, true] {
            let (job, alarm) = (errands.unique().unwrap(), errands.unique().unwrap());
            job.plan("later".into(), "later".into(), 1).await.unwrap();
            job.plan_begin_anew(false, fails).await.unwrap();
            job.plan("last".into(), "last".into(), 1).await.unwrap();
            alarm.alarms(60 + u64::from(fails)).await.unwrap();
            alarm.plan("a".into(), "a".into(), 1).await.unwrap();
            assert_eq!(errands.advance(SECOND).await.is_err(), fails);
            errands.advance(SECOND * 10_000).await.unwrap();
            let repeating = errands.unique().unwrap();
            repeating.repeat_begin_anew().await.unwrap();
            errands.advance(SECOND * 10).await.unwrap();
            for one in [job, alarm, repeating] {
                assert_eq!(one.noted().await.unwrap(), <[&str; 0]>::default());
                assert!(one.empty().await.unwrap());
            }
        }
    }

    #[tokio::test]
    async fn an_alarm_that_stops_the_object_each_time_is_given_up_too() {
        let errands = errands();
        let one = || errands.named("one").unwrap();
        one().alarms(77).await.unwrap();
        let failed = errands.advance(SECOND * 1000).await.unwrap_err();
        let failed = failed.to_string();
        let begins = "the alarm of the class Errands failed 7 times since ";
        assert!(failed.starts_with(begins), "{failed}");
        let ends = " and is given up, as Cloudflare does: the object stopped before it was done";
        assert!(failed.ends_with(ends), "{failed}");
        assert_eq!(one().noted().await.unwrap().len(), 7);
        errands.advance(SECOND * 10_000).await.unwrap();
        assert_eq!(one().noted().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn a_ring_waits_for_the_disk_once_however_many_jobs_it_has() {
        let errands = errands();
        let one = || errands.named("one").unwrap();
        let mut before = 0;
        let mut waits = async || {
            let all = one().waits().await.unwrap();
            let since = all - before;
            before = all;
            since
        };
        for (jobs, waited) in [(1, 1), (2, 1), (5, 1)] {
            for id in 0..jobs {
                one().plan(format!("{id}"), "a".into(), 1).await.unwrap();
            }
            errands.advance(SECOND).await.unwrap();
            assert_eq!(one().noted().await.unwrap().len(), jobs);
            assert_eq!(waits().await, waited, "{jobs}");
        }
        one().alarms(0).await.unwrap();
        one().plan("a".into(), "a".into(), 1).await.unwrap();
        errands.advance(SECOND).await.unwrap();
        assert_eq!(one().noted().await.unwrap(), ["alarm 0 true", "a"]);
    }

    #[tokio::test]
    async fn a_job_that_stops_the_object_holds_up_the_others_once() {
        for times in [1, 99] {
            let errands = errands();
            let one = || errands.named("one").unwrap();
            for id in ["a", "b"] {
                one().plan(id.into(), id.into(), 1).await.unwrap();
            }
            one().plan_deadly(times).await.unwrap();
            for id in ["c", "d"] {
                one().plan(id.into(), id.into(), 1).await.unwrap();
            }
            errands.advance(SECOND).await.unwrap();
            let ran = one().noted().await.unwrap();
            assert_eq!(ran, ["a", "b", "deadly", "c", "d"]);
            // The first ring waited once, the next one before each job it had left, and
            // `restart` waits as well.
            // https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#sync
            assert_eq!(one().waits().await.unwrap(), 1 + 1 + 2);
            for (failed, pause) in [(1, 2), (2, 4), (3, 8), (4, 16)] {
                let left = one().list().await.unwrap();
                let why = Some("the object stopped before it was done".to_owned());
                let deadly = ("deadly".to_owned(), "one".to_owned(), failed, why);
                assert_eq!(left, [deadly]);
                errands.advance(SECOND * (pause - 1)).await.unwrap();
                assert_eq!(one().noted().await.unwrap(), [""; 0]);
                assert_eq!(errands.advance(SECOND).await.is_err(), times > failed);
                assert_eq!(one().noted().await.unwrap(), ["deadly"]);
                if times == 1 {
                    assert_eq!(one().list().await.unwrap(), []);
                    break;
                }
            }
        }
    }

    #[tokio::test]
    async fn two_that_let_time_pass_at_once_each_tell_what_failed_for_them() {
        let errands = errands();
        let (one, two) = (errands.unique().unwrap(), errands.unique().unwrap());
        one.plan_wait("w".into(), 100).await.unwrap();
        for id in ["slow", "b", "c"] {
            two.plan(id.into(), id.into(), 1).await.unwrap();
        }
        let (first, second) = (errands.advance(SECOND), errands.advance(Duration::ZERO));
        let (first, second) = spelter::futures::future::join(first, second).await;
        assert!(first.unwrap_err().to_string().ends_with("too early"));
        second.unwrap();
        assert_eq!(two.noted().await.unwrap(), ["slow", "b", "c"]);
    }

    #[tokio::test]
    async fn a_job_that_repeats_keeps_its_rhythm_until_it_is_cancelled() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        one.repeat("sweep".into(), 10).await.unwrap();
        let every = |left: u64| Some((left, Some("every 10s".to_owned())));
        assert_eq!(one.when("again".into()).await.unwrap(), every(10));
        errands.advance(SECOND * 25).await.unwrap();
        assert_eq!(one.noted().await.unwrap(), ["sweep", "sweep"]);
        one.repeat("sweep".into(), 10).await.unwrap();
        assert_eq!(one.when("again".into()).await.unwrap(), every(5));
        one.repeat("other".into(), 10).await.unwrap();
        assert_eq!(one.when("again".into()).await.unwrap(), every(10));
        assert!(one.cancel("again".into()).await.unwrap());
        errands.advance(SECOND * 100).await.unwrap();
        assert_eq!(one.noted().await.unwrap(), [""; 0]);

        let often = one.repeat("often".into(), 0).await.unwrap_err().to_string();
        assert_eq!(
            often,
            "the job errand cannot run every 0ns: a second is the least"
        );
    }

    #[tokio::test]
    async fn a_repeating_job_that_fails_runs_at_its_next_regular_time_at_the_latest() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        one.repeat_wait(47).await.unwrap();
        for (seconds, runs, says) in [
            (11, 1, "failed and runs again in 2 seconds"),
            (8, 2, "runs again in 4 seconds"),
            (4, 1, "failed 4 times since "),
            (17, 2, "runs again in 10 seconds"),
        ] {
            let failed = errands.advance(SECOND * seconds).await.unwrap_err();
            assert!(failed.to_string().contains(says), "{failed}");
            assert_eq!(one.noted().await.unwrap().len(), runs, "{failed}");
        }
        errands.advance(SECOND * 15).await.unwrap();
        assert_eq!(one.noted().await.unwrap(), ["wait"]);
        let list = one.list().await.unwrap();
        assert_eq!(list, [("wait".to_owned(), "again".to_owned(), 0, None)]);
        errands.advance(SECOND * 5).await.unwrap();
        assert_eq!(one.noted().await.unwrap(), ["wait"]);
        let every = Repeats::Every(10_000);
        assert_eq!(every.next(5_000, 47_000).unwrap(), 55_000);
    }

    #[tokio::test]
    async fn a_job_whose_schedule_cannot_be_read_does_not_run() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        let cron = serde_json::json!({ "cron": ["0 9 * *", null] }).to_string();
        one.plan_from_before(cron).await.unwrap();
        for _ in 0..3 {
            let failed = errands.advance(SECOND * 60).await.unwrap_err();
            assert!(failed.to_string().contains("\"0 9 * *\""), "{failed}");
        }
        assert_eq!(one.noted().await.unwrap(), [""; 0]);
        one.repeat("again".into(), 10).await.unwrap();
        errands.advance(SECOND * 10).await.unwrap();
        assert_eq!(one.noted().await.unwrap(), ["again"]);
    }

    #[tokio::test]
    async fn a_job_runs_by_a_cron_expression_in_its_time_zone() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        let zone = Some("Europe/Stockholm".to_owned());
        one.repeat_cron("0 9 * * *".into(), zone).await.unwrap();
        let (left, repeats) = one.when("again".into()).await.unwrap().unwrap();
        assert!(left <= 25 * 3600);
        assert_eq!(repeats.as_deref(), Some("0 9 * * * in Europe/Stockholm"));
        errands.advance(SECOND * 3 * 86_400).await.unwrap();
        assert_eq!(one.noted().await.unwrap(), ["cron"; 3]);
        assert!(one.cancel("again".into()).await.unwrap());
        for (cron, zone, says) in [
            ("0 0 30 2 *", None, "none of its months has that day"),
            ("0 9 * * *", Some("Europe/Stokholm"), "\"Europe/Stokholm\""),
        ] {
            let zone = zone.map(str::to_owned);
            let wrong = one.repeat_cron(cron.into(), zone).await.unwrap_err();
            assert!(wrong.to_string().contains(says), "{wrong}");
            assert_eq!(one.list().await.unwrap(), []);
        }
    }

    #[tokio::test]
    async fn a_job_that_fails_is_tried_ever_less_often_and_never_dropped() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        one.plan_wait("w".into(), 20_000).await.unwrap();
        let failed = errands.advance(Duration::ZERO).await.unwrap_err();
        assert_eq!(
            failed.to_string(),
            "the job wait \"w\" of the class Errands failed and runs again in 2 seconds. To stop it, call jobs::<Errands>().wait(\"w\").cancel(): too early"
        );
        let failed = errands
            .advance(SECOND * 10_000)
            .await
            .unwrap_err()
            .to_string();
        assert!(failed.contains(" failed 13 times since "), "{failed}");
        assert!(
            failed.contains(" UTC and runs again in an hour. To stop it"),
            "{failed}"
        );
        let [(job, id, failed, error)] = &one.list().await.unwrap()[..] else {
            panic!("one job");
        };
        let error = error.as_deref();
        assert_eq!(
            (&**job, &**id, *failed, error),
            ("wait", "w", 13, Some("too early"))
        );
        one.plan("a".into(), "not held up".into(), 1).await.unwrap();
        errands.advance(SECOND * 20_000).await.unwrap();
        assert_eq!(one.list().await.unwrap(), []);
        let noted = one.noted().await.unwrap();
        assert!(noted.contains(&"not held up".to_owned()));
    }

    #[tokio::test]
    async fn a_job_the_program_no_longer_has_is_kept_and_named_with_its_form() {
        let errands = errands();
        let one = errands.named("one").unwrap();
        let (gone, changed) = ("remind(seat: u32)", "errand(seat: u32)");
        one.plan_gone("remind".into(), gone.into()).await.unwrap();
        let failed = errands.advance(SECOND).await.unwrap_err().to_string();
        assert_eq!(
            failed,
            "the job remind \"old\" of the class Errands failed and runs again in 2 seconds. To stop it, call cancel() on it in jobs::<Errands>().all(): it was stored as `remind(seat: u32)`, and this program has no such job"
        );
        one.plan_gone("errand".into(), changed.into())
            .await
            .unwrap();
        errands.advance(SECOND / 2).await.unwrap_err();
        let errors: Vec<_> = (one.list().await.unwrap().into_iter())
            .filter_map(|(_, _, _, error)| error)
            .collect();
        assert_eq!(errors.len(), 2);
        assert!(errors.contains(
            &"it was stored as `errand(seat: u32)`, and this program has `errand(what: String)`".to_owned()
        ));
        assert_eq!(one.cancel_all().await.unwrap(), [true, true]);
        errands.advance(SECOND * 10).await.unwrap();
    }

    /// It has an alarm and lost its last job.
    struct Idle(State);

    impl Object for Idle {
        const CLASS: &'static str = "Idle";
        type Given = ();

        async fn start(state: State, _: &()) -> Result<Self> {
            Ok(Idle(state))
        }

        async fn fetch(
            &self,
            _: &(),
            request: crate::worker::Request,
        ) -> Result<crate::worker::Response> {
            let said = match request.path() {
                "/stored" => {
                    let due = self.0.now() + 2000;
                    self.0
                        .keep("give_up", "seat-4", "give_up(seat: u32)\n[4]", due)?;
                    self.0.set_alarm_in(SECOND)?;
                    String::new()
                }
                "/cancel" => format!("{:?}", self.0.jobs::<Self>().all()?[0].cancel()?),
                _ => format!(
                    "{:?} {:?}",
                    self.0.kv().get::<u32>("rang")?,
                    self.0
                        .jobs::<Self>()
                        .all()?
                        .iter()
                        .map(|job| &job.job)
                        .collect::<Vec<_>>()
                ),
            };
            Ok(crate::worker::Response::ok(said))
        }

        async fn alarm(&self, _: &(), _: Alarm) -> Result<()> {
            let rang = self.0.kv().get::<u32>("rang")?.unwrap_or(0) + 1;
            self.0.kv().put("rang", &rang)
        }
    }

    #[tokio::test]
    async fn a_class_that_lost_its_last_job_still_says_which_are_stored_and_has_its_alarm() {
        let idle = Objects::<Idle>::running(());
        let one = idle.named("one").unwrap();
        let ask = async |path: &str| {
            let said = one.fetch(crate::worker::Request::get(path)).await.unwrap();
            said.text_body().await.unwrap()
        };
        ask("/stored").await;
        idle.restart(&one).unwrap();
        idle.advance(SECOND).await.unwrap();
        assert_eq!(ask("/").await, r#"Some(1) ["give_up"]"#);
        let failed = idle.advance(SECOND).await.unwrap_err().to_string();
        assert!(
            failed.ends_with(
                "it was stored as `give_up(seat: u32)`, and this program has no such job"
            ),
            "{failed}"
        );
        assert_eq!(ask("/cancel").await, "true");
        idle.advance(SECOND * 100).await.unwrap();
        assert_eq!(ask("/").await, "Some(1) []");
    }

    #[tokio::test]
    async fn jobs_go_back_with_the_rest() {
        let errands = errands();
        let one = || errands.named("one").unwrap();
        one().plan("a".into(), "kept".into(), 5).await.unwrap();
        let before = one().mark().await.unwrap();
        one().cancel("a".into()).await.unwrap();
        one().plan("b".into(), "forgotten".into(), 5).await.unwrap();
        one().back(before).await.unwrap_err();
        errands.advance(SECOND * 5).await.unwrap();
        assert_eq!(one().noted().await.unwrap(), ["kept"]);
    }

    #[test]
    fn a_moment_is_written_as_people_read_it() {
        for (at, says) in [
            (0, "1970-01-01 00:00 UTC"),
            (951_782_399_000, "2000-02-28 23:59 UTC"),
            (951_782_400_000, "2000-02-29 00:00 UTC"),
            (1_798_761_599_000, "2026-12-31 23:59 UTC"),
            (1_798_761_600_000, "2027-01-01 00:00 UTC"),
        ] {
            assert_eq!(written(at), says);
        }
    }

    #[test]
    fn a_pause_doubles_up_to_an_hour() {
        let pauses: Vec<u64> = (1..14).map(pause).collect();
        assert_eq!(pauses[..6], [2, 4, 8, 16, 32, 64]);
        assert_eq!(pauses[9..], [1024, 2048, 3600, 3600]);
    }
}
