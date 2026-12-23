use std::time::Duration;

use serde::{Deserialize, Serialize};
use spelter::prelude::*;
use spelter_cloudflare::browser::{self, Page, Screenshot};
use spelter_cloudflare::durable::{self, Alarm, Close, Message, Objects, On, Socket, State};
use spelter_cloudflare::flags;
use spelter_cloudflare::images::{self, Draw, Format, Image, Output, Resize, Turn};
use spelter_cloudflare::loader::{self, Code};
use spelter_cloudflare::media;
use spelter_cloudflare::private;
use spelter_cloudflare::worker::{Method, Request, Response, Service, StatusCode, Worker};
use spelter_cloudflare::{d1, kv, queues, r2, tail};

mod errands;
mod shelf;
mod turns;
pub use errands::{CRONS, Errands, ErrandsCalls};
pub use shelf::{BOOKS, Flawed, FlawedCalls, Shelf, ShelfCalls};
pub use turns::{Turns, TurnsCalls, take_turns};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Letter {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub body: String,
}

pub const MESSAGE_LIMIT: usize = 128_000;
pub const IN_MEMORY_LIMIT: usize = MESSAGE_LIMIT - 100;
pub const BATCH_LIMIT: usize = 256_000;
pub const LETTER_ENVELOPE: usize = r#"{"body":""}"#.len();

spelter::declare! {
    pub Store: kv::Namespace = kv::Namespace::new("Store");
    pub Files: r2::Bucket = r2::Bucket::new("Files");
    pub Rows: d1::Database = d1::Database::new("Rows");
    pub Letters: queues::Queue<Letter> = queues::Queue::new("Letters");
    pub Echo: Worker<()> = Worker::new("Echo").handler(echo)
        .hosts::<Fault>().hosts::<Shelf>().hosts::<Flawed>()
        .hosts::<Room>()
        .hosts::<Bare>()
        .hosts::<Errands>()
        .tailed_by::<Watch>();
    pub Heard: kv::Namespace = kv::Namespace::new("Heard");
    pub Flags: flags::App = flags::App::new("Flags");
    pub NewCheckout: flags::Flag<bool, Flags> = |cx: &Scope| flags::Flag::new(cx, "NewCheckout", true);
    pub Limit: flags::Flag<f64, Flags> = |cx: &Scope| flags::Flag::new(cx, "Limit", 2.5).variant("high", 100.0);
    pub Colours: flags::Flag<Vec<String>, Flags> = |cx: &Scope| flags::Flag::new(cx, "Colours", vec!["blue=1".to_owned()]);
    pub Wiki: private::Service = private::Service::http("Wiki", "127.0.0.1", "none").port(47391);
    pub Watch: Worker<WatchDeps> = Worker::new("Watch").handler(watch);
    pub Calls: Worker<CallsDeps> = Worker::new("Calls")
        .handler(calls)
        .handler(receive)
        .batch_size(10)
        .max_retries(1)
        .max_concurrency(1)
        .hosts::<Turns>()
        .public();
}

pub struct Fault(State);

#[durable::object]
impl durable::Object for Fault {
    const CLASS: &'static str = "Fault";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Fault(state))
    }

    async fn alarm(&self, _: &(), _: Alarm) -> Result<()> {
        Ok(())
    }

    async fn fetch(&self, _: &(), _: Request) -> Result<Response> {
        panic!("the fetch of Fault panics on purpose")
    }

    #[call]
    pub async fn fail(&self, _: &()) -> Result<()> {
        panic!("the call fail of Fault panics on purpose")
    }

    #[call]
    pub async fn wake(&self, _: &()) -> Result<()> {
        self.0.set_alarm_in(Duration::from_millis(10))
    }

    #[call]
    pub async fn alive(&self, _: &()) -> Result<String> {
        Ok("alive".into())
    }
}

/// Tells everyone in it what each says, and who left.
pub struct Room {
    state: State,
    heard: std::cell::Cell<u32>,
}

#[derive(Deserialize)]
struct Count {
    n: u32,
}

impl Room {
    fn tell(&self, line: &str) -> Result<()> {
        let sockets = self.state.sockets()?;
        sockets.iter().try_for_each(|socket| socket.send(line))
    }

    fn starts(&self) -> Result<u32> {
        let starts = "SELECT COUNT(*) AS n FROM starts";
        let count: Option<Count> = self.state.sql().first(starts, &[])?;
        Ok(count.map_or(0, |count| count.n))
    }
}

fn name(socket: &Socket) -> Result<String> {
    Ok(socket.attached()?.unwrap_or_default())
}

fn last(request: &Request) -> &str {
    request.path().rsplit('/').next().unwrap_or_default()
}

