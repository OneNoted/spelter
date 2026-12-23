use std::cell::Cell;
#[cfg(all(feature = "testing", not(spelter_function)))]
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};

use ::worker::js_sys::{self, Array, ArrayBuffer, Object, Promise, Reflect, Uint8Array};
use ::worker::wasm_bindgen_futures::{JsFuture, spawn_local};
use ::worker::worker_sys::SqlStorage;

use super::State;
#[cfg(all(feature = "testing", not(spelter_function)))]
use super::memory::Kept;
use super::socket::{Place, refused};
use crate::d1::Value;
#[cfg(all(feature = "testing", not(spelter_function)))]
use crate::d1::memory::Js;
use crate::sql::Statement;

#[wasm_bindgen]
extern "C" {
    #[derive(Clone)]
    pub(super) type JsStorage;

    #[wasm_bindgen(method, getter)]
    fn sql(this: &JsStorage) -> SqlStorage;

    #[wasm_bindgen(method, getter)]
    fn kv(this: &JsStorage) -> JsKv;

    #[wasm_bindgen(method, catch, js_name = transactionSync)]
    fn transaction(
        this: &JsStorage,
        run: &mut dyn FnMut() -> Result<JsValue, JsValue>,
    ) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, catch, js_name = getAlarm)]
    fn get_alarm(this: &JsStorage) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = setAlarm)]
    fn set_alarm(this: &JsStorage, at: f64) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = deleteAlarm)]
    fn delete_alarm(this: &JsStorage) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = deleteAll)]
    fn delete_all(this: &JsStorage) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn sync(this: &JsStorage) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = getCurrentBookmark)]
    fn current_bookmark(this: &JsStorage) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = getBookmarkForTime)]
    fn bookmark_for(this: &JsStorage, at: f64) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = onNextSessionRestoreBookmark)]
    fn restore_next(this: &JsStorage, to: &str) -> Result<Promise, JsValue>;

    pub(super) type JsCursor;

    #[wasm_bindgen(method, catch)]
    fn next(this: &JsCursor) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn close(this: &JsCursor) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch, js_name = toArray)]
    fn rest(this: &JsCursor) -> Result<Array, JsValue>;

    type JsKv;

    #[wasm_bindgen(method, catch)]
    fn get(this: &JsKv, key: &str) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn put(this: &JsKv, key: &str, value: &JsValue) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch)]
    fn delete(this: &JsKv, key: &str) -> Result<bool, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn list(this: &JsKv, options: &JsValue) -> Result<JsValue, JsValue>;
}

async fn marked(asked: Result<Promise, JsValue>) -> spelter::Result<Bookmark> {
    let mark = JsFuture::from(asked.map_err(refused)?).await;
    let mark = mark.map_err(refused)?.as_string();
    mark.map(Bookmark)
        .ok_or_else(|| spelter::Error::msg("Cloudflare gave no bookmark"))
}

/// A moment in what an object kept, from [`State::bookmark`]. It is text, so a
/// program can store it, and an earlier one is less than a later one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Bookmark(String);

impl Bookmark {
    /// One that was kept as text, such as in a log.
    pub fn new(text: impl Into<String>) -> Self {
        Bookmark(text.into())
    }
}

impl std::fmt::Display for Bookmark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The class's [`Object::SCHEMA`](super::Object::SCHEMA), as one object has it.
pub(super) struct Steps {
    all: &'static [&'static str],
    /// They have not run since the object started, or all was deleted since.
    due: Cell<bool>,
    /// The class has [jobs](super::Object::JOBS).
    pub(super) has_jobs: bool,
    /// Whether the object keeps any, once that is known.
    pub(super) jobs: Cell<Option<bool>>,
    /// The object's own alarm, while it rings among the jobs.
    pub(super) rings: Cell<Option<u64>>,
    /// The number of the job kept last, also of one that is deleted since.
    pub(super) last_job: Cell<u64>,
    /// When the one real alarm rings, once that is known.
    pub(super) real: Cell<Option<Option<u64>>>,
}

