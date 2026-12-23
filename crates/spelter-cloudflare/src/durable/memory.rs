use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::future::poll_fn;
use std::pin::pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde::de::DeserializeOwned;
use spelter::Error;
use spelter::futures::future::LocalBoxFuture;
use spelter::futures::lock::Mutex;

use super::client::{Opened, Pair};
use super::socket::Socket;
use super::storage::{Alarm, List};
use super::{Asked, Running, State};
use crate::calls::Wire;
use crate::container::Declared;
use crate::d1::{Value, memory};
use crate::worker::Target;

pub(super) struct Kept {
    pub(super) id: String,
    pub(super) name: Option<String>,
    clock: Rc<Cell<u64>>,
    database: RefCell<Rc<Database>>,
    going: RefCell<Vec<Going>>,
    life: RefCell<Rc<Life>>,
    marks: RefCell<Vec<Database>>,
    next: RefCell<Option<Database>>,
    only: Mutex<()>,
    sections: Cell<u64>,
    exclusive: Cell<bool>,
    pub(super) waits: Cell<u32>,
    ended: RefCell<Vec<(String, String, Option<Error>)>>,
    world: Weak<World>,
    sockets: RefCell<Vec<Rc<Pair>>>,
    auto_reply: RefCell<Option<(String, String)>>,
}

/// What an object goes on with, beside its events.
struct Going {
    work: LocalBoxFuture<'static, ()>,
    /// The section it began in, which no other event interrupts.
    began: Option<u64>,
    /// The section that was open after it ran last, so its own if one is.
    holds: Option<u64>,
}

/// From one start of the object to the next.
#[derive(Default)]
struct Life {
    ended: RefCell<Option<String>>,
    waiting: RefCell<BTreeMap<u64, Waker>>,
    events: Cell<u64>,
}

struct Waiting<'a>(&'a Life, u64);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.borrow_mut().remove(&self.1);
        self.0.wake();
    }
}

impl Life {
    fn end(&self, reason: &str) {
        self.ended.replace(Some(reason.to_owned()));
        self.waiting.take().into_values().for_each(Waker::wake);
    }

    /// Each event looks again at what the object goes on with.
    fn wake(&self) {
        self.waiting.borrow().values().for_each(Waker::wake_by_ref);
    }

    fn over(&self) -> Option<Error> {
        self.ended.borrow().clone().map(Error::msg)
    }

    /// What `work` gives, or why the object stopped before.
    async fn of<T>(&self, work: impl Future<Output = T>) -> spelter::Result<T> {
        self.events.set(self.events.get() + 1);
        let waiting = Waiting(self, self.events.get());
        let mut work = pin!(work);
        poll_fn(|cx| {
            if let Some(over) = self.over() {
                return Poll::Ready(Err(over));
            }
            let done = work.as_mut().poll(cx);
            if let Some(over) = self.over() {
                return Poll::Ready(Err(over));
            }
            let mut all = self.waiting.borrow_mut();
            all.insert(waiting.1, cx.waker().clone());
            done.map(Ok)
        })
        .await
    }
}

struct Database {
    connection: Connection,
    watch: Arc<Watch>,
}

#[derive(Default)]
struct Watch {
    ours: AtomicBool,
    transaction: AtomicBool,
}

#[derive(Clone, Copy)]
struct Due {
    at: u64,
    scheduled: u64,
    retries: u32,
}

const MOST_RETRIES: u32 = 6;

fn broken(error: rusqlite::Error) -> Error {
    Error::invalid(memory::words(error))
}

// https://github.com/cloudflare/workerd/blob/12d79f4236ce9115700f348e7fb9dbd31246c6fc/src/workerd/util/sqlite.c++#L1134-L1457
fn allows(context: AuthContext<'_>, watch: &Watch) -> bool {
    use AuthAction::*;
    if watch.ours.load(Relaxed) {
        return true;
    }
    let free = |name: &str| {
        !name
            .get(..4)
            .is_some_and(|start| start.eq_ignore_ascii_case("_cf_"))
    };
    let other = |name: &str| !name.eq_ignore_ascii_case("main");
    if context.database_name.is_some_and(other) {
        return match context.action {
            Read { table_name, .. } | Update { table_name, .. } => {
                context.database_name == Some("temp") && free(table_name)
            }
            _ => false,
        };
    }
    match context.action {
        Select | Recursive | Analyze { .. } => true,
        CreateTable { table_name }
        | Delete { table_name }
        | DropTable { table_name }
        | Insert { table_name }
        | AlterTable { table_name, .. }
        | Read { table_name, .. }
        | Update { table_name, .. } => free(table_name),
        CreateView { view_name } | DropView { view_name } => free(view_name),
        Reindex { index_name } => free(index_name),
        CreateIndex {
            index_name: name,
            table_name,
        }
        | DropIndex {
            index_name: name,
            table_name,
        }
        | CreateTrigger {
            trigger_name: name,
            table_name,
        }
        | DropTrigger {
            trigger_name: name,
            table_name,
        } => free(name) && free(table_name),
        CreateVtable {
            table_name,
            module_name,
        }
        | DropVtable {
            table_name,
            module_name,
        } => {
            let module = module_name.to_ascii_lowercase();
            ["fts5", "fts5vocab", "rtree", "rtree_i32"].contains(&&*module) && free(table_name)
        }
        Transaction { .. } | Savepoint { .. } => {
            watch.transaction.store(true, Relaxed);
            false
        }
        Function { function_name } => {
            let name = function_name.to_ascii_lowercase();
            !name.starts_with("sqlite_")
                || name.starts_with("sqlite_rename_")
                || name == "sqlite_drop_column"
        }
        Pragma {
            pragma_name,
            pragma_value,
        } => pragma(&pragma_name.to_ascii_lowercase(), pragma_value, free),
        _ => false,
    }
}

fn pragma(name: &str, value: Option<&str>, free: impl Fn(&str) -> bool) -> bool {
    let number = |value: &str| value.parse::<i32>().is_ok();
    match name {
        "table_list" => true,
        "data_version" | "page_size" => value.is_none(),
        "case_sensitive_like"
        | "foreign_keys"
        | "defer_foreign_keys"
        | "ignore_check_constraints"
        | "legacy_alter_table"
        | "recursive_triggers"
        | "reverse_unordered_selects" => value.is_none_or(|value| {
            let value = value.trim_matches(['\'', '"']).to_ascii_lowercase();
            let known = ["true", "false", "yes", "no", "on", "off", "1", "0"];
            known.iter().any(|known| value.starts_with(known))
        }),
        "table_info" | "table_xinfo" | "foreign_key_list" | "index_info" | "index_list"
        | "index_xinfo" => value.is_some_and(free),
        "foreign_key_check" | "quick_check" => value.is_none_or(free),
        "optimize" => value.is_none_or(number),
        _ => false,
    }
}

impl Database {
    fn open() -> rusqlite::Result<Self> {
        use rusqlite::limits::Limit::*;
        let mut connection = memory::open()?;
        // https://developers.cloudflare.com/durable-objects/platform/limits/
        for (limit, most) in [
            (SQLITE_LIMIT_LENGTH, 8_000_000),
            (SQLITE_LIMIT_FUNCTION_ARG, 32),
            (SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 50),
            (SQLITE_LIMIT_EXPR_DEPTH, 100),
            (SQLITE_LIMIT_COMPOUND_SELECT, 5),
            (SQLITE_LIMIT_TRIGGER_DEPTH, 10),
        ] {
            connection.set_limit(limit, most)?;
        }
        connection.execute_batch(
            "CREATE TABLE _cf_KV (key TEXT PRIMARY KEY, value BLOB) WITHOUT ROWID;
             CREATE TABLE _cf_METADATA (key INTEGER PRIMARY KEY, value BLOB)",
        )?;
        let watch = Arc::new(Watch::default());
        let watching = watch.clone();
        connection.authorizer(Some(move |context: AuthContext<'_>| {
            match allows(context, &watching) {
                true => Authorization::Allow,
                false => Authorization::Deny,
            }
        }))?;
        Ok(Database { connection, watch })
    }

    fn copy(&self) -> rusqlite::Result<Self> {
        use rusqlite::backup::Backup;
        let mut copy = Database::open()?;
        self.watch.ours.store(true, Relaxed);
        copy.watch.ours.store(true, Relaxed);
        let copied = Backup::new(&self.connection, &mut copy.connection)
            .and_then(|all| all.run_to_completion(1000, Duration::ZERO, None));
        self.watch.ours.store(false, Relaxed);
        copy.watch.ours.store(false, Relaxed);
        copied.map(|()| copy)
    }

    fn ours<T>(&self, run: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> spelter::Result<T> {
        self.watch.ours.store(true, Relaxed);
        let ran = run(&self.connection);
        self.watch.ours.store(false, Relaxed);
        ran.map_err(broken)
    }
}