impl durable::Object for Room {
    const CLASS: &'static str = "Room";
    const SCHEMA: &'static [&'static str] = &["CREATE TABLE starts (at INTEGER)"];
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        state.sql().execute("INSERT INTO starts VALUES (1)", &[])?;
        state.auto_reply("ping", "pong")?;
        let heard = std::cell::Cell::new(0);
        Ok(Room { state, heard })
    }

    async fn fetch(&self, _: &(), request: Request) -> Result<Response> {
        if !request.wants_websocket() {
            let (here, starts) = (self.state.sockets()?.len(), self.starts()?);
            let closes: Option<u32> = self.state.kv().get("closes")?;
            let closes = closes.unwrap_or_default();
            let said = format!("{here} here, starts {starts}, closes {closes}");
            return Ok(Response::ok(said));
        }
        let name = last(&request);
        let (socket, response) = self.state.accept(&[name, "all"])?;
        socket.attach(&name)?;
        Ok(response)
    }

    async fn websocket_message(&self, _: &(), socket: Socket, message: Message) -> Result<()> {
        self.heard.set(self.heard.get() + 1);
        let name = name(&socket)?;
        match message {
            Message::Binary(mut bytes) => {
                bytes.reverse();
                socket.send_bytes(bytes)
            }
            Message::String(text) if text == "leave" => socket.close(&Close::new(4002, "bye")?),
            Message::String(text) if text == "too many tags" => {
                let tags: Vec<String> = (0..11).map(|tag| tag.to_string()).collect();
                let tags: Vec<&str> = tags.iter().map(String::as_str).collect();
                let refused = self.state.accept(&tags).err();
                socket.send(refused.map(|error| error.to_string()).unwrap_or_default())
            }
            Message::String(text) if text == "a long tag" => {
                let refused = self.state.accept(&[&"t".repeat(257)]).err();
                let said = refused.map(|error| error.to_string()).unwrap_or_default();
                socket.send(said.replace(&"t".repeat(257), "t…"))
            }
            Message::String(text) if text == "a large attachment" => {
                let refused = socket.attach(&"a".repeat(20_000)).err();
                let said = refused.map(|error| error.to_string()).unwrap_or_default();
                socket.send(said.split("'attachment' was").next().unwrap_or_default())
            }
            Message::String(text) if text == "leave loudly" => {
                socket.close(&Close::new(4002, "bye")?)?;
                let refused = socket.send("too late").err();
                self.tell(&refused.map(|error| error.to_string()).unwrap_or_default())
            }
            Message::String(text) if text == "restart" => self.state.restart("asked to").await?,
            Message::String(text) if text == "tags" => {
                let mut tags = self.state.tags(&socket)?;
                tags.sort_unstable();
                let mine = self.state.sockets_tagged(&name)?.len();
                socket.send(format!("{tags:?}, {mine} with mine"))
            }
            Message::String(text) => {
                let (heard, starts) = (self.heard.get(), self.starts()?);
                self.tell(&format!("{name}: {text} (heard {heard}, starts {starts})"))
            }
        }
    }

    async fn websocket_close(&self, _: &(), socket: Socket, close: Close) -> Result<()> {
        let closes: Option<u32> = self.state.kv().get("closes")?;
        self.state.kv().put("closes", &(closes.unwrap_or(0) + 1))?;
        self.tell(&format!("{} left: {close}", name(&socket)?))
    }
}

/// Accepts sockets and has no handler for what comes over them.
pub struct Bare(State);

impl durable::Object for Bare {
    const CLASS: &'static str = "Bare";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Bare(state))
    }

    async fn fetch(&self, _: &(), _: Request) -> Result<Response> {
        let (_, response) = self.0.accept(&[])?;
        Ok(response)
    }
}

pub struct Names(pub String);

impl spelter::Bindings<Worker> for Names {
    const CONTRACT: spelter::BindingContract = spelter::BindingContract::Label("names");
    type Wiring = String;

    fn grant(_: &Scope) -> Result<spelter::Grant<Worker, String>> {
        let mut grant = spelter::Grant::new("Names", String::new());
        for name in ["$KV", "東京"] {
            grant = grant.allow(spelter_cloudflare::Allow::Binding(
                spelter_cloudflare::Allowed {
                    name: name.into(),
                    binding: spelter_cloudflare::Binding::PlainText { text: name.into() },
                },
            ));
        }
        Ok(grant)
    }

    async fn connect(_: String, env: &spelter_cloudflare::worker::Env) -> Result<Self> {
        Ok(Self(format!("{} {}", env.var("$KV")?, env.var("東京")?)))
    }
}

pub struct TestToken1;

impl spelter::SecretSource for TestToken1 {
    const NAME: &'static str = "TEST_TOKEN_1";

    fn read() -> Result<spelter::Secret<String>> {
        Ok(spelter::Secret::new("local-test-value".into()))
    }
}

#[derive(Bindings)]
pub struct WatchDeps {
    heard: kv::Store<Heard>,
}

#[derive(Bindings)]
pub struct CallsDeps {
    pub heard: kv::Store<Heard>,
    pub browser: browser::Run,
    pub names: Names,
    pub token: SecretValue<TestToken1>,
    pub store: kv::Store<Store>,
    pub files: r2::Objects<Files>,
    pub rows: d1::Sql<Rows>,
    pub letters: queues::Send<Letters>,
    pub echo: Service<Echo>,
    pub faults: Objects<Fault, On<Echo>>,
    pub shelves: Objects<Shelf, On<Echo>>,
    pub flawed: Objects<Flawed, On<Echo>>,
    pub rooms: Objects<Room, On<Echo>>,
    pub bares: Objects<Bare, On<Echo>>,
    pub turns: Objects<Turns>,
    pub errands: Objects<Errands, On<Echo>>,
    pub images: images::Edit,
    pub loader: loader::Load,
    pub media: media::Convert,
    pub wiki: private::Client<Wiki>,
    pub checkout: flags::Read<NewCheckout>,
    pub limit: flags::Read<Limit>,
    pub colours: flags::Read<Colours>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "answer", content = "value", rename_all = "snake_case")]
pub enum Answer {
    Done,
    Count(u64),
    Text(String),
    Bytes(Vec<u8>),
    Keys(Vec<String>),
    Json(serde_json::Value),
    Missing,
    Refused { kind: String, message: String },
}