impl Steps {
    pub(super) fn of(all: &'static [&'static str], has_jobs: bool) -> Self {
        Steps {
            all,
            due: Cell::new(!all.is_empty()),
            has_jobs,
            jobs: Cell::default(),
            rings: Cell::default(),
            last_job: Cell::default(),
            real: Cell::default(),
        }
    }
}

fn unreadable(error: serde_wasm_bindgen::Error) -> spelter::Error {
    spelter::Error::invalid(crate::refusal::message(&error.into()))
}

pub(super) fn milliseconds(at: SystemTime) -> spelter::Result<f64> {
    match at.duration_since(UNIX_EPOCH) {
        Ok(since) if since.as_millis() > 0 => Ok(since.as_millis() as f64),
        _ => Err(spelter::Error::invalid(
            "an alarm cannot be set for a time before 1970",
        )),
    }
}

/// Why the object's alarm rang.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alarm {
    /// When it was due.
    pub scheduled: SystemTime,
    /// How often it failed before this. Cloudflare tries an alarm that fails
    /// [up to six times more](https://developers.cloudflare.com/durable-objects/api/alarms/).
    pub retries: u32,
}

impl Alarm {
    #[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
    pub(crate) fn read(info: &JsValue) -> Self {
        let field = |name: &str| {
            let field = Reflect::get(info, &name.into()).ok();
            field.and_then(|field| field.as_f64()).unwrap_or_default()
        };
        Alarm {
            scheduled: UNIX_EPOCH + Duration::from_millis(field("scheduledTime") as u64),
            retries: field("retryCount") as u32,
        }
    }
}

impl State {
    /// The object's own SQLite database.
    pub fn sql(&self) -> Sql {
        let engine = match &self.place {
            Place::Live(_, storage) => Engine::Live(storage.sql()),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => Engine::Memory(kept.clone()),
        };
        Sql {
            engine,
            state: self.clone(),
        }
    }

    /// Single values by key, in the same database.
    pub fn kv(&self) -> Kv {
        Kv(match &self.place {
            Place::Live(_, storage) => Keys::Live(storage.kv()),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => Keys::Memory(kept.clone()),
        })
    }

    /// Run `writes` and keep all it did to the object's storage, or nothing
    /// when it returns an error: SQL, keys and the alarm. One inside another
    /// is undone alone.
    ///
    /// Without it, Cloudflare already keeps [all writes up to the next `await`
    /// or none](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#transaction).
    /// This is for undoing them.
    pub fn transaction<T>(
        &self,
        writes: impl FnOnce() -> spelter::Result<T>,
    ) -> spelter::Result<T> {
        let due = self.steps.due.get();
        let storage = match &self.place {
            Place::Live(_, storage) => storage,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => {
                let done = kept.transaction(writes);
                return done.inspect_err(|_| self.undone(due));
            }
        };
        let (mut writes, mut done) = (Some(writes), None);
        let ended = storage.transaction(&mut || {
            let ran = writes.take().map(|writes| writes());
            let undo = matches!(ran, Some(Err(_)));
            done = ran;
            match undo {
                true => Err(js_sys::Error::new("undo").into()),
                false => Ok(JsValue::UNDEFINED),
            }
        });
        if ended.is_err() {
            self.undone(due);
        }
        match (done, ended) {
            (Some(Err(error)), _) => Err(error),
            (_, Err(error)) => Err(refused(error)),
            (Some(done), Ok(_)) => done,
            (None, Ok(_)) => Err(spelter::Error::msg("the transaction did not run")),
        }
    }

    fn undone(&self, due: bool) {
        self.steps.due.set(due);
        self.steps.jobs.set(None);
        self.steps.real.set(None);
    }

    /// Ring [`Object::alarm`](super::Object::alarm) at `at`, or at once when
    /// that is over. An object has one alarm, and this replaces it.
    pub fn set_alarm(&self, at: SystemTime) -> spelter::Result<()> {
        self.ring_at(milliseconds(at)?)
    }