struct Undo<'a>(&'a Database);

impl Drop for Undo<'_> {
    fn drop(&mut self) {
        let undo = "ROLLBACK TO spelter_transaction; RELEASE spelter_transaction";
        let _ = self.0.ours(|sqlite| sqlite.execute_batch(undo));
    }
}

const LARGEST: f64 = ((1u64 << f64::MANTISSA_DIGITS) - 1) as f64;

fn kept(value: &mut serde_json::Value) -> spelter::Result<()> {
    use serde_json::Value::*;
    match value {
        Number(number) => {
            let double = number.as_f64().unwrap_or_default();
            if !number.is_f64() && double.abs() > LARGEST {
                return Err(Error::invalid(format!(
                    "{number} can't be represented as a JavaScript number"
                )));
            }
            if number.is_f64() && double.fract() == 0.0 && double.abs() <= LARGEST {
                *value = (double as i64).into();
            }
            Ok(())
        }
        Array(items) => items.iter_mut().try_for_each(kept),
        Object(fields) => fields.values_mut().try_for_each(kept),
        _ => Ok(()),
    }
}

fn read<T: DeserializeOwned>(text: &str) -> spelter::Result<T> {
    serde_json::from_str(text).map_err(|error| Error::invalid(error.to_string()))
}

impl Kept {
    fn database(&self) -> Rc<Database> {
        self.database.borrow().clone()
    }

    pub(super) fn now(&self) -> u64 {
        self.clock.get()
    }

    pub(super) fn rows(&self, sql: &str, params: &[Value]) -> spelter::Result<Vec<memory::Js>> {
        let database = self.database();
        database.watch.transaction.store(false, Relaxed);
        memory::rows(&database.connection, memory::Of::Object, sql, params).map_err(|error| {
            match database.watch.transaction.swap(false, Relaxed) {
                true => Error::invalid(
                    "an object's SQL cannot begin or end a transaction: use State::transaction, which undoes what an error leaves behind",
                ),
                false => error,
            }
        })
    }

    pub(super) fn size(&self) -> spelter::Result<u64> {
        let size = "SELECT (page_count - freelist_count) * page_size
            FROM pragma_page_count, pragma_freelist_count, pragma_page_size";
        let size = self
            .database()
            .ours(|sqlite| sqlite.query_row(size, [], |row| row.get::<_, i64>(0)))?;
        Ok(size as u64)
    }

    pub(super) fn transaction<T>(
        &self,
        writes: impl FnOnce() -> spelter::Result<T>,
    ) -> spelter::Result<T> {
        let database = self.database();
        database.ours(|sqlite| sqlite.execute_batch("SAVEPOINT spelter_transaction"))?;
        let undo = Undo(&database);
        let done = writes()?;
        database.ours(|sqlite| sqlite.execute_batch("RELEASE spelter_transaction"))?;
        std::mem::forget(undo);
        Ok(done)
    }

    pub(super) fn delete_all(&self) -> spelter::Result<()> {
        let empty = Database::open().map_err(broken)?;
        self.database.replace(Rc::new(empty));
        Ok(())
    }

    pub(super) fn get<T: DeserializeOwned>(&self, key: &str) -> spelter::Result<Option<T>> {
        let get = "SELECT value FROM _cf_KV WHERE key = ?1";
        let value: Option<String> = self
            .database()
            .ours(|sqlite| sqlite.query_row(get, [key], |row| row.get(0)).optional())?;
        match value.as_deref() {
            None | Some("null") => Ok(None),
            Some(value) => read(value).map(Some),
        }
    }

    pub(super) fn put(&self, key: &str, value: &(impl Serialize + ?Sized)) -> spelter::Result<()> {
        let value = serde_json::to_value(value);
        let mut value = value.map_err(|error| Error::invalid(error.to_string()))?;
        kept(&mut value)?;
        let put = "INSERT INTO _cf_KV VALUES (?1, ?2)
            ON CONFLICT (key) DO UPDATE SET value = excluded.value";
        self.database()
            .ours(|sqlite| sqlite.execute(put, [key, &value.to_string()]))
            .map(drop)
    }

    pub(super) fn delete(&self, key: &str) -> spelter::Result<bool> {
        let delete = "DELETE FROM _cf_KV WHERE key = ?1";
        let deleted = self
            .database()
            .ours(|sqlite| sqlite.execute(delete, [key]))?;
        Ok(deleted > 0)
    }

    pub(super) fn list<T: DeserializeOwned>(
        &self,
        list: &List,
    ) -> spelter::Result<Vec<(String, T)>> {
        let all: Vec<(String, String)> = self.database().ours(|sqlite| {
            let mut all = sqlite.prepare("SELECT key, value FROM _cf_KV ORDER BY key")?;
            let rows = all.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect()
        })?;
        let mut picked: Vec<_> = (all.into_iter())
            .filter(|(key, _)| {
                (list.prefix.as_ref()).is_none_or(|prefix| key.starts_with(prefix.as_str()))
                    && list.start.as_ref().is_none_or(|start| key >= start)
                    && list.end.as_ref().is_none_or(|end| key < end)
            })
            .collect();
        if list.reverse {
            picked.reverse();
        }
        picked.truncate(list.limit.map_or(usize::MAX, |most| most as usize));
        (picked.into_iter())
            .map(|(key, value)| Ok((key, read(&value)?)))
            .collect()
    }

    fn due(&self) -> spelter::Result<Option<Due>> {
        let due = "SELECT value FROM _cf_METADATA WHERE key = 1";
        let due: Option<String> = self
            .database()
            .ours(|sqlite| sqlite.query_row(due, [], |row| row.get(0)).optional())?;
        let due = due.map(|due| read::<(u64, u64, u32)>(&due)).transpose()?;
        Ok(due.map(|(at, scheduled, retries)| Due {
            at,
            scheduled,
            retries,
        }))
    }

    fn set_due(&self, due: Option<Due>) -> spelter::Result<()> {
        let database = self.database();
        database.ours(|sqlite| match due {
            None => sqlite.execute("DELETE FROM _cf_METADATA WHERE key = 1", []),
            Some(due) => sqlite.execute(
                "INSERT OR REPLACE INTO _cf_METADATA VALUES (1, ?1)",
                [format!("[{}, {}, {}]", due.at, due.scheduled, due.retries)],
            ),
        })?;
        Ok(())
    }

    pub(super) fn alarm(&self) -> spelter::Result<Option<u64>> {
        Ok(self.due()?.map(|due| due.at))
    }

    pub(super) fn set_alarm(&self, at: Option<u64>) -> spelter::Result<()> {
        self.set_due(at.map(|at| Due {
            at,
            scheduled: at,
            retries: 0,
        }))
    }

    pub(super) fn writes(&self) -> u64 {
        self.database().connection.total_changes()
    }

    pub(super) fn bookmark(&self) -> spelter::Result<String> {
        let mark = self.database().copy().map_err(broken)?;
        let mut marks = self.marks.borrow_mut();
        marks.push(mark);
        Ok(format!("{:08x}-in-memory", marks.len()))
    }

