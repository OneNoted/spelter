use std::cell::Cell;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};

use ::worker::js_sys::{self, Array, ArrayBuffer, Object, Promise, Reflect, Uint8Array};
use ::worker::wasm_bindgen_futures::{JsFuture, spawn_local};
use ::worker::worker_sys::SqlStorage;

use super::State;
use super::socket::refused;
use crate::d1::Value;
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

    type JsCursor;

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

/// The class's [`Object::SCHEMA`](super::Object::SCHEMA), as one object has it.
pub(super) struct Steps {
    all: &'static [&'static str],
    /// They have not run since the object started, or all was deleted since.
    due: Cell<bool>,
}

impl Steps {
    pub(super) fn of(all: &'static [&'static str]) -> Self {
        Steps {
            all,
            due: Cell::new(!all.is_empty()),
        }
    }
}

fn unreadable(error: serde_wasm_bindgen::Error) -> spelter::Error {
    spelter::Error::invalid(crate::refusal::message(&error.into()))
}

fn milliseconds(at: SystemTime) -> spelter::Result<f64> {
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
        Sql {
            sql: self.storage.sql(),
            state: self.clone(),
        }
    }

    /// Single values by key, in the same database.
    pub fn kv(&self) -> Kv {
        Kv(self.storage.kv())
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
        let (mut writes, mut done) = (Some(writes), None);
        let due = self.steps.due.get();
        let ended = self.storage.transaction(&mut || {
            let ran = writes.take().map(|writes| writes());
            let undo = matches!(ran, Some(Err(_)));
            done = ran;
            match undo {
                true => Err(js_sys::Error::new("undo").into()),
                false => Ok(JsValue::UNDEFINED),
            }
        });
        if ended.is_err() {
            self.steps.due.set(due);
        }
        match (done, ended) {
            (Some(Err(error)), _) => Err(error),
            (_, Err(error)) => Err(refused(error)),
            (Some(done), Ok(_)) => done,
            (None, Ok(_)) => Err(spelter::Error::msg("the transaction did not run")),
        }
    }

    /// Ring [`Object::alarm`](super::Object::alarm) at `at`, or at once when
    /// that is over. An object has one alarm, and this replaces it.
    pub fn set_alarm(&self, at: SystemTime) -> spelter::Result<()> {
        self.ring_at(milliseconds(at)?)
    }

    /// Ring [`Object::alarm`](super::Object::alarm) after `delay`, in place of
    /// an alarm set before.
    pub fn set_alarm_in(&self, delay: Duration) -> spelter::Result<()> {
        self.ring_at(js_sys::Date::now() + delay.as_millis() as f64)
    }

    fn ring_at(&self, at: f64) -> spelter::Result<()> {
        let set = self.storage.set_alarm(at).map_err(refused)?;
        noted(set, "the alarm was not set");
        Ok(())
    }

    pub fn delete_alarm(&self) -> spelter::Result<()> {
        let deleted = self.storage.delete_alarm().map_err(refused)?;
        noted(deleted, "the alarm was not deleted");
        Ok(())
    }

    /// When the alarm rings. `None` without one, and while it is ringing.
    pub async fn alarm_time(&self) -> spelter::Result<Option<SystemTime>> {
        let at = JsFuture::from(self.storage.get_alarm().map_err(refused)?);
        let at = at.await.map_err(refused)?.as_f64();
        Ok(at.map(|at| UNIX_EPOCH + Duration::from_millis(at as u64)))
    }

    /// Delete everything the object keeps, its alarm too. Cloudflare forgets
    /// an object that keeps nothing, so one for each session or upload can
    /// clean up after itself.
    ///
    /// The tables are gone as well. The next statement runs the class's
    /// [`SCHEMA`](super::Object::SCHEMA) again before it, and finds them there
    /// and empty.
    pub async fn delete_all(&self) -> spelter::Result<()> {
        let alarm = self.storage.delete_alarm().map_err(refused)?;
        let all = self.storage.delete_all().map_err(refused)?;
        self.steps.due.set(!self.steps.all.is_empty());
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
    sql: SqlStorage,
    state: State,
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
                self.rows(&Statement::from(*step), &[])?;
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
        self.rows(&statement.into(), params)?;
        Ok((self.changes()? - before) as u64)
    }

    fn changes(&self) -> spelter::Result<f64> {
        let total = self.rows(&"SELECT total_changes() AS n".into(), &[])?;
        let total = Reflect::get(&total.get(0), &"n".into()).map_err(refused)?;
        Ok(total.as_f64().unwrap_or_default())
    }

    /// Every row, each read as a `T` by column name.
    pub fn query<T: DeserializeOwned>(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
    ) -> spelter::Result<Vec<T>> {
        let rows = self.rows(&statement.into(), params)?;
        rows.iter().map(row).collect()
    }

    /// The first row read as a `T`, or `None`.
    pub fn first<T: DeserializeOwned>(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
    ) -> spelter::Result<Option<T>> {
        let rows = self.run(&statement.into(), params)?;
        rows.next()?.map(row).transpose()
    }

    /// Hand each row to `read` without holding them all in memory. What `read`
    /// writes to the same table can change which rows come next.
    pub fn each<T: DeserializeOwned>(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
        mut read: impl FnMut(T) -> spelter::Result<()>,
    ) -> spelter::Result<()> {
        let rows = self.run(&statement.into(), params)?;
        while let Some(next) = rows.next()? {
            read(row(next)?)?;
        }
        Ok(())
    }

    /// The size of the database, in bytes.
    pub fn size(&self) -> u64 {
        self.sql.database_size() as u64
    }

    fn run(&self, statement: &Statement, params: &[Value]) -> spelter::Result<Rows> {
        self.prepare()?;
        let params: spelter::Result<Array> = params.iter().map(bound).collect();
        let cursor = self.sql.exec(statement.text(), params?);
        Ok(Rows(cursor.map_err(refused)?.unchecked_into()))
    }

    // Cloudflare gives no promise about a cursor that is read later.
    // https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#exec
    fn rows(&self, statement: &Statement, params: &[Value]) -> spelter::Result<Array> {
        self.run(statement, params)?.0.rest().map_err(refused)
    }
}