    /// Ring [`Object::alarm`](super::Object::alarm) after `delay`, in place of
    /// an alarm set before.
    pub fn set_alarm_in(&self, delay: Duration) -> spelter::Result<()> {
        self.ring_at((self.now() + delay.as_millis() as u64) as f64)
    }

    pub(super) fn now(&self) -> u64 {
        match &self.place {
            Place::Live(..) => js_sys::Date::now() as u64,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => kept.now(),
        }
    }

    fn ring_at(&self, at: f64) -> spelter::Result<()> {
        match self.steps.has_jobs || self.keeps_jobs()? {
            true => self.set_own_alarm(Some(at as u64)),
            false => self.set_real_alarm(Some(at as u64)),
        }
    }

    pub(super) fn set_real_alarm(&self, at: Option<u64>) -> spelter::Result<()> {
        match (&self.place, at) {
            (Place::Live(_, storage), Some(at)) => {
                let set = storage.set_alarm(at as f64).map_err(refused)?;
                noted(set, "the alarm was not set");
                Ok(())
            }
            (Place::Live(_, storage), None) => {
                let deleted = storage.delete_alarm().map_err(refused)?;
                noted(deleted, "the alarm was not deleted");
                Ok(())
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            (Place::Memory(kept), at) => kept.set_alarm(at),
        }
    }

    pub fn delete_alarm(&self) -> spelter::Result<()> {
        match self.keeps_jobs()? {
            true => self.set_own_alarm(None),
            false => self.set_real_alarm(None),
        }
    }

    /// When the alarm rings. `None` without one, and while it is ringing.
    pub async fn alarm_time(&self) -> spelter::Result<Option<SystemTime>> {
        let at = match self.keeps_jobs()? {
            true => self.own_alarm()?,
            false => self.real_alarm().await?,
        };
        Ok(at.map(|at| UNIX_EPOCH + Duration::from_millis(at)))
    }

    pub(super) async fn real_alarm(&self) -> spelter::Result<Option<u64>> {
        match &self.place {
            Place::Live(_, storage) => {
                let at = JsFuture::from(storage.get_alarm().map_err(refused)?);
                Ok(at.await.map_err(refused)?.as_f64().map(|at| at as u64))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => kept.alarm(),
        }
    }

    /// Say how a job ended.
    pub(super) fn job_ended(&self, _job: &str, _id: &str, error: Option<spelter::Error>) {
        if let Some(error) = &error {
            crate::log!("{error}");
        }
        #[cfg(all(feature = "testing", not(spelter_function)))]
        if let Place::Memory(kept) = &self.place {
            kept.job_ended(_job, _id, error);
        }
    }

    /// This moment, for a later [`State::restore`]. Cloudflare keeps every moment
    /// of [the last 30 days](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#pitr-point-in-time-recovery-api).
    /// Not in local Wrangler, which has no bookmarks.
    pub async fn bookmark(&self) -> spelter::Result<Bookmark> {
        match &self.place {
            Place::Live(_, storage) => marked(storage.current_bookmark()).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => kept.bookmark().map(Bookmark),
        }
    }

    /// About the moment `at`, within the last 30 days.
    pub async fn bookmark_at(&self, at: SystemTime) -> spelter::Result<Bookmark> {
        let at = milliseconds(at)?;
        match &self.place {
            Place::Live(_, storage) => marked(storage.bookmark_for(at)).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(_) => Err(spelter::Error::invalid(
                "an object from Objects::running goes back only to a moment it took with State::bookmark",
            )),
        }
    }

    /// Take everything the object keeps back to the moment `to`: its tables, its
    /// keys and its alarm, which rings at once when its time is over. **All it
    /// stored since is gone from it.** Then the object starts again, as with [`State::restart`]: this returns only an error, and every
    /// caller waiting for the object gets one too.
    ///
    /// `keep` gets the way back: the moment before, to which a second `restore`
    /// returns. **Store it outside this object**, such as in KV, in D1 or in
    /// another object. The object itself forgets it, so that is refused. When
    /// `keep` fails, nothing is taken back. The caller's error names the way back
    /// too, and so does the Worker's log.
    ///
    /// **Await it, and never drop it halfway**, as a `select` or `now_or_never`
    /// can. The object would run on, and what it stores from then on would be gone
    /// at its next start. A caller that hangs up does not stop it.
    ///
    /// No other event runs from before `keep` until the end, so no write is
    /// missing from the way back. The steps of the class's
    /// [`SCHEMA`](super::Object::SCHEMA) that the moment `to` did not have run
    /// again.
    ///
    /// ```
    /// # use spelter_cloudflare::{durable::{Bookmark, State}, kv};
    /// # spelter::declare! { pub Undo: kv::Namespace = kv::Namespace::new("Undo"); }
    /// async fn go_back(state: &State, undo: &kv::Store<Undo>, to: Bookmark) -> spelter::Result<()> {
    ///     let name = state.id();
    ///     state.restore(&to, async |before| undo.put(&name, before.to_string()).await).await?
    /// }
    /// ```
    pub async fn restore(
        &self,
        to: &Bookmark,
        keep: impl AsyncFnOnce(Bookmark) -> spelter::Result<()>,
    ) -> spelter::Result<!> {
        self.exclusively(async {
            self.synced().await?;
            let before = self.bookmark().await?;
            let writes = self.writes()?;
            keep(before.clone()).await?;
            if self.writes()? != writes {
                return Err(spelter::Error::invalid(
                    "the object would forget its way back, which it keeps in itself: store it outside, such as in KV",
                ));
            }
            let class = self.class();
            let reason = format!(
                "an object of the class {class} went back to {to}: restore {before} to undo it"
            );
            match &self.place {
                Place::Live(_, storage) => {
                    let armed = storage.restore_next(&to.0).map_err(refused)?;
                    JsFuture::from(armed).await.map_err(refused)?;
                    // The alarm that comes back does not ring by itself. This one
                    // wakes the object, and Cloudflare then goes by what is stored.
                    // From here on nothing may keep the object from stopping.
                    // https://developers.cloudflare.com/durable-objects/api/alarms/
                    let soon = js_sys::Date::now() + 1000.0;
                    if let Ok(set) = storage.set_alarm(soon) {
                        let _ = JsFuture::from(set).await;
                    }
                    let _ = self.synced().await;
                }
                #[cfg(all(feature = "testing", not(spelter_function)))]
                Place::Memory(kept) => kept.restore_next(&to.0)?,
            }
            self.stop(&reason).await
        })
        .await
    }

    pub(super) async fn synced(&self) -> spelter::Result<()> {
        match &self.place {
            Place::Live(_, storage) => {
                let synced = JsFuture::from(storage.sync().map_err(refused)?);
                synced.await.map(drop).map_err(refused)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => {
                kept.waits.set(kept.waits.get() + 1);
                Ok(())
            }
        }
    }

    #[cfg(all(test, feature = "testing", not(spelter_function)))]
    pub(super) fn waits(&self) -> u32 {
        match &self.place {
            Place::Memory(kept) => kept.waits.get(),
            Place::Live(..) => 0,
        }
    }

    fn writes(&self) -> spelter::Result<f64> {
        let total = "SELECT total_changes() AS n";
        match &self.place {
            Place::Live(_, storage) => {
                let total = storage.sql().exec(total, Array::new()).map_err(refused)?;
                let total = Reflect::get(&total.one(), &"n".into()).map_err(refused)?;
                Ok(total.as_f64().unwrap_or_default())
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => Ok(kept.writes() as f64),
        }
    }

    /// Delete everything the object keeps, its alarm too. Cloudflare forgets
    /// an object that keeps nothing, so one for each session or upload can
    /// clean up after itself.
    ///
    /// The tables are gone as well. The next statement runs the class's
    /// [`SCHEMA`](super::Object::SCHEMA) again before it, and finds them there
    /// and empty.
    pub async fn delete_all(&self) -> spelter::Result<()> {
        let storage = match &self.place {
            Place::Live(_, storage) => storage,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Place::Memory(kept) => {
                kept.delete_all()?;
                self.steps.due.set(!self.steps.all.is_empty());
                self.steps.jobs.set(Some(false));
                self.steps.real.set(Some(None));
                return Ok(());
            }
        };
        let alarm = storage.delete_alarm().map_err(refused)?;
        let all = storage.delete_all().map_err(refused)?;
        self.steps.due.set(!self.steps.all.is_empty());
        self.steps.jobs.set(Some(false));
        self.steps.real.set(Some(None));
        for deleted in [alarm, all] {
            JsFuture::from(deleted).await.map_err(refused)?;
        }
        Ok(())
    }
}

fn noted(promise: Promise, what: &'static str) {
    spawn_local(async move {
        if let Err(error) = JsFuture::from(promise).await {
            crate::log!("{what}: {}", crate::refusal::message(&error));
        }
    });
}

/// An object's [SQLite database](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/),
/// from [`State::sql`].
///
/// A statement is text of the program, or [`Statement::unchecked`]. Its
/// parameters are numbered, `?1`, `?2`.
///
/// SQLite keeps an integer exactly, and Cloudflare hands it over as a JavaScript
/// number, which is exact up to 2^53 - 1. A larger one is an error as a
/// parameter and in a field of an integer type. **Any other type gets it
/// rounded**, such as `f64` or `serde_json::Value`, since it cannot be told from
/// a `REAL`. Write and read it as text, with `CAST`.
pub struct Sql {
    engine: Engine,
    state: State,
}

enum Engine {
    Live(SqlStorage),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Rc<Kept>),
}

impl Sql {
    /// Bring the database to the class's schema, before the first statement
    /// that needs it.
    fn prepare(&self) -> spelter::Result<()> {
        let steps = &self.state.steps;
        match steps.due.replace(false) {
            true => (self.run_steps(steps.all)).inspect_err(|_| steps.due.set(true)),
            false => Ok(()),
        }
    }

    fn run_steps(&self, steps: &[&'static str]) -> spelter::Result<()> {
        #[derive(serde::Deserialize)]
        struct Ran {
            text: String,
        }
        self.execute(
            "CREATE TABLE IF NOT EXISTS spelter_steps (step INTEGER PRIMARY KEY, text TEXT NOT NULL)",
            &[],
        )?;
        let ran: Vec<Ran> = self.query("SELECT text FROM spelter_steps ORDER BY step", &[])?;
        for (index, step) in steps.iter().enumerate() {
            let text = step.replace("\r\n", "\n");
            let named = |step| super::step(index, super::begins(step));
            match ran.get(index) {
                Some(ran) if ran.text == text => continue,
                Some(ran) => {
                    let step = format!("{},", named(&ran.text));
                    return Err(crate::refusal::changed(&step, "this object", "step"));
                }
                None => {}
            }
            let step_and_record = || {
                self.run(&Statement::from(*step), &[])?.end()?;
                let record = "INSERT INTO spelter_steps (text) VALUES (?1)";
                self.execute(record, &[Value::from(&text)])
            };
            (self.state.transaction(step_and_record))
                .map_err(|error| error.context(format!("{} failed", named(&text))))?;
        }
        Ok(())
    }

    /// Run a statement for what it does, such as `INSERT`, and return how many
    /// rows it changed.
    pub fn execute(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
    ) -> spelter::Result<u64> {
        let before = self.changes()?;
        self.run(&statement.into(), params)?.end()?;
        Ok((self.changes()? - before) as u64)
    }

    fn changes(&self) -> spelter::Result<f64> {
        #[derive(serde::Deserialize)]
        struct Total {
            n: f64,
        }
        let total: Option<Total> = self.first("SELECT total_changes() AS n", &[])?;
        Ok(total.map_or(0.0, |total| total.n))
    }

    /// Every row, each read as a `T` by column name.
    pub fn query<T: DeserializeOwned>(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
    ) -> spelter::Result<Vec<T>> {
        self.run(&statement.into(), params)?.all()
    }

    /// The first row read as a `T`, or `None`.
    pub fn first<T: DeserializeOwned>(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
    ) -> spelter::Result<Option<T>> {
        self.run(&statement.into(), params)?.next()
    }

    /// Hand each row to `read` without holding them all in memory. What `read`
    /// writes to the same table can change which rows come next.
    pub fn each<T: DeserializeOwned>(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
        mut read: impl FnMut(T) -> spelter::Result<()>,
    ) -> spelter::Result<()> {
        let mut rows = self.run(&statement.into(), params)?;
        while let Some(next) = rows.next()? {
            read(next)?;
        }
        Ok(())
    }

    /// The size of the database, in bytes.
    pub fn size(&self) -> u64 {
        match &self.engine {
            Engine::Live(sql) => sql.database_size() as u64,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Engine::Memory(kept) => kept.size().unwrap_or_default(),
        }
    }

    fn run(&self, statement: &Statement, params: &[Value]) -> spelter::Result<Rows> {
        self.prepare()?;
        self.unprepared(statement, params)
    }

    /// Without the class's schema, for what is ours.
    pub(super) fn unprepared(
        &self,
        statement: &Statement,
        params: &[Value],
    ) -> spelter::Result<Rows> {
        params.iter().try_for_each(exact)?;
        match &self.engine {
            Engine::Live(sql) => {
                let params: Array = params.iter().map(Value::to_js).collect();
                let cursor = sql.exec(statement.text(), params).map_err(refused)?;
                Ok(Rows::Live(cursor.unchecked_into()))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Engine::Memory(kept) => {
                let rows = kept.rows(statement.text(), params)?;
                Ok(Rows::Memory(rows.into_iter()))
            }
        }
    }
}

pub(super) enum Rows {
    Live(JsCursor),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(std::vec::IntoIter<Js>),
}

impl Rows {
    fn next<T: DeserializeOwned>(&mut self) -> spelter::Result<Option<T>> {
        match self {
            Rows::Live(cursor) => {
                let next = cursor.next().map_err(refused)?;
                let field = |name: &str| Reflect::get(&next, &name.into()).map_err(refused);
                match field("done")?.is_truthy() {
                    true => Ok(None),
                    false => row(field("value")?).map(Some),
                }
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Rows::Memory(rows) => rows.next().map(Js::read).transpose(),
        }
    }

    // Cloudflare gives no promise about a cursor that is read later.
    // https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#exec
    pub(super) fn all<T: DeserializeOwned>(&mut self) -> spelter::Result<Vec<T>> {
        match self {
            Rows::Live(cursor) => cursor.rest().map_err(refused)?.iter().map(row).collect(),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Rows::Memory(rows) => rows.map(Js::read).collect(),
        }
    }

    fn end(&mut self) -> spelter::Result<()> {
        match self {
            Rows::Live(cursor) => cursor.rest().map(drop).map_err(refused),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Rows::Memory(_) => Ok(()),
        }
    }
}

impl Drop for Rows {
    fn drop(&mut self) {
        match self {
            // A statement left open locks its tables, and one that writes keeps the
            // object from storing anything. Before November 2026 there was no close.
            // https://github.com/cloudflare/workerd/commit/6bf27f03
            Rows::Live(cursor) => {
                if cursor.close().is_err() {
                    let _ = cursor.rest();
                }
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Rows::Memory(_) => {}
        }
    }
}

fn exact(value: &Value) -> spelter::Result<()> {
    const EXACT: u64 = (1 << f64::MANTISSA_DIGITS) - 1;
    match value {
        Value::Integer(n) if n.unsigned_abs() > EXACT => Err(spelter::Error::invalid(format!(
            "the integer {n} is beyond 2^53 - 1, up to where Cloudflare keeps one exactly: pass it as text and write CAST(?1 AS INTEGER)"
        ))),
        _ => Ok(()),
    }
}

fn row<T: DeserializeOwned>(row: JsValue) -> spelter::Result<T> {
    let fields: &Object = row.unchecked_ref();
    for entry in Object::entries(fields).iter() {
        let (name, value) = (Reflect::get_u32(&entry, 0), Reflect::get_u32(&entry, 1));
        if let (Ok(name), Ok(value)) = (name, value)
            && value.is_instance_of::<ArrayBuffer>()
        {
            Reflect::set(&row, &name, &Uint8Array::new(&value)).map_err(refused)?;
        }
    }
    serde_wasm_bindgen::from_value(row).map_err(unreadable)
}

/// Single values an object keeps by key, from [`State::kv`]. A key and its value
/// hold [at most 8 MB](https://developers.cloudflare.com/durable-objects/platform/limits/).
pub struct Kv(Keys);

enum Keys {
    Live(JsKv),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Rc<Kept>),
}

impl Kv {
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> spelter::Result<Option<T>> {
        match &self.0 {
            Keys::Live(keys) => {
                let value = keys.get(key).map_err(refused)?;
                match value.is_undefined() {
                    true => Ok(None),
                    false => serde_wasm_bindgen::from_value(value)
                        .map(Some)
                        .map_err(unreadable),
                }
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Keys::Memory(kept) => kept.get(key),
        }
    }

    pub fn put(&self, key: &str, value: &(impl Serialize + ?Sized)) -> spelter::Result<()> {
        match &self.0 {
            Keys::Live(keys) => {
                let value = serde_wasm_bindgen::to_value(value).map_err(unreadable)?;
                keys.put(key, &value).map_err(refused)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Keys::Memory(kept) => kept.put(key, value),
        }
    }

    /// Whether there was one.
    pub fn delete(&self, key: &str) -> spelter::Result<bool> {
        match &self.0 {
            Keys::Live(keys) => keys.delete(key).map_err(refused),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Keys::Memory(kept) => kept.delete(key),
        }
    }

    /// The keys and values `list` picks, in the order of the keys.
    pub fn list<T: DeserializeOwned>(&self, list: List) -> spelter::Result<Vec<(String, T)>> {
        match &self.0 {
            Keys::Live(keys) => {
                let options = serde_wasm_bindgen::to_value(&list).map_err(unreadable)?;
                let entries = keys.list(&options).map_err(refused)?;
                let entries = js_sys::try_iter(&entries).map_err(refused)?;
                (entries.into_iter().flatten())
                    .map(|entry| {
                        serde_wasm_bindgen::from_value(entry.map_err(refused)?).map_err(unreadable)
                    })
                    .collect()
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Keys::Memory(kept) => kept.list(&list),
        }
    }
}

/// Which keys [`Kv::list`] gives.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct List {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) end: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) limit: Option<u32>,
    pub(super) reverse: bool,
}

impl List {
    pub fn all() -> Self {
        List::default()
    }

    pub fn prefix(prefix: impl Into<String>) -> Self {
        List {
            prefix: Some(prefix.into()),
            ..List::default()
        }
    }

    /// From this key on.
    pub fn start(mut self, key: impl Into<String>) -> Self {
        self.start = Some(key.into());
        self
    }

    /// Up to this key and without it.
    pub fn end(mut self, key: impl Into<String>) -> Self {
        self.end = Some(key.into());
        self
    }

    pub fn limit(mut self, most: u32) -> Self {
        self.limit = Some(most);
        self
    }

    /// The last key first.
    pub fn reverse(mut self) -> Self {
        self.reverse = true;
        self
    }
}