impl Answer {
    fn of<T>(result: Result<T>, ok: impl FnOnce(T) -> Answer) -> Answer {
        match result {
            Ok(value) => ok(value),
            Err(error) => Answer::Refused {
                kind: format!("{:?}", error.kind()),
                message: error.to_string(),
            },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Param {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
    Bool(bool),
}

impl From<&Param> for d1::Value {
    fn from(param: &Param) -> Self {
        match param {
            Param::Null => d1::Value::Null,
            Param::Integer(n) => (*n).into(),
            Param::Real(n) => (*n).into(),
            Param::Text(text) => text.as_str().into(),
            Param::Blob(bytes) => bytes.clone().into(),
            Param::Bool(value) => (*value).into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum Read {
    Json,
    Columns,
    Boolean,
    Optional,
    Blob,
    Unsigned,
    Integer,
    Real,
    Text,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Call {
    KvPut(String, String),
    KvPutSized(String, usize),
    KvPutBytes(String, Vec<u8>),
    KvGet(String),
    KvGetBytesLen(String),
    KvGetBytes(String),
    KvDelete(String),
    KvList(String),
    R2Put(String, String),
    R2PutBytes(String, Vec<u8>),
    R2Get(String),
    R2GetText(String),
    R2Delete(String),
    R2List(String),
    QueueSend(usize),
    QueueDecisions,
    NamesRead,
    BindingRefusal,
    QueueSendText(String),
    QueueSendBatch(usize, usize),
    D1Execute(String, Vec<Param>),
    D1Query(String, Vec<Param>, Read),
    D1First(String, Vec<Param>, Read),
    Fetch(String, String, String),
}

use Call::*;

fn s(text: &str) -> String {
    text.to_owned()
}

pub fn the_calls() -> Vec<Call> {
    let long = |n: usize| "k".repeat(n);
    let sql = |text: &str, params: Vec<Param>| D1Execute(s(text), params);
    let query = |text: &str, params: Vec<Param>, read| D1Query(s(text), params, read);
    let body_for_json = |bytes: usize| bytes - LETTER_ENVELOPE;
    let mut calls = vec![
        KvPut(s("note"), s("bread")),
        KvGet(s("note")),
        KvGet(s("missing")),
        KvPut(s(""), s("x")),
        KvGet(s("")),
        KvPut(s("."), s("x")),
        KvPut(s(".."), s("x")),
        KvGet(s(".")),
        KvGetBytesLen(s("..")),
        KvDelete(s("")),
        KvDelete(s(".")),
        KvDelete(s("..")),
        KvPut(s("./a"), s("x")),
        KvPut(long(512), s("longest")),
        KvGet(long(512)),
        KvPut(long(513), s("x")),
        KvGet(long(513)),
        KvDelete(long(513)),
        KvPut("é".repeat(256), s("512 bytes")),
        KvPut("é".repeat(257), s("514 bytes")),
        KvGet("é".repeat(256)),
        KvGetBytesLen("é".repeat(257)),
        KvDelete("é".repeat(257)),
        KvList("é".repeat(256)),
        KvList("é".repeat(257)),
        KvList(long(513)),
        KvList(s(".")),
        KvPutSized(s("largest"), 25 * 1024 * 1024),
        KvGetBytesLen(s("largest")),
        KvPutSized(s("too-large"), 25 * 1024 * 1024 + 1),
        KvPutBytes(s("binary"), vec![0xff, 0xfe]),
        KvGet(s("binary")),
        KvGetBytes(s("binary")),
        KvGetBytesLen(s("binary")),
        KvPut(s("empty"), s("")),
        KvGet(s("empty")),
        KvPut(s("a/1"), s("one")),
        KvPut(s("a/2"), s("two")),
        KvPut(s("ab"), s("beside")),
        KvPut(s("B"), s("upper")),
        KvPut(s("~"), s("tilde")),
        KvList(s("a/")),
        KvList(s("a")),
        KvList(s("")),
        KvDelete(s("note")),
        KvGet(s("note")),
        KvDelete(s("ghost")),
        KvDelete("é".repeat(256)),
        KvGet("é".repeat(256)),
    ];
    let keys = || (0..1003).rev().map(|i| format!("page/{i:04}"));
    calls.extend(keys().map(|key| KvPut(key, s("k"))));
    calls.extend([
        KvPut(s("page0"), s("outside")),
        KvList(s("page/")),
        KvDelete(s("page/0999")),
        KvList(s("page/")),
        R2Put(s("note"), s("bread")),
        R2Get(s("note")),
        R2GetText(s("note")),
        R2Get(s("missing")),
        R2Put(s(""), s("x")),
        R2Get(s("")),
        R2Put(long(1024), s("longest")),
        R2Get(long(1024)),
        R2Put(long(1025), s("x")),
        R2Get(long(1025)),
        R2Delete(long(1025)),
        R2Delete(s("")),
        R2Get(s("")),
        R2Put(s("."), s("dot")),
        R2GetText(s(".")),
        R2Delete(s(".")),
        R2Put(s(".."), s("parent")),
        R2Get(s("..")),
        R2Delete(s("..")),
        R2Put("é".repeat(512), s("1024 bytes")),
        R2Get("é".repeat(512)),
        R2Put("é".repeat(513), s("1026 bytes")),
        R2GetText("é".repeat(513)),
        R2Delete("é".repeat(513)),
        R2List(long(1025)),
        R2Delete("é".repeat(512)),
        R2Get("é".repeat(512)),
        R2Put(s("empty"), s("")),
        R2Get(s("empty")),
        R2PutBytes(s("binary"), vec![0xff]),
        R2GetText(s("binary")),
        R2Get(s("binary")),
        R2Put(s("a/1"), s("one")),
        R2Put(s("ab"), s("beside")),
        R2List(s("a/")),
        R2List(s("a")),
        R2Delete(s("note")),
        R2Get(s("note")),
        R2Delete(s("ghost")),
    ]);
    calls.extend(keys().map(|key| R2Put(key, s("r"))));
    calls.extend([
        R2Put(s("page0"), s("outside")),
        R2List(s("page/")),
        R2Delete(s("page/0999")),
        R2List(s("page/")),
        R2List(s("")),
        sql("CREATE TABLE deliveries (batch TEXT)", vec![]),
        QueueDecisions,
        QueueSendText(String::new()),
        QueueSendText("é".repeat(MESSAGE_LIMIT / "é".len())),
        QueueSend(body_for_json(IN_MEMORY_LIMIT)),
        QueueSend(body_for_json(IN_MEMORY_LIMIT) + 1),
        NamesRead,
        BindingRefusal,
        QueueSend(10),
        QueueSendText(s("a\u{1}b \"quoted\" é \u{10000}")),
        QueueSend(body_for_json(MESSAGE_LIMIT) - 1),
        QueueSend(body_for_json(MESSAGE_LIMIT)),
        QueueSend(body_for_json(MESSAGE_LIMIT) + 1),
        QueueSend(200_000),
        QueueSendBatch(0, 0),
        QueueSendBatch(2, 10),
        QueueSendBatch(99, 10),
        QueueSendBatch(100, 10),
        QueueSendBatch(101, 10),
        QueueSendBatch(3, 100_000),
        QueueSendBatch(4, body_for_json(BATCH_LIMIT / 4) - 1),
        QueueSendBatch(4, body_for_json(BATCH_LIMIT / 4)),
        QueueSendBatch(4, body_for_json(BATCH_LIMIT / 4) + 1),
        QueueSendBatch(1, body_for_json(MESSAGE_LIMIT) - 1),
        QueueSendBatch(1, body_for_json(MESSAGE_LIMIT)),
        QueueSendBatch(1, body_for_json(MESSAGE_LIMIT) + 1),
        sql(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, n, r REAL, s TEXT, b BLOB)",
            vec![],
        ),
        sql(
            "INSERT INTO t (id, n, r, s, b) VALUES (?1, ?2, ?3, ?4, ?5)",
            vec![
                Param::Integer(1),
                Param::Integer(5),
                Param::Real(1.5),
                Param::Text(s("é")),
                Param::Blob(vec![0, 255]),
            ],
        ),
        query("SELECT * FROM t", vec![], Read::Json),
        query(
            "SELECT n AS v, typeof(n) AS t FROM t WHERE id = 1",
            vec![],
            Read::Json,
        ),
        query(
            "SELECT ?1 AS v, typeof(?1) AS t",
            vec![Param::Integer(5)],
            Read::Json,
        ),
        query(
            "SELECT ?1 AS v, typeof(?1) AS t",
            vec![Param::Bool(true)],
            Read::Json,
        ),
        query(
            "SELECT ?1 AS v, typeof(?1) AS t",
            vec![Param::Null],
            Read::Json,
        ),
        query(
            "SELECT ?1 AS v",
            vec![Param::Integer(9_007_199_254_740_993)],
            Read::Json,
        ),
        query("SELECT ?1 AS v", vec![Param::Bool(false)], Read::Integer),
        query("SELECT ?1 AS v", vec![Param::Bool(true)], Read::Integer),
        query("SELECT FALSE AS v", vec![], Read::Boolean),
        query("SELECT TRUE AS v", vec![], Read::Boolean),
        query("SELECT NULL AS v", vec![], Read::Optional),
        query("SELECT -42 AS v", vec![], Read::Optional),
        query("SELECT -42 AS v", vec![], Read::Unsigned),
        query("SELECT ?1 AS v", vec![Param::Integer(-42)], Read::Integer),
        query("SELECT ?1 AS v", vec![Param::Real(-2.75)], Read::Real),
        query("SELECT ?1 AS v", vec![Param::Text(s("42"))], Read::Integer),
        query("SELECT '2.5' AS v", vec![], Read::Real),
        query("SELECT ?1 AS v", vec![Param::Blob(vec![255,0,1])], Read::Blob),
        query("SELECT ?1 AS v", vec![Param::Blob(vec![])], Read::Blob),
        query("SELECT x'00ff' AS v", vec![], Read::Blob),
        query("SELECT 9007199254740991 AS v", vec![], Read::Integer),
        query("SELECT 9007199254740992 AS v", vec![], Read::Integer),
        query("SELECT -9007199254740993 AS v", vec![], Read::Integer),
        query("SELECT -9007199254740993 AS v", vec![], Read::Real),
        query("SELECT 1 AS v, 2 AS v", vec![], Read::Json),
        query("SELECT 4 AS z, 2 AS a, 1 AS z, 9 AS m", vec![], Read::Columns),
        query("SELECT 1 AS z, 2 AS '5', 3 AS '2', 4 AS a", vec![], Read::Columns),
        query("SELECT 1 AS v WHERE 0", vec![], Read::Json),
        D1First(s("SELECT 2 AS v UNION ALL SELECT 1"), vec![], Read::Integer),
        query("INSERT INTO t(id) VALUES (10),(11) RETURNING id", vec![], Read::Json),
        query("UPDATE t SET n = -7 WHERE id = 10 RETURNING n AS v", vec![], Read::Integer),
        query("DELETE FROM t WHERE id >= 10 RETURNING id", vec![], Read::Json),
        query("SELECT 9007199254740993 AS v", vec![], Read::Json),
        query("SELECT 9007199254740993 AS v", vec![], Read::Integer),
        query("SELECT 1.0 AS v", vec![], Read::Integer),
        query("SELECT 1.5 AS v", vec![], Read::Integer),
        query("SELECT 5 AS v", vec![], Read::Real),
        query("SELECT x'00ff' AS v", vec![], Read::Json),
        query("SELECT 'é' AS v", vec![], Read::Text),
        query("SELECT 5 AS v", vec![], Read::Text),
        D1First(s("SELECT 1 AS v WHERE 0"), vec![], Read::Integer),
        D1First(s("SELECT 7 AS v"), vec![], Read::Integer),
        sql("INSERT INTO t (id) VALUES (2), (3)", vec![]),
        sql("UPDATE t SET n = 0", vec![]),
        sql("CREATE TABLE a (x); CREATE TABLE b (y)", vec![]),
        query(
            "SELECT name AS v FROM sqlite_master WHERE type = 'table' AND name IN ('a', 'b') ORDER BY name",
            vec![],
            Read::Json,
        ),
        sql(
            "INSERT INTO a VALUES (1); INSERT INTO a VALUES (2), (3)",
            vec![],
        ),
        sql(
            "INSERT INTO a VALUES (?1); INSERT INTO a VALUES (?1)",
            vec![Param::Integer(9)],
        ),
        query("SELECT 1 AS v; SELECT 2 AS v", vec![], Read::Json),
        query("SELECT count(*) AS v FROM a", vec![], Read::Json),
        sql(
            "INSERT INTO a VALUES (7); INSERT INTO nope VALUES (1)",
            vec![],
        ),
        query("SELECT count(*) AS v FROM a", vec![], Read::Json),
        sql(
            "INSERT INTO a VALUES (8); INSERT INTO t (id) VALUES (1)",
            vec![],
        ),
        query("SELECT count(*) AS v FROM a", vec![], Read::Json),
        sql("CREATE TABLE c (x); INSERT INTO c VALUES (1), (2)", vec![]),
        sql(
            "INSERT INTO c VALUES (3); INSERT INTO c VALUES (?1)",
            vec![Param::Integer(4)],
        ),
        query("SELECT sum(x) AS v FROM c", vec![], Read::Json),
        sql("SELECT 1", vec![Param::Integer(1)]),
        sql("INSERT INTO t (id) VALUES (?1)", vec![Param::Integer(1)]),
        sql("SELEC 1", vec![]),
        sql("   SELEC 2", vec![]),
        sql("SELECT 1;    SELECT missing", vec![]),
        query("SELECT nope FROM t", vec![], Read::Json),
        sql("INSERT INTO t (id) VALUES (?1)", vec![]),
        sql("CREATE TABLE u (n INTEGER UNIQUE NOT NULL CHECK(n > 0))", vec![]),
        sql("INSERT INTO u VALUES (NULL)", vec![]),
        sql("INSERT INTO u VALUES (0)", vec![]),
        sql("INSERT INTO u VALUES (1),(1)", vec![]),
        sql("INSERT INTO t(id) VALUES ('x')", vec![]),
        sql("INSERT INTO u VALUES (0); INSERT INTO u VALUES (2); INSERT INTO u VALUES (3)", vec![]),
        query("SELECT * FROM u", vec![], Read::Json),
        sql("INSERT INTO u VALUES (4); INSERT INTO u VALUES (0); INSERT INTO u VALUES (5)", vec![]),
        query("SELECT * FROM u", vec![], Read::Json),
        sql("INSERT INTO u VALUES (6); INSERT INTO u VALUES (7); INSERT INTO u VALUES (0)", vec![]),
        query("SELECT * FROM u", vec![], Read::Json),
        sql("INSERT INTO u VALUES (8); SELEC 9; INSERT INTO u VALUES (10)", vec![]),
        sql("INSERT INTO u VALUES (?1); INSERT INTO u VALUES (11)", vec![Param::Integer(0)]),
        sql("INSERT INTO u VALUES (?1); INSERT INTO nope VALUES (1)", vec![Param::Integer(12)]),
        query("SELECT * FROM u", vec![], Read::Json),
        query("SELECT 1 AS z, 2 AS '05'", vec![], Read::Columns),
        query("SELECT 1 AS z, 2 AS '4294967295', 3 AS '4294967294'", vec![], Read::Columns),
        query("SELECT 'a ' AS v", vec![], Read::Text),
        sql("SELECT ?100", vec![Param::Null; 100]),
        sql("SELECT ?101", vec![Param::Null; 101]),
        sql(&format!("SELECT {}1", " ".repeat(99_992)), vec![]),
        sql(&format!("SELECT {}", vec!["1"; 100].join(",")), vec![]),
        sql(&format!("SELECT {}1", " ".repeat(99_993)), vec![]),
        sql("CREATE TABLE wide (x,y)", vec![]),
        sql("INSERT INTO wide VALUES(zeroblob(1000000),zeroblob(1000000))", vec![]),
        sql(&format!("SELECT {}", vec!["1"; 101].join(",")), vec![]),
        sql(&format!("CREATE TABLE many ({})", (0..101).map(|i| format!("c{i}")).collect::<Vec<_>>().join(",")), vec![]),
        Fetch(s("GET"), s("/hello?x=1"), s("")),
        Fetch(s("POST"), s("/echo"), s("a body")),
        Fetch(s("GET"), s("https://elsewhere.example/full"), s("")),
        Fetch(s("GET"), s("/status"), s("")),
        Fetch(s("PUT"), s("/created"), s("milk")),
        Fetch(s("PATCH"), s("/echo?x=1&x=2"), s("a\0é")),
        Fetch(s("POST"), s("/binary"), s("")),
        Fetch(s("DELETE"), s("/gone"), s("")),
        Fetch(s("OPTIONS"), s("/echo"), s("")),
        Fetch(s("HEAD"), s("/echo"), s("")),
        Fetch(s("HEAD"), s("/echo"), s("x")),
        Fetch(s("GET"), s("/echo"), s("unexpected")),
        Fetch(s("GET"), s("/fail"), s("")),
    ]);
    calls
}

async fn perform(deps: &CallsDeps, call: &Call) -> Answer {
    let done = |()| Answer::Done;
    let text = |value: Option<String>| value.map_or(Answer::Missing, Answer::Text);
    let bytes = |value: Option<Vec<u8>>| value.map_or(Answer::Missing, Answer::Bytes);
    let x = |n: usize| "x".repeat(n);
    match call {
        KvPut(key, value) => Answer::of(deps.store.put(key, value).await, done),
        KvPutSized(key, size) => Answer::of(deps.store.put(key, x(*size)).await, done),
        KvPutBytes(key, value) => Answer::of(deps.store.put(key, value).await, done),
        KvGet(key) => Answer::of(deps.store.get(key).await, text),
        KvGetBytes(key) => Answer::of(deps.store.get_bytes(key).await, bytes),
        KvGetBytesLen(key) => Answer::of(deps.store.get_bytes(key).await, |value| {
            value.map_or(Answer::Missing, |value| Answer::Count(value.len() as u64))
        }),
        KvDelete(key) => Answer::of(deps.store.delete(key).await, done),
        KvList(prefix) => Answer::of(deps.store.list(prefix).await, Answer::Keys),
        R2Put(key, value) => Answer::of(deps.files.put(key, value.as_bytes()).await, done),
        R2PutBytes(key, value) => Answer::of(deps.files.put(key, value.clone()).await, done),
        R2Get(key) => Answer::of(deps.files.get(key).await, bytes),
        R2GetText(key) => Answer::of(deps.files.get_text(key).await, text),
        R2Delete(key) => Answer::of(deps.files.delete(key).await, done),
        R2List(prefix) => Answer::of(deps.files.list(prefix).await, Answer::Keys),
        NamesRead => Answer::Text(format!(
            "{} secret matches: {}",
            deps.names.0,
            deps.token.expose() == "local-test-value"
        )),
        BindingRefusal => {
            #[cfg(target_arch = "wasm32")]
            let error = {
                use spelter_cloudflare::worker::js_sys::{Error, Reflect};
                let error = Error::new("write failed\n    at internal.js:1");
                Reflect::set(
                    &error,
                    &"cause".into(),
                    &Error::new("quota reached\n    at private.js:2"),
                )
                .unwrap();
                Reflect::set(&error, &"code".into(), &42.into()).unwrap();
                spelter::Error::msg(spelter_cloudflare::binding_error(&error))
            };
            #[cfg(not(target_arch = "wasm32"))]
            let error = spelter::Error::msg("write failed: quota reached: 42");
            Answer::of(Err(error), done)
        }
        QueueDecisions => Answer::of(
            deps.letters
                .send_batch(
                    ["ok", "fail", "ack", "retry", "ack then fail"]
                        .map(|body| Letter { body: s(body) }),
                )
                .await,
            done,
        ),
        QueueSend(size) => Answer::of(deps.letters.send(&Letter { body: x(*size) }).await, done),
        QueueSendText(body) => Answer::of(
            deps.letters.send(&Letter { body: body.clone() }).await,
            done,
        ),
        QueueSendBatch(count, size) => Answer::of(
            deps.letters
                .send_batch((0..*count).map(|_| Letter { body: x(*size) }))
                .await,
            done,
        ),
        D1Execute(sql, params) => {
            let sql = d1::Statement::unchecked(sql);
            let params: Vec<d1::Value> = params.iter().map(Into::into).collect();
            Answer::of(deps.rows.execute(sql, &params).await, Answer::Count)
        }
        D1Query(sql, params, read) => {
            let sql = d1::Statement::unchecked(sql);
            let params: Vec<d1::Value> = params.iter().map(Into::into).collect();
            let rows = &deps.rows;
            match read {
                Read::Json => Answer::of(
                    rows.query::<serde_json::Value>(sql, &params).await,
                    |rows| Answer::Json(rows.into()),
                ),
                Read::Columns => Answer::of(rows.query::<Columns>(sql, &params).await, |rows| {
                    Answer::Json(
                        rows.into_iter()
                            .map(|row| serde_json::Value::from(row.0))
                            .collect(),
                    )
                }),
                Read::Integer => column::<i64>(rows, sql, &params).await,
                Read::Unsigned => column::<u64>(rows, sql, &params).await,
                Read::Optional => column::<Option<i64>>(rows, sql, &params).await,
                Read::Boolean => column::<bool>(rows, sql, &params).await,
                Read::Blob => column::<Vec<u8>>(rows, sql, &params).await,
                Read::Real => column::<f64>(rows, sql, &params).await,
                Read::Text => column::<String>(rows, sql, &params).await,
            }
        }
        D1First(sql, params, read) => {
            let sql = d1::Statement::unchecked(sql);
            let params: Vec<d1::Value> = params.iter().map(Into::into).collect();
            match read {
                Read::Integer => {
                    Answer::of(deps.rows.first::<One<i64>>(sql, &params).await, |row| {
                        row.map_or(Answer::Missing, |row| Answer::Json(row.v.into()))
                    })
                }
                _ => Answer::of(
                    deps.rows.first::<serde_json::Value>(sql, &params).await,
                    |row| row.map_or(Answer::Missing, Answer::Json),
                ),
            }
        }
        Fetch(method, uri, body) => {
            let method = Method::from_bytes(method.as_bytes()).unwrap_or(Method::GET);
            let mut request = Request::new(method, uri, body.clone());
            request
                .headers_mut()
                .insert("x-probe", "a,b".parse().unwrap());
            match deps.echo.fetch(request).await {
                Ok(response) => {
                    let status = response.status().as_u16();
                    let content_type = response
                        .headers()
                        .get("content-type")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    let header = response
                        .headers()
                        .get("x-reply")
                        .map(|v| v.as_bytes().to_vec());
                    let body = response.into_inner().into_body().bytes().await;
                    Answer::of(body, |body| {
                        Answer::Json(serde_json::json!({
                            "status": status,
                            "content_type": content_type,
                            "header": header,
                            "body": body.as_ref(),
                        }))
                    })
                }
                Err(error) => Answer::of(Err::<(), _>(error), done),
            }
        }
    }
}

#[derive(Deserialize)]
struct One<T> {
    v: T,
}

async fn column<T: serde::de::DeserializeOwned + Serialize>(
    rows: &d1::Sql<Rows>,
    sql: d1::Statement,
    params: &[d1::Value],
) -> Answer {
    Answer::of(rows.query::<One<T>>(sql, params).await, |rows| {
        Answer::Json(
            rows.into_iter()
                .map(|row| serde_json::json!(row.v))
                .collect(),
        )
    })
}

struct Columns(Vec<String>);

impl<'de> Deserialize<'de> for Columns {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Names;
        impl<'de> serde::de::Visitor<'de> for Names {
            type Value = Columns;

            fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
                out.write_str("a row")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Columns, A::Error> {
                let mut names = Vec::new();
                while let Some((name, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                    names.push(name);
                }
                Ok(Columns(names))
            }
        }
        deserializer.deserialize_map(Names)
    }
}

pub async fn run(deps: &CallsDeps, calls: &[Call]) -> Vec<(String, Answer)> {
    let mut answers = Vec::new();
    for call in calls {
        let label: String = format!("{call:?}").chars().take(100).collect();
        answers.push((label, perform(deps, call).await));
    }
    answers
}

// https://developers.cloudflare.com/kv/platform/limits/ caps operations per invocation.
pub const CHUNK: usize = 200;

const DOT: &[u8] = include_bytes!("dot.png");

async fn draw(deps: &CallsDeps) -> Result<String> {
    let dot = || Image::new(DOT);
    let photo = dot()
        .resize(Resize::to(8, 4).fit(images::Fit::Squeeze))
        .rotate(Turn::Quarter)
        .draw(dot(), Draw::at_top_left(1));
    let output = Output::new(Format::Webp).quality(80);
    let made = deps.images.render(photo, output).await?;
    let info = deps.images.info(made.bytes).await?;
    let not_one = deps.images.info("text").await.unwrap_err();
    Ok(format!(
        "{} {:?}x{:?}; {not_one}",
        info.format, info.width, info.height
    ))
}

async fn load(deps: &CallsDeps) -> Result<String> {
    let echo = "import { path } from 'path.js'; export default { fetch(r, env) { return new Response(path(r) + JSON.stringify(env)); } }";
    let path_of = "export const path = (r) => new URL(r.url).pathname;";
    let mut said = Vec::new();
    let asked = std::cell::Cell::new(0);
    for path in ["/a", "/b"] {
        let code = async || {
            asked.set(asked.get() + 1);
            (Code::new(echo).module("path.js", path_of)).give("KEY", deps.names.0.len())
        };
        let answer = deps.loader.get("echo", code, Request::get(path)).await?;
        said.push(answer.text_body().await?);
    }
    said.push(format!("asked {}", asked.get()));
    let (asked, never) = (std::cell::Cell::new(false), std::future::pending());
    let hangs = async || {
        asked.set(true);
        never.await
    };
    let mut left = Box::pin(deps.loader.get("left", hangs, Request::get("/")));
    let halfway = std::future::poll_fn(|cx| match left.as_mut().poll(cx) {
        _ if asked.get() => std::task::Poll::Ready(()),
        _ => std::task::Poll::Pending,
    });
    halfway.await;
    drop(left);
    let after = async || Ok(Code::new(echo).module("path.js", path_of));
    let after = deps.loader.get("left", after, Request::get("/")).await;
    let failed = async || Err(spelter::Error::msg("no such plugin"));
    for refused in [
        deps.loader.get("none", failed, Request::get("/")).await,
        after,
        deps.loader
            .load(
                Code::new("export default { fetch() { return fetch('https://example.com/'); } }"),
                Request::get("/"),
            )
            .await,
        deps.loader
            .load(Code::new("export default {{{"), Request::get("/"))
            .await,
    ] {
        said.push(refused.unwrap_err().to_string());
    }
    Ok(said.join("\n"))
}

async fn watch(deps: &WatchDeps, events: tail::Events) -> Result<()> {
    for run in events {
        match &run.cause {
            tail::Cause::Alarm { due } => deps.heard.put("alarm", due.to_string()).await?,
            tail::Cause::Request(request) if request.url.ends_with("/odd-logs") => {
                let key = |request: &tail::Request| request.headers["authorization"].clone();
                let mut said = format!("{}, {}", key(request), key(&request.unredacted()?));
                for value in run.logs.iter().filter_map(|log| log.values.last()) {
                    said = format!("{said}\n{}", value.as_str().unwrap_or_default());
                }
                deps.heard.put("odd-logs", &said).await?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(target_arch = "wasm32")]
fn log_oddly() -> Result<()> {
    use spelter_cloudflare::worker::js_sys::{Function, JSON, JsString, Reflect, global};
    let nested = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let odd = [
        JsString::from_char_code1(0xd83d).concat(&" is half".into()),
        JSON::parse(&nested).unwrap().into(),
        "the last".into(),
    ];
    let console = Reflect::get(&global(), &"console".into()).unwrap();
    let log = Function::from(Reflect::get(&console, &"log".into()).unwrap());
    for value in odd {
        log.call1(&console, &value).unwrap();
    }
    Ok(())
}

async fn browse(deps: &CallsDeps, own: &str) -> Result<String> {
    let page = Page::at(&own.replace("/browser", "/page")).viewport(320, 200);
    let read = deps.browser.markdown(&page).await?;
    let as_it_is = Screenshot::default();
    let picture = deps.browser.screenshot(&page, &as_it_is).await?;
    // https://www.w3.org/TR/png-3/#11IHDR
    let size = |at: usize| u32::from_be_bytes(picture[at..at + 4].try_into().unwrap());
    let kind = String::from_utf8_lossy(&picture[1..4]);
    let (width, height) = (size(16), size(20));
    Ok(format!(
        "{} {}; {kind} {width}x{height}",
        read.status, read.value
    ))
}

async fn calls(deps: &CallsDeps, request: Request) -> Result<Response> {
    let fault = || deps.faults.named("fault");
    match request.path() {
        "/panic/call" => return Ok(Response::ok(format!("{:?}", fault()?.fail().await))),
        "/panic/fetch" => {
            let fetched = fault()?.fetch(Request::get("/")).await;
            return Ok(Response::ok(format!("{:?}", fetched.map(|r| r.status()))));
        }
        path if path.starts_with("/room/") => {
            let room = path.split('/').nth(2).unwrap_or_default();
            return deps.rooms.named(room)?.fetch(request).await;
        }
        path if path.starts_with("/bare/") => {
            return deps.bares.named("bare")?.fetch(request).await;
        }
        "/panic/alive" => return Ok(Response::ok(fault()?.alive().await?)),
        "/images" => return Ok(Response::ok(draw(deps).await?)),
        "/page" => {
            let mut page = Response::ok("<link rel=icon href=data:,><h1>A page of its own</h1>");
            let html = "text/html".parse().unwrap();
            page.headers_mut().insert("content-type", html);
            return Ok(page);
        }
        "/browser" => {
            let read = browse(deps, &request.uri().to_string()).await;
            return Ok(Response::ok(read.unwrap_or_else(|error| error.to_string())));
        }
        "/odd-logs" => {
            let mut request = Request::get("/odd-logs");
            let key = "Bearer s3cret".parse().unwrap();
            request.headers_mut().insert("authorization", key);
            return deps.echo.fetch(request).await;
        }
        "/alarm" => {
            fault()?.wake().await?;
            return Ok(Response::ok("set"));
        }
        path if path.starts_with("/heard/") => {
            let heard = deps.heard.get(&path["/heard/".len()..]).await?;
            return Ok(Response::ok(heard.unwrap_or_default()));
        }
        "/loader" => return Ok(Response::ok(load(deps).await?)),
        "/flags" => {
            let who = flags::Who::new("user-42").with("country", "SE");
            let (checkout, limit) = (deps.checkout.get(&who).await?, deps.limit.get(&who).await?);
            let colours = deps.colours.get(&who).await?;
            return Ok(Response::ok(format!("{checkout} {limit} {colours:?}")));
        }
        "/errands/go" => {
            deps.errands.named("one")?.go().await?;
            return Ok(Response::ok("going"));
        }
        "/errands/crons" => {
            let one = deps.errands.named("crons")?;
            let mut all = Vec::new();
            for (cron, zone, from) in CRONS {
                all.push(one.comes(cron.to_owned(), zone.to_owned(), from).await?);
            }
            return Ok(Response::ok(all.join("\n")));
        }
        "/errands/tick" => {
            deps.errands.named("ticking")?.tick_on().await?;
            return Ok(Response::ok("ticking"));
        }
        "/errands/die" => {
            deps.errands.named("dying")?.die_once().await?;
            return Ok(Response::ok("dying"));
        }
        "/errands/wipe" => {
            deps.errands.named("wiped")?.wipe_once().await?;
            return Ok(Response::ok("wiped"));
        }
        path if path.starts_with("/errands/of/") => {
            let one = deps
                .errands
                .named(path.trim_start_matches("/errands/of/"))?;
            return Ok(Response::ok(serde_json::to_string(&one.noted().await?)?));
        }
        path if path.starts_with("/turns/") => {
            let how = path.trim_start_matches("/turns/").replace('-', " ");
            return Ok(Response::ok(take_turns(&deps.turns, &how).await?));
        }
        "/shelf/rang" => {
            let rang = deps.shelves.named("one")?.rang().await?;
            return Ok(Response::ok(format!("{rang:?}")));
        }
        "/shelf/wipe" => {
            deps.shelves.named("wiped")?.wipe().await?;
            return Ok(Response::ok("wiped"));
        }
        "/shelf/key" => {
            deps.shelves.named("keys")?.rang().await?;
            return Ok(Response::ok("asked for a key"));
        }
        "/shelf/books" => {
            let books = deps.shelves.named("wiped")?.books().await?;
            return Ok(Response::ok(format!("{books:?}")));
        }
        "/shelf/resets" => {
            let shelf = deps.shelves.named("resets")?;
            shelf.add("Emma".to_owned()).await?;
            let mut said = vec![format!(
                "{:?}",
                shelf.panic().await.map_err(|e| e.to_string())
            )];
            let shelf = deps.shelves.named("resets")?;
            said.push(format!("{:?}", shelf.books().await?));
            said.push(shelf.undone().await?.to_string());
            let first = "CREATE TABLE books (id TEXT)".to_owned();
            shelf.ran(first, false).await?;
            shelf.panic().await.unwrap_err();
            let shelf = deps.shelves.named("resets")?;
            let edited = shelf.books().await.unwrap_err();
            said.push(edited.to_string());
            let later = deps.shelves.named("later")?;
            later.ran(BOOKS[0].to_owned(), true).await?;
            later.panic().await.unwrap_err();
            let later = deps.shelves.named("later")?;
            said.push(format!("{:?}", later.books().await?));
            said.push(deps.flawed.named("one")?.check().await?);
            return Ok(Response::ok(said.join("\n")));
        }
        "/shelf" => return Ok(Response::ok(deps.shelves.named("one")?.check().await?)),
        "/wiki" => {
            let answered = match deps.wiki.fetch(Request::get("/page?of=notes")).await {
                Ok(response) => response.text_body().await?,
                Err(error) => error.to_string(),
            };
            return Ok(Response::ok(answered));
        }
        "/media" => {
            let refused = deps.media.frame("video", media::Frame::default()).await;
            return Ok(Response::ok(refused.unwrap_err().to_string()));
        }
        "/panic/handler" => panic!("the handler of Calls panics on purpose"),
        _ => {}
    }
    if request.path() == "/arrived" {
        let rows = deps
            .rows
            .query::<One<String>>("SELECT batch AS v FROM deliveries ORDER BY rowid", &[])
            .await?;
        let mut deliveries = Vec::new();
        for row in rows {
            deliveries.extend(serde_json::from_str::<Vec<Delivery>>(&row.v)?);
        }
        return Response::json(&deliveries);
    }
    let index = request
        .path()
        .trim_start_matches('/')
        .parse::<usize>()
        .unwrap_or_default();
    let calls = the_calls();
    let chunk = calls.chunks(CHUNK).nth(index).unwrap_or_default();
    Response::json(&run(deps, chunk).await)
}

#[derive(Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    pub attempt: u32,
    pub body: String,
}

pub async fn process(batch: &queues::Batch<Letters>) -> Result<Vec<Delivery>> {
    let mut deliveries = Vec::new();
    batch
        .process(|message| {
            let body = message.body.body.as_str();
            let first = message.attempts == 1;
            if first {
                match body {
                    "ack" => {
                        message.ack();
                        message.retry();
                    }
                    "retry" => {
                        message.retry();
                        message.ack();
                    }
                    "ack then fail" => message.ack(),
                    _ => {}
                }
            }
            let failed = first && matches!(body, "fail" | "ack then fail");
            deliveries.push(Delivery {
                id: message.id,
                attempt: message.attempts,
                body: message.body.body,
            });
            async move {
                if failed {
                    return Err(spelter::Error::msg("delivery failed"));
                }
                Ok(())
            }
        })
        .await?;
    Ok(deliveries)
}

async fn receive(deps: &CallsDeps, batch: queues::Batch<Letters>) -> Result<()> {
    let mut deliveries = process(&batch).await?;
    for _ in batch.messages().filter(Result::is_err) {
        deliveries.push(Delivery {
            id: String::new(),
            attempt: 0,
            body: String::new(),
        });
    }
    deps.rows
        .execute(
            "INSERT INTO deliveries VALUES (?1)",
            &[serde_json::to_string(&deliveries)?.into()],
        )
        .await?;
    Ok(())
}

pub async fn echo(_: &(), request: Request) -> Result<Response> {
    match request.path() {
        "/created" => {
            let header = request.headers().get("x-probe").cloned();
            let mut response = Response::text(StatusCode::CREATED, request.text().await?);
            if let Some(value) = header {
                response.headers_mut().insert("x-reply", value);
            }
            Ok(response)
        }
        "/gone" => Ok(Response::new(StatusCode::NO_CONTENT, "")),
        "/binary" => Ok(Response::new(StatusCode::OK, vec![0, 255, 1])),
        "/status" => Ok(Response::error("a teapot", 418)),
        "/fail" => Err(spelter::Error::not_found("nothing at /fail")),
        #[cfg(target_arch = "wasm32")]
        "/odd-logs" => log_oddly().map(|()| Response::ok("logged")),
        _ => {
            let method = request.method().to_string();
            let uri = request.uri().to_string();
            let body = request.text().await?;
            Ok(Response::ok(format!("{method} {uri} {body}")))
        }
    }
}