    pub(super) fn restore_next(&self, to: &str) -> spelter::Result<()> {
        let at = to
            .strip_suffix("-in-memory")
            .and_then(|at| usize::from_str_radix(at, 16).ok());
        let marks = self.marks.borrow();
        let mark = at
            .and_then(|at| marks.get(at.checked_sub(1)?))
            .ok_or_else(|| {
                Error::invalid(format!(
                    "{to} is no bookmark of this object: State::bookmark gives one"
                ))
            })?;
        self.next.replace(Some(mark.copy().map_err(broken)?));
        Ok(())
    }

    pub(super) fn sockets(&self, tag: Option<&str>) -> Vec<Socket> {
        let all = self.sockets.borrow();
        let tagged =
            |pair: &&Rc<Pair>| tag.is_none_or(|tag| pair.tags.iter().any(|one| one == tag));
        let open = all.iter().filter(|pair| pair.is_open()).filter(tagged);
        open.map(|pair| Socket::from(pair.clone())).collect()
    }

    pub(super) fn auto_reply(&self, text: &str) -> Option<(String, String)> {
        let reply = self.auto_reply.borrow().clone();
        reply.filter(|(message, _)| message == text)
    }

    // https://github.com/cloudflare/workerd/blob/main/src/workerd/api/actor-state.c++
    pub(super) fn reply_to(&self, message: &str, reply: &str) -> spelter::Result<()> {
        for (what, text) in [("Request", message), ("Response", reply)] {
            if text.len() > 2048 {
                return Err(Error::invalid(format!(
                    "{what} cannot be larger than 2048 bytes. A {} of size {} was provided.",
                    what.to_lowercase(),
                    text.len()
                )));
            }
        }
        let reply = (message.to_owned(), reply.to_owned());
        self.auto_reply.replace(Some(reply));
        Ok(())
    }

    pub(super) fn stop(&self, reason: &str) {
        self.life.borrow().end(reason);
    }

    pub(super) async fn exclusively<T>(
        &self,
        work: impl Future<Output = spelter::Result<T>>,
    ) -> spelter::Result<T> {
        let _only = match self.exclusive.get() {
            true => None,
            false => {
                let only = self.only.lock().await;
                self.sections.set(self.sections.get() + 1);
                Some(only)
            }
        };
        let mut work = pin!(work);
        poll_fn(|cx| {
            let outer = self.exclusive.replace(true);
            let polled = work.as_mut().poll(cx);
            self.exclusive.set(outer);
            polled
        })
        .await
    }

    pub(super) fn job_ended(&self, job: &str, id: &str, error: Option<Error>) {
        let ended = (job.to_owned(), id.to_owned(), error);
        self.ended.borrow_mut().push(ended);
    }

    pub(super) fn go_on(&self, work: LocalBoxFuture<'static, ()>) {
        let began = self.exclusive.get().then(|| self.sections.get());
        let holds = None;
        self.going.borrow_mut().push(Going { work, began, holds });
    }

    fn section(&self) -> Option<u64> {
        let open = self.only.try_lock().is_none();
        open.then(|| self.sections.get())
    }

    fn poll_going(&self, cx: &mut Context<'_>) {
        loop {
            let mut held_back = false;
            let mut all = self.going.take();
            let before = all.len();
            all.retain_mut(|going| {
                let section = self.section();
                if section.is_some() && ![going.began, going.holds].contains(&section) {
                    held_back = true;
                    return true;
                }
                let inside = section.is_some() && going.began == section;
                let outer = self.exclusive.replace(inside);
                let polled = going.work.as_mut().poll(cx);
                self.exclusive.set(outer);
                going.holds = self.section();
                polled.is_pending()
            });
            let ended = all.len() < before;
            let more = {
                let mut going = self.going.borrow_mut();
                let more = !going.is_empty();
                all.append(&mut going);
                *going = all;
                more
            };
            if ended {
                self.life.borrow().wake();
            }
            if !more && !(held_back && self.section().is_none()) {
                return;
            }
        }
    }

    /// What `event` gives, while the object goes on with the rest beside it.
    async fn beside<T>(&self, event: impl Future<Output = T>) -> T {
        let mut event = pin!(event);
        poll_fn(|cx| {
            let done = event.as_mut().poll(cx);
            if done.is_pending() {
                self.poll_going(cx);
            }
            done
        })
        .await
    }

    async fn settled(&self) {
        poll_fn(|cx| {
            self.poll_going(cx);
            match self.going.borrow().is_empty() {
                true => Poll::Ready(()),
                false => Poll::Pending,
            }
        })
        .await;
    }
}

type Begin = dyn Fn(State) -> LocalBoxFuture<'static, spelter::Result<Rc<dyn Running>>>;

pub(super) struct World {
    class: &'static str,
    container: Declared,
    keeps: super::Keeps,
    begin: OnceCell<Box<Begin>>,
    made: Cell<u64>,
    clock: Rc<Cell<u64>>,
    objects: RefCell<BTreeMap<String, Rc<One>>>,
}

struct One {
    kept: Rc<Kept>,
    starting: Mutex<()>,
    ringing: Mutex<()>,
    running: RefCell<Option<Rc<dyn Running>>>,
}

impl One {
    fn stopped(&self, life: &Rc<Life>) {
        if !Rc::ptr_eq(life, &self.kept.life.borrow()) {
            return;
        }
        self.kept.life.take();
        self.kept.going.take();
        self.kept.auto_reply.take();
        self.kept.sockets.take().iter().for_each(|pair| pair.cut());
        self.running.replace(None);
        if let Some(next) = self.kept.next.take() {
            self.kept.database.replace(Rc::new(next));
        }
    }
}

const MOST_RINGS: u32 = 10_000;