struct Rows(JsCursor);

impl Rows {
    fn next(&self) -> spelter::Result<Option<JsValue>> {
        let next = self.0.next().map_err(refused)?;
        let field = |name: &str| Reflect::get(&next, &name.into()).map_err(refused);
        match field("done")?.is_truthy() {
            true => Ok(None),
            false => field("value").map(Some),
        }
    }
}

impl Drop for Rows {
    fn drop(&mut self) {
        // A statement left open locks its tables, and one that writes keeps the
        // object from storing anything. Before November 2026 there was no close.
        // https://github.com/cloudflare/workerd/commit/6bf27f03
        if self.0.close().is_err() {
            let _ = self.0.rest();
        }
    }
}

fn bound(value: &Value) -> spelter::Result<JsValue> {
    const EXACT: u64 = (1 << f64::MANTISSA_DIGITS) - 1;
    match value {
        Value::Integer(n) if n.unsigned_abs() > EXACT => Err(spelter::Error::invalid(format!(
            "the integer {n} is beyond 2^53 - 1, up to where Cloudflare keeps one exactly: pass it as text and write CAST(?1 AS INTEGER)"
        ))),
        value => Ok(value.to_js()),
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
pub struct Kv(JsKv);

impl Kv {
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> spelter::Result<Option<T>> {
        let value = self.0.get(key).map_err(refused)?;
        match value.is_undefined() {
            true => Ok(None),
            false => serde_wasm_bindgen::from_value(value)
                .map(Some)
                .map_err(unreadable),
        }
    }

    pub fn put(&self, key: &str, value: &(impl Serialize + ?Sized)) -> spelter::Result<()> {
        let value = serde_wasm_bindgen::to_value(value).map_err(unreadable)?;
        self.0.put(key, &value).map_err(refused)
    }

    /// Whether there was one.
    pub fn delete(&self, key: &str) -> spelter::Result<bool> {
        self.0.delete(key).map_err(refused)
    }

    /// The keys and values `list` picks, in the order of the keys.
    pub fn list<T: DeserializeOwned>(&self, list: List) -> spelter::Result<Vec<(String, T)>> {
        let options = serde_wasm_bindgen::to_value(&list).map_err(unreadable)?;
        let entries = self.0.list(&options).map_err(refused)?;
        let entries = js_sys::try_iter(&entries).map_err(refused)?;
        (entries.into_iter().flatten())
            .map(|entry| {
                serde_wasm_bindgen::from_value(entry.map_err(refused)?).map_err(unreadable)
            })
            .collect()
    }
}

/// Which keys [`Kv::list`] gives.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct List {
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    reverse: bool,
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