impl World {
    pub(super) fn new(class: &'static str, container: Declared, keeps: super::Keeps) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        World {
            class,
            container,
            keeps,
            begin: OnceCell::new(),
            made: Cell::new(0),
            clock: Rc::new(Cell::new(now.unwrap_or_default().as_millis() as u64)),
            objects: RefCell::default(),
        }
    }

    pub(super) fn begin(&self, begin: Box<Begin>) {
        let _ = self.begin.set(begin);
    }

    pub(super) fn reach(
        self: &Rc<Self>,
        asked: Asked<'_>,
    ) -> spelter::Result<(String, Target, Wire)> {
        let (id, name) = match asked {
            Asked::Named(name) => {
                let id = spelter::Artifact::content_digest(format!("{}/{name}", self.class));
                // https://developers.cloudflare.com/durable-objects/api/id/#name
                (id, (name.len() <= 1024).then(|| name.to_owned()))
            }
            Asked::New => {
                self.made.set(self.made.get() + 1);
                (format!("{:064x}", self.made.get()), None)
            }
            Asked::WithId(id) => {
                if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(Error::invalid(format!(
                        "{id:?} is not the ID of an object: an ID has 64 hexadecimal digits, and Stub::id gives it"
                    )));
                }
                (id.to_owned(), None)
            }
        };
        let one = self.one(&id, name)?;
        let stopped: Rc<RefCell<Option<String>>> = Rc::default();
        let fetched = (self.clone(), one.clone(), stopped.clone());
        let called = (self.clone(), one, stopped);
        let target = crate::container::answering(move |request| {
            let (world, one, stopped) = fetched.clone();
            Box::pin(async move {
                let run = async |running: Rc<dyn Running>| running.fetch(request).await;
                world.reached(&one, &stopped, run).await?
            })
        });
        let calls = Wire::answering(move |name, arguments| {
            let (world, one, stopped) = called.clone();
            Box::pin(async move {
                let run = async |running: Rc<dyn Running>| {
                    running.call(name.to_owned(), arguments, None).await
                };
                world.reached(&one, &stopped, run).await
            })
        });
        Ok((id, target, calls))
    }

    fn one(self: &Rc<Self>, id: &str, name: Option<String>) -> spelter::Result<Rc<One>> {
        if let Some(one) = self.objects.borrow().get(id) {
            return Ok(one.clone());
        }
        let one = Rc::new(One {
            kept: Rc::new(Kept {
                id: id.to_owned(),
                name,
                clock: self.clock.clone(),
                database: RefCell::new(Rc::new(Database::open().map_err(broken)?)),
                going: RefCell::default(),
                life: RefCell::default(),
                marks: RefCell::default(),
                next: RefCell::default(),
                only: Mutex::default(),
                sections: Cell::default(),
                exclusive: Cell::default(),
                waits: Cell::default(),
                ended: RefCell::default(),
                world: Rc::downgrade(self),
                sockets: RefCell::default(),
                auto_reply: RefCell::default(),
            }),
            starting: Mutex::default(),
            ringing: Mutex::default(),
            running: RefCell::default(),
        });
        self.objects.borrow_mut().insert(id.to_owned(), one.clone());
        Ok(one)
    }

    // https://developers.cloudflare.com/durable-objects/best-practices/error-handling/
    async fn reached<T>(
        &self,
        one: &One,
        stopped: &RefCell<Option<String>>,
        run: impl AsyncFnOnce(Rc<dyn Running>) -> T,
    ) -> spelter::Result<T> {
        if let Some(reason) = &*stopped.borrow() {
            return Err(Error::msg(reason.clone()));
        }
        let life = one.kept.life.borrow().clone();
        self.visited(one, run).await.inspect_err(|_| {
            stopped.replace(life.ended.borrow().clone());
        })
    }

    // https://github.com/cloudflare/workerd/blob/main/src/workerd/api/actor-state.c++
    pub(super) fn accept(kept: &Rc<Kept>, tags: &[&str]) -> spelter::Result<Opened> {
        let mut all: Vec<String> = Vec::new();
        for tag in tags {
            if all.iter().any(|one| one == tag) {
                continue;
            }
            if all.len() == 10 {
                return Err(Error::invalid(
                    "a Hibernatable WebSocket cannot have more than 10 tags",
                ));
            }
            if tag.len() > 256 {
                return Err(Error::invalid(format!(
                    "\"{tag}\" is longer than the max tag length (256 characters)."
                )));
            }
            all.push((*tag).to_owned());
        }
        let world = kept.world.upgrade();
        let world = world.ok_or_else(|| Error::msg("the objects of this test are gone"))?;
        let pair = Rc::new(Pair::tagged(all));
        kept.sockets.borrow_mut().push(pair.clone());
        let kept = kept.clone();
        Ok(Opened { kept, world, pair })
    }

    /// An event of the object `id` that a client causes.
    pub(super) async fn visit<T>(
        &self,
        id: &str,
        run: impl AsyncFnOnce(Rc<dyn Running>) -> T,
    ) -> spelter::Result<T> {
        let one = self.objects.borrow().get(id).cloned();
        let one = one.ok_or_else(|| Error::msg("the objects of this test are gone"))?;
        self.visited(&one, run).await
    }

    async fn visited<T>(
        &self,
        one: &One,
        run: impl AsyncFnOnce(Rc<dyn Running>) -> T,
    ) -> spelter::Result<T> {
        let done = self.event(one, run).await;
        let answered = self.answered(one).await;
        let done = done?;
        answered.map(|()| done)
    }

    /// The clients answer what the object closed. Each answer is an event of its own, so
    /// the error of one keeps none of the others back.
    async fn answered(&self, one: &One) -> spelter::Result<()> {
        let mut all = Ok(());
        loop {
            let next = (one.kept.sockets.borrow().iter())
                .find_map(|pair| Some((pair.clone(), pair.answer()?)));
            let Some((pair, close)) = next else {
                (one.kept.sockets.borrow_mut()).retain(|pair| pair.is_open());
                return all;
            };
            let run = async |running: Rc<dyn Running>| running.close(pair.into(), close).await;
            all = all.and(self.event(one, run).await.and_then(|done| done));
        }
    }

    /// One event of the object, from its start if it does not run, up to the end
    /// of what it goes on with.
    async fn event<T>(
        &self,
        one: &One,
        run: impl AsyncFnOnce(Rc<dyn Running>) -> T,
    ) -> spelter::Result<T> {
        if one.kept.exclusive.get() {
            return Err(Error::invalid(format!(
                "an object of the class {} calls itself in State::exclusively, and would wait for itself until Cloudflare resets it",
                self.class
            )));
        }
        let life = one.kept.life.borrow().clone();
        let event = life.of(async {
            drop(one.kept.beside(one.kept.only.lock()).await);
            let event = async {
                let running = self.started(one).await?;
                Ok(run(running).await)
            };
            let done = one.kept.beside(event).await;
            one.kept.settled().await;
            done
        });
        event.await.and_then(|done| done).inspect_err(|_| {
            if life.ended.borrow().is_some() {
                one.stopped(&life);
            }
        })
    }

    async fn started(&self, one: &One) -> spelter::Result<Rc<dyn Running>> {
        let _only = one.starting.lock().await;
        if let Some(running) = one.running.borrow().clone() {
            return Ok(running);
        }
        let state = State::kept(one.kept.clone(), self.container, self.keeps);
        let begin = self.begin.get().ok_or_else(|| {
            Error::invalid("the objects from Objects::running_with answer once their class has what it is given")
        })?;
        let running = begin(state).await?;
        one.running.replace(Some(running.clone()));
        Ok(running)
    }

    pub(super) fn restart(&self, id: &str) {
        if let Some(one) = self.objects.borrow().get(id) {
            let life = one.kept.life.borrow().clone();
            life.end("the test restarted the object");
            one.stopped(&life);
        }
    }

    /// Drop what the object holds in memory, and keep its WebSockets.
    pub(super) fn hibernate(&self, id: &str) -> spelter::Result<()> {
        let Some(one) = self.objects.borrow().get(id).cloned() else {
            return Ok(());
        };
        let life = one.kept.life.borrow().clone();
        if !life.waiting.borrow().is_empty() || !one.kept.going.borrow().is_empty() {
            return Err(Error::invalid(format!(
                "an object of the class {} hibernates only while it has nothing to do, and an event of it is not over",
                self.class
            )));
        }
        one.running.replace(None);
        Ok(())
    }

    fn next(&self, end: u64) -> spelter::Result<Option<(Rc<One>, Due)>> {
        let mut next: Option<(Rc<One>, Due)> = None;
        for one in self.objects.borrow().values() {
            if let Some(due) = one.kept.due()?
                && due.at <= end
                && next.as_ref().is_none_or(|(_, first)| due.at < first.at)
            {
                next = Some((one.clone(), due));
            }
        }
        Ok(next)
    }

    pub(super) async fn advance(&self, time: Duration) -> spelter::Result<()> {
        let end = self.clock.get() + time.as_millis() as u64;
        let mut failed: BTreeMap<String, Error> = BTreeMap::new();
        let mut jobs: BTreeMap<_, Error> = BTreeMap::new();
        let mut rings = 0;
        while let Some((one, due)) = self.next(end)? {
            rings += 1;
            if rings > MOST_RINGS {
                return Err(Error::invalid(format!(
                    "the alarms of the Durable Object class {} rang more than {MOST_RINGS} times in {time:?}: advance by less, or set them further apart",
                    self.class
                )));
            }
            self.clock.set(self.clock.get().max(due.at));
            match self.ring(&one, due).await? {
                Some(error) => failed.insert(one.kept.id.clone(), error),
                None => failed.remove(&one.kept.id),
            };
            if let Err(error) = self.answered(&one).await {
                failed.insert(one.kept.id.clone(), error);
            }
            for (job, id, error) in one.kept.ended.take() {
                let job = (one.kept.id.clone(), job, id);
                match error {
                    Some(error) => jobs.insert(job, error),
                    None => jobs.remove(&job),
                };
            }
        }
        self.clock.set(self.clock.get().max(end));
        let mut failed = failed.into_values().chain(jobs.into_values());
        failed.next().map_or(Ok(()), Err)
    }

    async fn ring(&self, one: &One, due: Due) -> spelter::Result<Option<Error>> {
        let alarm = Alarm {
            scheduled: UNIX_EPOCH + Duration::from_millis(due.scheduled),
            retries: due.retries,
        };
        let _one_at_a_time = one.ringing.lock().await;
        let rung = Cell::new(false);
        // The object starts before its alarm rings, and may set another one.
        // https://developers.cloudflare.com/durable-objects/api/alarms/#setalarm
        let run = async |running: Rc<dyn Running>| {
            if one.kept.alarm()? != Some(due.at) {
                return Ok(());
            }
            rung.set(true);
            one.kept.set_due(None)?;
            running.alarm(alarm).await
        };
        let rang = self.event(one, run).await.and_then(|rang| rang);
        if rang.is_err() && !rung.get() {
            one.kept.set_due(None)?;
        }
        let Err(error) = rang else { return Ok(None) };
        let after = 2u64 << due.retries;
        let then = match (one.kept.due()?, due.retries) {
            (Some(_), _) => "and another one is set",
            (None, MOST_RETRIES) => "for the seventh time, and Cloudflare gives it up",
            (None, retries) => {
                one.kept.set_due(Some(Due {
                    at: self.clock.get() + after * 1000,
                    scheduled: due.scheduled,
                    retries: retries + 1,
                }))?;
                &format!("and rings again after {after} seconds")
            }
        };
        let object = one.kept.name.as_ref().unwrap_or(&one.kept.id);
        Ok(Some(error.context(format!(
            "the alarm of the {} {object:?} failed, {then}",
            self.class
        ))))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::{Duration, UNIX_EPOCH};

    use spelter::futures::future::join;

    use super::Life;
    use crate::durable::{Alarm, Bookmark, Object, Objects, State, object};
    use crate::worker::Request;

    struct Clock {
        state: State,
        held: RefCell<u32>,
    }

    #[object]
    impl Object for Clock {
        const CLASS: &'static str = "Clock";
        const SCHEMA: &'static [&'static str] = &["CREATE TABLE holds (n INTEGER)"];
        type Given = ();

        async fn start(state: State, _: &()) -> spelter::Result<Self> {
            let due = state.alarm_time().await?.is_some();
            state.kv().put("due", &due)?;
            if let Some(again) = state.kv().get("again")? {
                state.kv().delete("again")?;
                state.set_alarm_in(Duration::from_secs(again))?;
            }
            let held = RefCell::default();
            Ok(Clock { state, held })
        }

        async fn alarm(&self, _: &(), alarm: Alarm) -> spelter::Result<()> {
            tokio::task::yield_now().await;
            let kv = self.state.kv();
            let every: Option<u64> = kv.get("every")?;
            if every == Some(0) {
                return self.state.set_alarm_in(Duration::ZERO);
            }
            let mut rings: Vec<(u32, u64)> = kv.get("rings")?.unwrap_or_default();
            let due = alarm.scheduled.duration_since(UNIX_EPOCH).unwrap();
            rings.push((alarm.retries, due.as_millis() as u64));
            kv.put("rings", &rings)?;
            if let Some(every) = every {
                self.state.set_alarm_in(Duration::from_millis(every))?;
            }
            match rings.len() as u64 <= kv.get("fails")?.unwrap_or(0) {
                true => Err(spelter::Error::msg("not yet")),
                false => Ok(()),
            }
        }

        #[call]
        async fn set(&self, _: &(), fails: u64, every: Option<u64>) -> spelter::Result<()> {
            self.state.kv().put("fails", &fails)?;
            self.state.kv().put("every", &every)?;
            self.state.set_alarm_in(Duration::from_secs(1))
        }

        #[call]
        async fn rings(&self, _: &()) -> spelter::Result<Vec<(u32, u64)>> {
            Ok(self.state.kv().get("rings")?.unwrap_or_default())
        }

        #[call]
        async fn hold(&self, _: &()) -> spelter::Result<u32> {
            *self.held.borrow_mut() += 1;
            let hold = "INSERT INTO holds VALUES (?1)";
            self.state
                .sql()
                .execute(hold, &[(*self.held.borrow()).into()])?;
            let kept = self.state.clone();
            self.state
                .wait_until(async move { kept.kv().put("later", &true) })?;
            Ok(*self.held.borrow())
        }

        #[call]
        async fn holds(&self, _: &()) -> spelter::Result<Vec<u32>> {
            #[derive(serde::Deserialize)]
            struct Hold {
                n: u32,
            }
            let holds: Vec<Hold> = self.state.sql().query("SELECT n FROM holds", &[])?;
            Ok(holds.into_iter().map(|hold| hold.n).collect())
        }

        #[call]
        async fn due(&self, _: &(), again: Option<u64>) -> spelter::Result<Option<bool>> {
            self.state.kv().put("again", &again)?;
            self.state.kv().get("due")
        }

        #[call]
        async fn later(&self, _: &()) -> spelter::Result<Option<bool>> {
            self.state.kv().get("later")
        }

        #[call]
        async fn who(&self, _: &()) -> spelter::Result<(String, Option<String>)> {
            Ok((self.state.id(), self.state.name()))
        }

        #[call]
        async fn orphan(&self, _: &()) -> spelter::Result<(String, u64, usize)> {
            let sql = self.state.sql();
            sql.execute("CREATE TABLE halls (id INTEGER PRIMARY KEY)", &[])?;
            let shows =
                "CREATE TABLE shows (hall INTEGER REFERENCES halls DEFERRABLE INITIALLY DEFERRED)";
            sql.execute(shows, &[])?;
            let add = |text: &'static str| self.state.transaction(|| sql.execute(text, &[]));
            let orphan = add("INSERT INTO shows VALUES (1)").unwrap_err();
            let next = add("INSERT INTO halls VALUES (2)")?;
            let left = sql.query::<serde_json::Value>("SELECT hall FROM shows", &[])?;
            Ok((orphan.to_string(), next, left.len()))
        }

        #[call]
        async fn refused(&self, _: &()) -> spelter::Result<Vec<String>> {
            let begin = self.state.sql().execute("BEGIN", &[]).map(drop);
            let big = self.state.kv().put("big", &u64::MAX);
            let container = self.state.container().map(drop);
            let all = [begin, big, container];
            Ok(all.map(|one| one.unwrap_err().to_string()).to_vec())
        }
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[tokio::test]
    async fn an_alarm_that_fails_is_tried_six_times_more_and_then_given_up() {
        let clocks = Objects::<Clock>::running(());
        let one = clocks.named("one").unwrap();
        one.set(7, None).await.unwrap();
        clocks.advance(SECOND / 2).await.unwrap();
        assert_eq!(one.rings().await.unwrap(), []);
        let failed = clocks.advance(SECOND * 100).await.unwrap_err().to_string();
        let says =
            "the alarm of the Clock \"one\" failed, and rings again after 64 seconds: not yet";
        assert_eq!(failed, says);
        let failed = clocks.advance(SECOND * 100).await.unwrap_err().to_string();
        let says = "the alarm of the Clock \"one\" failed, for the seventh time, and Cloudflare gives it up: not yet";
        assert_eq!(failed, says);
        clocks.advance(SECOND * 1000).await.unwrap();
        let rings = one.rings().await.unwrap();
        let due = rings[0].1;
        assert_eq!(rings, (0..7).map(|n| (n, due)).collect::<Vec<_>>());

        let two = clocks.named("two").unwrap();
        two.set(3, None).await.unwrap();
        clocks.advance(SECOND * 60).await.unwrap();
        assert_eq!(two.rings().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn an_alarm_that_sets_itself_rings_on_and_one_without_end_is_an_error() {
        let clocks = Objects::<Clock>::running(());
        let one = clocks.unique().unwrap();
        one.set(0, Some(1000)).await.unwrap();
        clocks.advance(SECOND * 10).await.unwrap();
        assert_eq!(one.rings().await.unwrap().len(), 10);
        one.set(0, Some(0)).await.unwrap();
        let endless = clocks.advance(SECOND).await.unwrap_err().to_string();
        let says = "the alarms of the Durable Object class Clock rang more than 10000 times in 1s: advance by less, or set them further apart";
        assert_eq!(endless, says);
    }

    #[tokio::test]
    async fn a_restarted_object_has_its_rows_keys_and_alarm_and_not_its_memory() {
        let clocks = Objects::<Clock>::running(());
        let one = clocks.named("one").unwrap();
        one.set(0, None).await.unwrap();
        assert_eq!(one.hold().await.unwrap(), 1);
        assert_eq!(one.hold().await.unwrap(), 2);
        clocks.restart(&one).unwrap();
        assert_eq!(one.hold().await.unwrap(), 1);
        assert_eq!(one.holds().await.unwrap(), [1, 2, 1]);
        assert_eq!(one.later().await.unwrap(), Some(true));
        assert_eq!(one.due(None).await.unwrap(), Some(true));
        clocks.restart(&one).unwrap();
        clocks.advance(SECOND).await.unwrap();
        assert_eq!(one.rings().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_object_that_wakes_for_its_alarm_sees_it_and_may_put_it_off() {
        let clocks = Objects::<Clock>::running(());
        let one = clocks.named("one").unwrap();
        assert_eq!(one.due(None).await.unwrap(), Some(false));
        one.set(0, None).await.unwrap();
        clocks.restart(&one).unwrap();
        clocks.advance(SECOND).await.unwrap();
        assert_eq!(one.due(None).await.unwrap(), Some(true));
        assert_eq!(one.rings().await.unwrap().len(), 1);

        one.set(0, None).await.unwrap();
        one.due(Some(5)).await.unwrap();
        clocks.restart(&one).unwrap();
        clocks.advance(SECOND * 5).await.unwrap();
        assert_eq!(one.rings().await.unwrap().len(), 1);
        clocks.advance(SECOND).await.unwrap();
        assert_eq!(one.rings().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn two_that_let_time_pass_at_once_never_turn_it_back() {
        let clocks = Objects::<Clock>::running(());
        let one = clocks.named("one").unwrap();
        one.set(0, None).await.unwrap();
        let (short, long) = (clocks.advance(SECOND), clocks.advance(SECOND * 10));
        let (short, long) = spelter::futures::future::join(short, long).await;
        short.and(long).unwrap();
        one.set(0, None).await.unwrap();
        clocks.advance(SECOND).await.unwrap();
        let rings = one.rings().await.unwrap();
        assert_eq!(rings[1].1 - rings[0].1, 11_000);
    }

    /// Starts only once what an earlier start left running is over.
    struct Late(State);

    #[object]
    impl Object for Late {
        const CLASS: &'static str = "Late";
        type Given = ();

        async fn start(state: State, _: &()) -> spelter::Result<Self> {
            let later = state.clone();
            state.wait_until(async move {
                tokio::task::yield_now().await;
                later.kv().put("ready", &true)
            })?;
            match state.kv().get("ready")? {
                Some(true) => Ok(Late(state)),
                _ => Err(spelter::Error::msg("not ready")),
            }
        }

        #[call]
        async fn name(&self, _: &()) -> spelter::Result<Option<String>> {
            Ok(self.0.name())
        }
    }

    #[tokio::test]
    async fn what_a_failed_start_goes_on_with_is_over_before_the_caller_knows() {
        let late = Objects::<Late>::running(());
        let one = late.named("one").unwrap();
        assert_eq!(one.name().await.unwrap_err().to_string(), "not ready");
        assert_eq!(one.name().await.unwrap().as_deref(), Some("one"));
        for (length, named) in [(1024, true), (1025, false)] {
            let long = late.named(&"n".repeat(length)).unwrap();
            long.name().await.unwrap_err();
            assert_eq!(long.name().await.unwrap().is_some(), named, "{length}");
        }
    }

    struct Wrong(State);

    #[object]
    impl Object for Wrong {
        const CLASS: &'static str = "Wrong";
        const SCHEMA: &'static [&'static str] = &[
            "CREATE TABLE seats (id INTEGER)",
            "ALTER TABLE seat ADD COLUMN who TEXT",
        ];
        type Given = ();

        async fn start(state: State, _: &()) -> spelter::Result<Self> {
            Ok(Wrong(state))
        }

        #[call]
        async fn free(&self, _: &()) -> spelter::Result<u64> {
            self.0.sql().execute("DELETE FROM seats", &[])
        }
    }

    #[tokio::test]
    async fn a_wrong_step_of_a_schema_fails_the_test_with_its_name() {
        let one = Objects::<Wrong>::running(()).named("one").unwrap();
        for _ in 0..2 {
            assert_eq!(
                one.free().await.unwrap_err().to_string(),
                "step 2 of the schema, \"ALTER TABLE seat ADD COLUMN who TEXT\" failed: no such table: seat: SQLITE_ERROR"
            );
        }
    }

    #[tokio::test]
    async fn an_object_is_one_wherever_it_is_reached() {
        let clocks = Objects::<Clock>::running(());
        let one = clocks.named("one").unwrap();
        assert_eq!(one.id().len(), 64);
        let who = (one.id().to_owned(), Some("one".to_owned()));
        assert_eq!(one.who().await.unwrap(), who);
        assert_eq!(
            (one.hold().await.unwrap(), one.hold().await.unwrap()),
            (1, 2)
        );
        assert_eq!(one.later().await.unwrap(), Some(true));
        let again = clocks.with_id(one.id()).unwrap();
        assert_eq!(again.hold().await.unwrap(), 3);

        let (new, other) = (clocks.unique().unwrap(), clocks.unique().unwrap());
        assert_ne!(new.id(), other.id());
        assert_eq!(new.who().await.unwrap(), (new.id().to_owned(), None));
        assert_eq!(other.later().await.unwrap(), None);
        let unknown = clocks.with_id("one").err().unwrap().to_string();
        assert_eq!(
            unknown,
            "\"one\" is not the ID of an object: an ID has 64 hexadecimal digits, and Stub::id gives it"
        );
        let requested = one.fetch(Request::get("/")).await.unwrap_err();
        assert_eq!(
            requested.to_string(),
            "the class Clock answers only calls, not requests"
        );
    }

    #[tokio::test]
    async fn a_transaction_that_fails_at_its_end_is_undone_too() {
        let one = Objects::<Clock>::running(()).named("one").unwrap();
        let (orphan, next, left) = one.orphan().await.unwrap();
        assert!(
            orphan.starts_with("FOREIGN KEY constraint failed"),
            "{orphan}"
        );
        assert_eq!((next, left), (1, 0));
    }

    #[tokio::test]
    async fn what_a_test_cannot_have_says_so() {
        let clocks = Objects::<Clock>::running(());
        let one = clocks.named("one").unwrap();
        assert_eq!(
            one.refused().await.unwrap(),
            [
                "an object's SQL cannot begin or end a transaction: use State::transaction, which undoes what an error leaves behind",
                "18446744073709551615 can't be represented as a JavaScript number",
                "the class Clock declares no container; say what it runs in its CONTAINER",
            ]
        );
        let answering =
            Objects::<Clock>::answering(|_, _| async { Ok(crate::worker::Response::ok("")) });
        let refused = answering.advance(SECOND).await.unwrap_err().to_string();
        assert_eq!(
            refused,
            "only objects from Objects::running can be restarted, and have a clock"
        );
    }

    spelter::declare! {
        pub Undo: crate::kv::Namespace = crate::kv::Namespace::new("Undo");
    }

    #[derive(spelter::Bindings)]
    struct LedgerDeps {
        undo: crate::kv::Store<Undo>,
        own: Objects<Ledger>,
    }

    struct Ledger {
        state: State,
        held: Cell<u32>,
    }

    #[object]
    impl Object for Ledger {
        const CLASS: &'static str = "Ledger";
        const SCHEMA: &'static [&'static str] = &["CREATE TABLE entries (n INTEGER)"];
        type Given = LedgerDeps;

        async fn start(state: State, _: &LedgerDeps) -> spelter::Result<Self> {
            let held = Cell::default();
            Ok(Ledger { state, held })
        }

        async fn alarm(&self, _: &LedgerDeps, _: Alarm) -> spelter::Result<()> {
            self.state.kv().put("rang", &true)
        }

        #[call]
        async fn mark(&self, _: &LedgerDeps) -> spelter::Result<Bookmark> {
            self.state.bookmark().await
        }

        #[call]
        async fn add(&self, _: &LedgerDeps, n: u32) -> spelter::Result<u32> {
            let add = "INSERT INTO entries VALUES (?1)";
            self.state.sql().execute(add, &[n.into()])?;
            self.state.kv().put("last", &n)?;
            self.state.set_alarm_in(SECOND)?;
            self.held.set(self.held.get() + 1);
            Ok(self.held.get())
        }

        #[call]
        async fn all(&self, _: &LedgerDeps) -> spelter::Result<(Vec<u32>, Option<u32>, bool)> {
            #[derive(serde::Deserialize)]
            struct Entry {
                n: u32,
            }
            let all: Vec<Entry> = self.state.sql().query("SELECT n FROM entries", &[])?;
            let last = self.state.kv().get("last")?;
            let alarm = self.state.alarm_time().await?.is_some();
            Ok((all.into_iter().map(|entry| entry.n).collect(), last, alarm))
        }

        #[call]
        async fn back(&self, given: &LedgerDeps, to: Bookmark) -> spelter::Result<u32> {
            let keep = async |before: Bookmark| given.undo.put("ledger", before.to_string()).await;
            self.state.restore(&to, keep).await?
        }

        #[call]
        async fn add_later(&self, given: &LedgerDeps, n: u32) -> spelter::Result<u32> {
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            self.add(given, n).await
        }

        #[call]
        async fn rang(&self, _: &LedgerDeps) -> spelter::Result<bool> {
            Ok(self.state.kv().get("rang")?.unwrap_or(false))
        }

        #[call]
        async fn way_back(&self, given: &LedgerDeps) -> spelter::Result<Option<String>> {
            given.undo.get("ledger").await
        }

        #[call]
        async fn back_badly(
            &self,
            _: &LedgerDeps,
            to: Bookmark,
            inside: bool,
        ) -> spelter::Result<()> {
            let keep = async |before: Bookmark| match inside {
                true => self.state.kv().put("undo", &before),
                false => Err(spelter::Error::msg("nowhere to keep it")),
            };
            self.state.restore(&to, keep).await?
        }

        #[call]
        async fn restart(&self, _: &LedgerDeps) -> spelter::Result<u32> {
            self.state.restart("a new plan").await?
        }

        #[call]
        async fn wait(&self, _: &LedgerDeps) -> spelter::Result<()> {
            std::future::pending().await
        }

        #[call]
        async fn itself(&self, given: &LedgerDeps) -> spelter::Result<()> {
            let own = given.own.named("one")?;
            self.state.exclusively(own.mark()).await.map(drop)
        }
    }

    fn ledgers() -> Objects<Ledger> {
        let undo = crate::kv::Store::memory();
        Objects::running_with(|own| LedgerDeps { undo, own })
    }

    #[tokio::test]
    async fn an_object_goes_back_to_a_moment_and_finds_its_way_again_outside() {
        let ledgers = ledgers();
        let one = || ledgers.named("one").unwrap();
        let empty = one().mark().await.unwrap();
        one().add(1).await.unwrap();
        ledgers.advance(SECOND).await.unwrap();
        let first = one().mark().await.unwrap();
        assert!(empty < first);
        assert_eq!(one().add(2).await.unwrap(), 2);
        assert_eq!(one().all().await.unwrap(), (vec![1, 2], Some(2), true));

        let waiting = one();
        let caller = one();
        let (waited, went) = join(waiting.wait(), caller.back(first.clone())).await;
        let went = went.unwrap_err().to_string();
        let before = one().way_back().await.unwrap().unwrap();
        assert_eq!(
            went,
            format!(
                "an object of the class Ledger went back to {first}: restore {before} to undo it"
            )
        );
        assert_eq!(waited.unwrap_err().to_string(), went);
        assert_eq!(caller.all().await.unwrap_err().to_string(), went);
        assert_eq!(one().all().await.unwrap(), (vec![1], Some(1), false));
        assert_eq!(one().add(3).await.unwrap(), 1);

        one().back(Bookmark::new(before)).await.unwrap_err();
        assert_eq!(one().all().await.unwrap(), (vec![1, 2], Some(2), true));
        ledgers.advance(SECOND * 10).await.unwrap();
        assert_eq!(one().all().await.unwrap(), (vec![1, 2], Some(2), false));
        assert!(one().rang().await.unwrap());
        one().back(empty).await.unwrap_err();
        assert_eq!(one().all().await.unwrap(), (vec![], None, false));
    }

    #[tokio::test]
    async fn an_event_from_before_writes_nothing_into_what_came_back() {
        let ledgers = ledgers();
        let one = || ledgers.named("one").unwrap();
        one().add(1).await.unwrap();
        let first = one().mark().await.unwrap();
        one().add(2).await.unwrap();
        let waiting = one();
        let mut late = Box::pin(waiting.add_later(3));
        for _ in 0..3 {
            assert!(spelter::futures::poll!(late.as_mut()).is_pending());
        }
        one().back(first).await.unwrap_err();
        assert!(late.await.is_err());
        assert_eq!(one().all().await.unwrap(), (vec![1], Some(1), true));
        assert_eq!(one().add(4).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn an_event_leaves_one_waker_while_it_waits_and_none_after() {
        let life = Life::default();
        let waits = async {
            for _ in 0..5 {
                tokio::task::yield_now().await;
                assert!(life.waiting.borrow().len() <= 1);
            }
        };
        life.of(waits).await.unwrap();
        assert!(life.waiting.borrow().is_empty());
        let mut dropped = Box::pin(life.of(std::future::pending::<()>()));
        assert!(spelter::futures::poll!(dropped.as_mut()).is_pending());
        assert_eq!(life.waiting.borrow().len(), 1);
        drop(dropped);
        assert!(life.waiting.borrow().is_empty());
    }

    /// Its start and its calls go on with work that waits for them, or that they
    /// wait for.
    struct Greeter {
        state: State,
        ours: Rc<tokio::sync::Notify>,
        theirs: Rc<tokio::sync::Notify>,
        said: Rc<RefCell<Vec<String>>>,
    }

    impl Greeter {
        fn go_on(&self, work: impl Future<Output = ()> + 'static) -> spelter::Result<()> {
            self.state.wait_until(async move {
                work.await;
                Ok(())
            })
        }
    }

    #[object]
    impl Object for Greeter {
        const CLASS: &'static str = "Greeter";
        type Given = ();

        async fn start(state: State, _: &()) -> spelter::Result<Self> {
            let (ours, theirs) = (Rc::default(), Rc::default());
            let said = Rc::default();
            let greeter = Greeter {
                state,
                ours,
                theirs,
                said,
            };
            let (ours, theirs) = (greeter.ours.clone(), greeter.theirs.clone());
            greeter.go_on(async move {
                theirs.notify_one();
                ours.notified().await;
            })?;
            Ok(greeter)
        }

        #[call]
        async fn greet(&self, _: &()) -> spelter::Result<()> {
            self.theirs.notified().await;
            self.ours.notify_one();
            Ok(())
        }

        #[call]
        async fn by_turns(&self, given: &()) -> spelter::Result<Vec<String>> {
            self.greet(given).await?;
            let (ours, theirs, said) = (self.ours.clone(), self.theirs.clone(), self.said.clone());
            self.go_on(async move {
                for _ in 0..3 {
                    ours.notified().await;
                    said.borrow_mut().push("pong".into());
                    theirs.notify_one();
                }
            })?;
            for _ in 0..3 {
                self.said.borrow_mut().push("ping".into());
                self.ours.notify_one();
                self.theirs.notified().await;
            }
            Ok(self.said.take())
        }

        /// Never answers, and leaves work that writes a little later.
        #[call]
        async fn leave(&self, _: &()) -> spelter::Result<()> {
            let kv = self.state.kv();
            self.state.wait_until(async move {
                for _ in 0..2 {
                    tokio::task::yield_now().await;
                }
                kv.put("left", &true)
            })?;
            std::future::pending().await
        }

        #[call]
        async fn left(&self, _: &()) -> spelter::Result<Option<bool>> {
            self.ours.notify_one();
            self.state.kv().get("left")
        }

        /// Work that adds work, begun before a section and in it.
        #[call]
        async fn alone(&self, given: &()) -> spelter::Result<Vec<String>> {
            self.greet(given).await?;
            let (state, said) = (self.state.clone(), self.said.clone());
            self.go_on(async move {
                said.borrow_mut().push("before".into());
                tokio::task::yield_now().await;
                said.borrow_mut().push("held back".into());
                let _ = state.wait_until(async move {
                    said.borrow_mut().push("added".into());
                    Ok(())
                });
            })?;
            tokio::task::yield_now().await;
            let section = self.state.exclusively(async {
                self.said.borrow_mut().push("in".into());
                let (ours, said) = (self.ours.clone(), self.said.clone());
                self.go_on(async move {
                    said.borrow_mut().push("begun inside".into());
                    ours.notify_one();
                })?;
                self.ours.notified().await;
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                self.said.borrow_mut().push("out".into());
                Ok(())
            });
            section.await?;
            self.said(given).await
        }

        /// Work begun in a first section, and still there in a second.
        #[call]
        async fn one_and_another(&self, given: &()) -> spelter::Result<Vec<String>> {
            self.greet(given).await?;
            let said = self.said.clone();
            let first = self.state.exclusively(async {
                self.go_on(async move {
                    for _ in 0..3 {
                        said.borrow_mut().push("first".into());
                        tokio::task::yield_now().await;
                    }
                })
            });
            first.await?;
            let second = self.state.exclusively(async {
                self.said.borrow_mut().push("in".into());
                for _ in 0..5 {
                    tokio::task::yield_now().await;
                }
                self.said.borrow_mut().push("out".into());
                Ok(())
            });
            second.await?;
            Ok(self.said.borrow().clone())
        }

        /// Work that is held back by a section, and then awaited by who left it.
        #[call]
        async fn meet(&self, given: &()) -> spelter::Result<()> {
            self.greet(given).await?;
            let (ours, theirs) = (self.ours.clone(), self.theirs.clone());
            self.go_on(async move {
                ours.notified().await;
                theirs.notify_one();
            })?;
            let (ours, theirs) = (self.ours.clone(), self.theirs.clone());
            let state = self.state.clone();
            self.state.wait_until(async move {
                let section = async {
                    ours.notify_one();
                    for _ in 0..2 {
                        tokio::task::yield_now().await;
                    }
                    Ok(())
                };
                state.exclusively(section).await?;
                theirs.notified().await;
                Ok(())
            })
        }

        /// Works that each wait in two sections of their own.
        #[call]
        async fn sections(&self, _: &(), works: Vec<[String; 2]>) -> spelter::Result<()> {
            for [open, close] in works {
                let (state, said) = (self.state.clone(), self.said.clone());
                self.state.wait_until(async move {
                    for _ in 0..2 {
                        let section = async {
                            said.borrow_mut().push(open.clone());
                            for _ in 0..3 {
                                tokio::task::yield_now().await;
                            }
                            said.borrow_mut().push(close.clone());
                            Ok(())
                        };
                        state.exclusively(section).await?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        }

        #[call]
        async fn said(&self, _: &()) -> spelter::Result<Vec<String>> {
            Ok(self.said.borrow().clone())
        }
    }

    #[tokio::test]
    async fn what_an_object_goes_on_with_runs_beside_its_events() {
        let greeters = Objects::<Greeter>::running(());
        greeters.named("one").unwrap().greet().await.unwrap();
        let two = greeters.named("two").unwrap();
        assert_eq!(
            two.by_turns().await.unwrap(),
            ["ping", "pong", "ping", "pong", "ping", "pong"]
        );
    }

    #[tokio::test]
    async fn what_an_object_goes_on_with_ends_with_its_life() {
        let greeters = Objects::<Greeter>::running(());
        let one = || greeters.named("one").unwrap();
        for (restarts, left) in [(true, None), (false, Some(true))] {
            let asked = one();
            let mut leaving = Box::pin(asked.leave());
            assert!(spelter::futures::poll!(leaving.as_mut()).is_pending());
            if restarts {
                greeters.restart(&asked).unwrap();
            }
            assert_eq!(one().left().await.unwrap(), None);
            assert_eq!(one().left().await.unwrap(), left);
            drop(leaving);
            greeters.restart(&one()).unwrap();
        }
    }

    #[tokio::test]
    async fn a_section_holds_back_what_began_before_it_and_not_its_own() {
        let greeters = Objects::<Greeter>::running(());
        let one = greeters.named("one").unwrap();
        let in_order = ["before", "in", "begun inside", "out"];
        assert_eq!(one.alone().await.unwrap(), in_order);
        assert_eq!(one.said().await.unwrap()[4..], ["held back", "added"]);
    }

    #[tokio::test]
    async fn what_began_in_one_section_is_held_back_in_the_next() {
        let greeters = Objects::<Greeter>::running(());
        let one = greeters.named("one").unwrap();
        assert_eq!(one.one_and_another().await.unwrap(), ["in", "out"]);
        assert_eq!(one.said().await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn what_a_section_held_back_goes_on_once_it_is_left() {
        let greeters = Objects::<Greeter>::running(());
        greeters.named("one").unwrap().meet().await.unwrap();
    }

    #[tokio::test]
    async fn work_that_goes_on_can_wait_in_a_section_of_its_own() {
        let greeters = Objects::<Greeter>::running(());
        let works = [["(", ")"], ["[", "]"]].map(|work| work.map(str::to_owned));
        for (count, hangs_up) in [(1, false), (2, false), (2, true)] {
            let one = greeters.unique().unwrap();
            one.greet().await.unwrap();
            let mut asked = Box::pin(one.sections(works[..count].to_vec()));
            match hangs_up {
                true => assert!(spelter::futures::poll!(asked.as_mut()).is_pending()),
                false => asked.as_mut().await.unwrap(),
            }
            drop(asked);
            one.said().await.unwrap();
            let said = one.said().await.unwrap().concat();
            assert_eq!(said.len(), count * 4, "{said}");
            let left = said.replace("()", "").replace("[]", "");
            assert_eq!(left, "", "{said}");
        }
    }

    #[tokio::test]
    async fn an_object_that_cannot_keep_its_way_back_stays_as_it_is() {
        let ledgers = ledgers();
        let one = ledgers.named("one").unwrap();
        let empty = one.mark().await.unwrap();
        one.add(1).await.unwrap();
        let failed = one.back_badly(empty.clone(), false).await.unwrap_err();
        assert_eq!(failed.to_string(), "nowhere to keep it");
        let inside = one.back_badly(empty, true).await.unwrap_err();
        assert_eq!(
            inside.to_string(),
            "the object would forget its way back, which it keeps in itself: store it outside, such as in KV"
        );
        let unknown = one.back(Bookmark::new("0")).await.unwrap_err();
        assert_eq!(
            unknown.to_string(),
            "0 is no bookmark of this object: State::bookmark gives one"
        );
        assert_eq!(one.add(2).await.unwrap(), 2);
        ledgers.restart(&one).unwrap();
        assert_eq!(one.all().await.unwrap(), (vec![1, 2], Some(2), true));
    }

    #[tokio::test]
    async fn a_restart_ends_every_event_with_its_reason() {
        let ledgers = ledgers();
        let one = || ledgers.named("one").unwrap();
        one().add(1).await.unwrap();
        let (waiting, asking) = (one(), one());
        let (waited, asked) = join(waiting.wait(), asking.restart()).await;
        let says = "an object of the class Ledger restarted: a new plan";
        assert_eq!(asked.unwrap_err().to_string(), says);
        assert_eq!(waited.unwrap_err().to_string(), says);
        assert_eq!(one().all().await.unwrap(), (vec![1], Some(1), true));
        assert_eq!(one().add(2).await.unwrap(), 1);
        assert_eq!(
            one().itself().await.unwrap_err().to_string(),
            "an object of the class Ledger calls itself in State::exclusively, and would wait for itself until Cloudflare resets it"
        );
    }
}
