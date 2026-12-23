use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use spelter_cloudflare::worker::{Request, Response, Service};
use spelter_cloudflare::{
    browser, d1, durable, flags, images, kv, loader, media, private, queues, r2,
};
use worker_parity::{
    Answer, BOOKS, CRONS, Call, CallsDeps, Delivery, Errands, ErrandsCalls, Flawed, FlawedCalls,
    Letters, Room, Shelf, ShelfCalls, Turns, echo, take_turns,
};

fn memory() -> CallsDeps {
    CallsDeps {
        token: spelter::SecretValue::new("local-test-value"),
        names: worker_parity::Names("$KV 東京".into()),
        store: kv::Store::memory(),
        heard: kv::Store::memory(),
        browser: browser::Run::answering(|_, _| async { browser::found("") }),
        files: r2::Objects::memory(),
        rows: d1::Sql::memory(),
        letters: queues::Send::memory(),
        echo: Service::answering(|request| echo(&(), request)),
        faults: durable::Objects::answering(|_, _| async { Ok(Response::ok("")) }),
        shelves: durable::Objects::answering(|_, _| async { Ok(Response::ok("")) }),
        flawed: durable::Objects::answering(|_, _| async { Ok(Response::ok("")) }),
        rooms: durable::Objects::answering(|_, _| async { Ok(Response::ok("")) }),
        bares: durable::Objects::answering(|_, _| async { Ok(Response::ok("")) }),
        turns: durable::Objects::answering(|_, _| async { Ok(Response::ok("")) }),
        errands: durable::Objects::answering(|_, _| async { Ok(Response::ok("")) }),
        loader: loader::Load::answering(|_, _| async { Ok(Response::ok("")) }),
        media: media::Convert::answering(|_, _| unreachable!()),
        wiki: private::Client::answering("http://127.0.0.1", |_| async { unreachable!() }),
        checkout: flags::Read::answering(|_| unreachable!()),
        limit: flags::Read::answering(|_| unreachable!()),
        colours: flags::Read::answering(|_| unreachable!()),
        images: images::Edit::answering(|_| unreachable!(), |_, _| unreachable!()),
    }
}

// https://developers.cloudflare.com/queues/platform/limits/ uses decimal KB.
// Local Wrangler can return a generic error. Miniflare allows batches up to 288 KB.
// https://github.com/cloudflare/workers-sdk/blob/b1ced56e11378efe3742c6eb51f96e70d572f0a4/packages/miniflare/src/workers/queues/broker.worker.ts#L38-L40
fn documented_limits(call: &Call) -> Option<(Answer, Answer)> {
    let refusal = |message: String| Answer::Refused {
        kind: "Other".into(),
        message,
    };
    let local = refusal("Unknown Internal Error (15000)".into());
    // https://developers.cloudflare.com/d1/platform/limits/ counts the whole encoded row.
    if let Call::D1Execute(sql, _) = call
        && sql.starts_with("INSERT INTO wide ")
    {
        return Some((
            Answer::Count(1),
            refusal("D1_ERROR: string or blob too big: SQLITE_TOOBIG".into()),
        ));
    }
    let size = match call {
        Call::QueueSend(n) | Call::QueueSendBatch(1, n) => *n + 11,
        Call::QueueSendText(text) if text.len() == 128000 => 128011,
        _ => 0,
    };
    if size > 127900 {
        let local = if size <= 128000 { Answer::Done } else { local };
        return Some((
            local,
            refusal(format!(
                "Queue send failed: reduce the {size}-byte JSON message to 127900 bytes. The in-memory queue reserves 100 of the 128000 bytes for internal metadata (15000)"
            )),
        ));
    }
    let reason = match call {
        Call::QueueSendBatch(101, 10) => "the batch holds 101 messages, over the 100 a batch takes",
        Call::QueueSendBatch(3, 100000) => {
            "the batch is 300033 bytes as JSON, over the 256000 a batch takes"
        }
        Call::QueueSendBatch(4, 63990) => {
            "the batch is 256004 bytes as JSON, over the 256000 a batch takes"
        }
        _ => return None,
    };
    let local = if matches!(call, Call::QueueSendBatch(4, 63990)) {
        Answer::Done
    } else {
        local
    };
    Some((
        local,
        refusal(format!("Queue send failed: {reason} (15000)")),
    ))
}

fn get(path: &str) -> Vec<u8> {
    answer(path, Duration::from_secs(300)).1
}

fn post(path: &str, body: &str) -> String {
    let url = std::env::var("SPELTER_URL").unwrap();
    let address = url.strip_prefix("http://").unwrap().trim_end_matches('/');
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.0\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answered = String::new();
    stream.read_to_string(&mut answered).unwrap();
    let (head, body) = answered.split_once("\r\n\r\n").unwrap();
    assert!(head.contains(" 200 "), "{answered}");
    body.to_owned()
}

fn answer(path: &str, within: Duration) -> (String, Vec<u8>) {
    let url = std::env::var("SPELTER_URL").expect("run inside dev, which sets SPELTER_URL");
    let address = url
        .strip_prefix("http://")
        .expect("dev serves on http")
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(within)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut stream = BufReader::new(stream);
    let silent = |error: &dyn std::fmt::Display| -> ! {
        panic!("{path} answered nothing within {within:?}: {error}")
    };
    let mut lines = (stream.by_ref().lines()).map(|line| {
        line.unwrap_or_else(|error| silent(&error))
            .to_ascii_lowercase()
    });
    let status = lines.next().unwrap_or_else(|| silent(&"the stream closed"));
    let mut length = None;
    let mut chunked = false;
    for line in lines.take_while(|line| !line.is_empty()) {
        if let Some(size) = line.strip_prefix("content-length: ") {
            length = Some(size.parse::<usize>().unwrap());
        }
        chunked |= line == "transfer-encoding: chunked";
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            let size = usize::from_str_radix(line.trim(), 16).unwrap();
            if size == 0 {
                break;
            }
            let start = body.len();
            body.resize(start + size, 0);
            stream.read_exact(&mut body[start..]).unwrap();
            stream.read_exact(&mut [0; 2]).unwrap();
        }
    } else if let Some(length) = length {
        body.resize(length, 0);
        stream.read_exact(&mut body).unwrap();
    } else {
        stream.read_to_end(&mut body).unwrap();
    }
    if !path.contains("/panic") {
        assert!(status.starts_with("http/1.1 200"), "{status}");
    }
    (status, body)
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn a_panic_comes_back_as_an_error_and_its_object_starts_again() {
    let within = Duration::from_secs(30);
    let text = |path: &str| {
        let (status, body) = answer(path, within);
        (status, String::from_utf8(body).unwrap())
    };
    let (_, called) = text("/panic/call");
    assert!(
        called.contains("the call fail of the Durable Object class Fault stopped because the Worker's code panicked"),
        "{called}"
    );
    assert_eq!(text("/panic/alive").1, "alive");
    let (_, fetched) = text("/panic/fetch");
    assert!(
        fetched.contains(
            "the fetch of the Durable Object class Fault stopped because the Worker's code panicked"
        ),
        "{fetched}"
    );
    assert_eq!(text("/panic/alive").1, "alive");
    let (status, _) = text("/panic/handler");
    assert!(status.starts_with("http/1.1 500"), "{status}");
    assert_eq!(text("/panic/alive").1, "alive");
}

/// The client's side of a WebSocket, as [RFC 6455](https://www.rfc-editor.org/rfc/rfc6455#section-5.2)
/// frames it, for messages under 126 bytes.
struct Client(TcpStream);

#[derive(Debug, PartialEq)]
enum Got {
    Text(String),
    Binary(Vec<u8>),
    Close(Option<u16>, String),
    /// The connection ended without a close.
    End,
    Nothing,
}

const TEXT: u8 = 1;
const BINARY: u8 = 2;
const CLOSE: u8 = 8;

impl Client {
    fn open(path: &str) -> Client {
        let url = std::env::var("SPELTER_URL").unwrap();
        let address = url.strip_prefix("http://").unwrap().trim_end_matches('/');
        let mut stream = TcpStream::connect(address).unwrap();
        (stream.set_read_timeout(Some(Duration::from_secs(4)))).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        )
        .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        assert!(head.starts_with("HTTP/1.1 101"), "{path}: {head}");
        Client(stream)
    }

    fn send(&mut self, kind: u8, payload: &[u8]) {
        assert!(payload.len() < 126);
        let no_mask = [0; 4];
        let mut frame = vec![0x80 | kind, 0x80 | payload.len() as u8];
        frame.extend(no_mask);
        frame.extend(payload);
        self.0.write_all(&frame).unwrap();
    }

    fn close(&mut self, code: u16, reason: &str) {
        self.send(CLOSE, &[&code.to_be_bytes(), reason.as_bytes()].concat());
    }

    fn next(&mut self) -> Got {
        let mut head = [0; 2];
        if let Err(error) = self.0.read_exact(&mut head) {
            return match error.kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => Got::Nothing,
                _ => Got::End,
            };
        }
        assert!(head[1] < 126, "a message of 126 bytes or more");
        let mut payload = vec![0; head[1].into()];
        self.0.read_exact(&mut payload).unwrap();
        let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
        match head[0] & 0x0f {
            TEXT => Got::Text(text(&payload)),
            BINARY => Got::Binary(payload),
            CLOSE => match payload.split_first_chunk() {
                Some((code, reason)) => Got::Close(Some(u16::from_be_bytes(*code)), text(reason)),
                None => Got::Close(None, String::new()),
            },
            other => panic!("a frame of kind {other}"),
        }
    }
}

fn agree(all: Vec<(&str, Got, Got)>) {
    let wrong: Vec<String> = (all.into_iter())
        .inspect(|(what, got, _)| println!("{what}: {got:?}"))
        .filter(|(_, got, expected)| got != expected)
        .map(|(what, got, expected)| format!("{what}: {got:?}, expected {expected:?}"))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn said(line: &str) -> Got {
    Got::Text(line.to_owned())
}

fn closed(code: u16, reason: &str) -> Got {
    Got::Close(Some(code), reason.to_owned())
}

enum Does {
    Open,
    Say(&'static str),
    SayBytes(&'static [u8]),
    Close(Option<u16>, &'static str),
    Lose,
    /// The object goes to sleep.
    Sleep,
    /// The object restarts because of what the client says.
    Restart,
}

/// Who does what, and what each hears of it.
type Talk = Vec<(&'static str, Does, Vec<(&'static str, Got)>)>;

fn talk() -> Talk {
    use Does::*;
    let hi = || said("ada: hi (heard 1, starts 1)");
    let back = || said("bob: back (heard 1, starts 2)");
    let left = |who: &str, how: &str| said(&format!("{who} left: {how}"));
    vec![
        ("ada", Open, vec![]),
        ("bob", Open, vec![]),
        ("ada", Say("hi"), vec![("ada", hi()), ("bob", hi())]),
        (
            "bob",
            SayBytes(&[0, 1, 255]),
            vec![("bob", Got::Binary(vec![255, 1, 0]))],
        ),
        ("", Sleep, vec![]),
        ("ada", Say("ping"), vec![("ada", said("pong"))]),
        ("bob", Say("back"), vec![("ada", back()), ("bob", back())]),
        (
            "bob",
            Say("tags"),
            vec![("bob", said(r#"["all", "bob"], 1 with mine"#))],
        ),
        (
            "ada",
            Close(Some(4001), "done"),
            vec![
                ("ada", closed(4001, "done")),
                ("bob", left("ada", "closed with 4001: done")),
            ],
        ),
        ("eve", Open, vec![]),
        (
            "eve",
            Close(None, ""),
            vec![
                ("eve", Got::Close(None, String::new())),
                ("bob", left("eve", "closed")),
            ],
        ),
        ("fay", Open, vec![]),
        (
            "fay",
            Lose,
            vec![("bob", left("fay", "the connection was lost"))],
        ),
        (
            "bob",
            Say("too many tags"),
            vec![(
                "bob",
                said("a Hibernatable WebSocket cannot have more than 10 tags"),
            )],
        ),
        (
            "bob",
            Say("a long tag"),
            vec![(
                "bob",
                said("\"t…\" is longer than the max tag length (256 characters)."),
            )],
        ),
        (
            "bob",
            Say("a large attachment"),
            vec![(
                "bob",
                said("A WebSocket 'attachment' cannot be larger than 16384 bytes."),
            )],
        ),
        ("zoe", Open, vec![]),
        (
            "bob",
            Say("leave"),
            vec![
                ("bob", closed(4002, "bye")),
                ("zoe", left("bob", "closed with 4002: bye")),
            ],
        ),
        ("hal", Open, vec![]),
        (
            "hal",
            Say("leave loudly"),
            vec![
                ("hal", closed(4002, "bye")),
                ("zoe", said("Can't call WebSocket send() after close().")),
                ("zoe", left("hal", "closed with 4002: bye")),
            ],
        ),
        ("ian", Open, vec![]),
        ("zoe", Restart, vec![("zoe", Got::End), ("ian", Got::End)]),
    ]
}

const LEFT: &str = "0 here, starts 3, closes 5";

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn clients_talk_through_an_object_that_hibernates_and_each_side_closes() {
    let mut clients = std::collections::BTreeMap::new();
    let mut all = Vec::new();
    for (who, does, hears) in talk() {
        let closes = matches!(does, Does::Close(..));
        match does {
            Does::Open => drop(clients.insert(who, Client::open(&format!("/room/one/{who}")))),
            Does::Lose => drop(clients.remove(who)),
            // Local workerd puts an object to sleep after ten seconds without an event.
            // https://github.com/cloudflare/workerd/blob/main/src/workerd/server/server/actor.rs
            Does::Sleep => std::thread::sleep(Duration::from_secs(12)),
            Does::Say(text) => clients.get_mut(who).unwrap().send(TEXT, text.as_bytes()),
            Does::Restart => clients.get_mut(who).unwrap().send(TEXT, b"restart"),
            Does::SayBytes(bytes) => clients.get_mut(who).unwrap().send(BINARY, bytes),
            Does::Close(Some(code), reason) => clients.get_mut(who).unwrap().close(code, reason),
            Does::Close(None, _) => clients.get_mut(who).unwrap().send(CLOSE, &[]),
        }
        for (whom, expected) in hears {
            let client: &mut Client = clients.get_mut(whom).unwrap();
            let got = client.next();
            if let (Got::Close(Some(code), reason), false) = (&got, closes) {
                client.close(*code, reason);
            }
            all.push((whom, got, expected));
        }
    }
    let mut kim = Client::open("/room/three/kim");
    let mut gil = Client::open("/room/three/gil");
    let unknown_kind = 3;
    gil.send(unknown_kind, b"hi");
    let refused = closed(1002, "Unknown opcode 3");
    all.push(("gil hears what is wrong", gil.next(), refused));
    let lost = said("gil left: the connection was lost");
    all.push(("kim hears that gil is gone", kim.next(), lost));
    std::thread::sleep(Duration::from_millis(500));
    let here = String::from_utf8(answer("/room/one/here", Duration::from_secs(30)).1).unwrap();
    all.push(("who is left", said(&here), said(LEFT)));
    agree(all);
}

#[tokio::test]
async fn the_same_clients_hear_the_same_in_memory() {
    let rooms = durable::Objects::<Room>::running(());
    let room = rooms.named("one").unwrap();
    let mut clients = std::collections::BTreeMap::new();
    let mut heard = std::collections::BTreeMap::<&str, std::collections::VecDeque<Got>>::new();
    let mut all = Vec::new();
    for (who, does, hears) in talk() {
        let close = |code: Option<u16>, reason: &str| {
            code.map_or_else(Default::default, |code| {
                durable::Close::new(code, reason).unwrap()
            })
        };
        match does {
            Does::Open => {
                let asked = Request::websocket(&format!("/room/one/{who}"));
                let client = room.fetch(asked).await.unwrap().client().unwrap();
                clients.insert(who, client);
            }
            Does::Lose => clients[who].lose().await.unwrap(),
            Does::Sleep => rooms.hibernate(&room).unwrap(),
            Does::Say(text) => clients[who].send(text).await.unwrap(),
            Does::Restart => drop(clients[who].send("restart").await.unwrap_err()),
            Does::SayBytes(bytes) => clients[who].send_bytes(bytes).await.unwrap(),
            Does::Close(code, reason) => clients[who].close(&close(code, reason)).await.unwrap(),
        }
        for (whom, expected) in hears {
            let (client, heard) = (&clients[whom], heard.entry(whom).or_default());
            match &expected {
                Got::Close(..) => heard.extend(
                    client
                        .closed()
                        .map(|close| Got::Close(close.code(), close.reason().to_owned())),
                ),
                Got::End => {
                    let lost = client.closed().filter(durable::Close::is_lost);
                    heard.extend(lost.map(|_| Got::End));
                }
                Got::Binary(_) => {
                    heard.extend(client.heard_bytes().unwrap().into_iter().map(Got::Binary));
                }
                _ => heard.extend(client.heard().unwrap().into_iter().map(Got::Text)),
            }
            all.push((whom, heard.pop_front().unwrap_or(Got::Nothing), expected));
        }
    }
    let here = room.fetch(Request::get("/room/one/here")).await.unwrap();
    let here = here.text_body().await.unwrap();
    all.push(("who is left", said(&here), said(LEFT)));
    agree(all);
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn a_class_without_handlers_answers_a_close_and_refuses_a_message() {
    let mut all = Vec::new();
    let mut dan = Client::open("/bare/dan");
    dan.close(4001, "done");
    all.push(("a close is answered", dan.next(), closed(4001, "done")));
    let mut fay = Client::open("/bare/fay");
    fay.send(TEXT, b"hi");
    let refused = closed(1003, "the class Bare takes no messages");
    all.push(("a message is refused", fay.next(), refused));
    agree(all);
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn a_socket_cloudflare_does_not_take_is_an_error_that_ends_no_other() {
    let mut all = Vec::new();
    let mut gil = Client::open("/room/two/gil");
    let mut hal = Client::open("/room/two/hal");
    gil.send(TEXT, b"too many tags");
    let words = said("a Hibernatable WebSocket cannot have more than 10 tags");
    all.push(("eleven tags are refused", gil.next(), words));
    hal.send(TEXT, b"hi");
    let hi = said("hal: hi (heard 2, starts 1)");
    all.push(("the object goes on", hal.next(), hi));
    agree(all);
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn an_image_is_made_and_one_that_is_none_is_an_error_without_a_stack() {
    let said = String::from_utf8(answer("/images", Duration::from_secs(30)).1).unwrap();
    assert!(said.starts_with("image/webp Some(4)xSome(8); "), "{said}");
    assert!(said.contains("unsupported image format"), "{said}");
    assert!(!said.contains("\n    at "), "{said}");
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn a_page_of_a_local_worker_is_read_and_pictured() {
    let said = answer("/browser", Duration::from_secs(300)).1;
    let said = String::from_utf8(said).unwrap();
    let no_chrome = ["has no Chrome to render", "could not start its Chrome"];
    let in_ci = std::env::var("CI").is_ok_and(|ci| ci == "true");
    if no_chrome.iter().any(|words| said.contains(words)) && !in_ci {
        println!("SKIPPED, no page was rendered: {said}");
        return;
    }
    assert_eq!(said, "200 # A page of its own; PNG 320x200");
}

fn heard(route: &str) -> String {
    let within = Duration::from_secs(30);
    let text = |path: &str| String::from_utf8(answer(path, within).1).unwrap();
    text(route);
    let deadline = Instant::now() + within;
    loop {
        let heard = text(&format!("/heard{route}"));
        if !heard.is_empty() || Instant::now() > deadline {
            return heard;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn a_log_line_that_does_not_read_loses_no_other() {
    let heard = heard("/odd-logs");
    let lines: Vec<&str> = heard.lines().collect();
    assert_eq!(lines[..2], ["REDACTED, Bearer s3cret", "\u{fffd} is half"]);
    assert!(lines[2].starts_with("could not be read: "), "{heard}");
    assert_eq!(lines[3..], ["the last"]);
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn an_alarm_says_when_it_was_due() {
    let due: f64 = heard("/alarm").parse().unwrap();
    let now = std::time::SystemTime::now();
    let now = now.duration_since(std::time::UNIX_EPOCH).unwrap();
    assert!((now.as_secs_f64() - due / 1000.0).abs() < 60.0, "{due}");
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn loaded_code_is_kept_by_its_id_and_reaches_no_network() {
    let said = String::from_utf8(answer("/loader", Duration::from_secs(30)).1).unwrap();
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(
        lines[..5],
        [
            r#"/a{"KEY":10}"#,
            r#"/b{"KEY":10}"#,
            "asked 1",
            "no such plugin",
            "the request that was loading this code ended before the code was there"
        ]
    );
    assert!(
        lines[5].contains("not permitted to access the internet"),
        "{said}"
    );
    assert!(said.contains("SyntaxError"), "{said}");
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn a_flag_is_the_programs_default_until_someone_adds_a_rule_in_local_wrangler() {
    const API: &str = "/cdn-cgi/local/explorer/api/flagship/apps";
    let read = || String::from_utf8(answer("/flags", Duration::from_secs(30)).1).unwrap();
    let told = |path: &str| {
        let answered = answer(path, Duration::from_secs(30)).1;
        let answered: serde_json::Value = serde_json::from_slice(&answered).unwrap();
        answered["result"].clone()
    };
    assert_eq!(read(), "true 2.5 [\"blue=1\"]");
    let app = told(API)[0]["id"].as_str().unwrap().to_owned();
    let flags = told(&format!("{API}/{app}/flags"));
    let mut keys: Vec<_> = (flags.as_array().unwrap().iter())
        .map(|flag| flag["key"].as_str().unwrap())
        .collect();
    keys.sort();
    assert_eq!(keys, ["Colours", "Limit", "NewCheckout"]);

    let path = format!("{API}/{app}/flags/Limit");
    let mut limit = told(&path);
    let limit = limit.as_object_mut().unwrap();
    limit.retain(|field, _| !["type", "updated_at"].contains(&field.as_str()));
    let asks = |name: &str, value: &str| serde_json::json!({"attribute": name, "operator": "equals", "value": value});
    limit["rules"] = serde_json::json!([{
        "priority": 1, "serve_variation": "high",
        "conditions": [asks("targetingKey", "user-42"), asks("country", "SE")],
    }]);
    let body = serde_json::to_string(limit).unwrap();
    let url = std::env::var("SPELTER_URL").unwrap();
    let address = url.strip_prefix("http://").unwrap().trim_end_matches('/');
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "PUT {path} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answered = String::new();
    stream.read_to_string(&mut answered).unwrap();
    assert!(answered.starts_with("HTTP/1.1 200"), "{answered}");
    assert_eq!(read(), "true 100 [\"blue=1\"]");
}

const SHELF: &[&str] = &[
    r#"Some("one") 64"#,
    "1",
    "1",
    r#"[Book { id: 1, title: "Emma", cover: Some([1, 2, 255]), read: 0 }, Book { id: 2, title: "'); DROP TABLE books; --", cover: None, read: 0 }]"#,
    r#"["real", "real"]"#,
    "2",
    "0",
    "[4, 24] true",
    "UNIQUE constraint failed: books.title: SQLITE_CONSTRAINT (extended: SQLITE_CONSTRAINT_UNIQUE)",
    "Wrong number of parameter bindings for SQL query.",
    "the integer 9223372036854775807 is beyond 2^53 - 1, up to where Cloudflare keeps one exactly: pass it as text and write CAST(?1 AS INTEGER)",
    "true",
    r#"true [Object {"n": Number(9007199254740992.0)}]"#,
    "not authorized: SQLITE_AUTH Invalid",
    "access to _cf_KV.key is prohibited: SQLITE_AUTH Invalid",
    "not authorized to use function: sqlite_version at offset 7: SQLITE_ERROR Invalid",
    "not authorized: SQLITE_AUTH Invalid",
    "too many terms in compound SELECT: SQLITE_ERROR Invalid",
    "LIKE or GLOB pattern too complex: SQLITE_ERROR Invalid",
    "no such column: nope at offset 7: SQLITE_ERROR Invalid",
    "true",
    "When executing multiple SQL statements in a single call, only the last statement can have parameters. 1",
    "no such table: less: SQLITE_ERROR 2",
    "Some(Typed { id: Id(7), status: Ready })",
    "true",
    "(Some(Big { _n: 1 }), Some(Big { _n: 1 })) Some(Big { _n: 1 }) enough undone 4",
    "0",
    "true Some(4294967295)",
    r#"[("card/bob", Card { name: "bob", lent: Some(2) })] 2"#,
    "true false",
    "1 changes with a key",
    "changed its mind Conflict 2 true None",
    "true 1",
    "true",
    "0 None None",
    "an alarm cannot be set for a time before 1970",
];
const EDITED: &str = r#"step 1 of the schema, "CREATE TABLE books (id TEXT)", was changed after this object ran it. Put it back as it was, and add another step for the change"#;
const FLAWED: &str = r#"Err("step 3 of the schema, \"CREATE TABLE half (a);\" failed: near \"SELEC\": syntax error at offset 0: SQLITE_ERROR") true Some(true)"#;

#[tokio::test]
async fn an_objects_storage_in_memory_does_the_same() {
    use durable::Objects;
    let shelves = Objects::<Shelf>::running(());
    let one = shelves.named("one").unwrap();
    let said = one.check().await.unwrap();
    assert_eq!(said.lines().collect::<Vec<_>>(), SHELF);
    let failed = shelves.advance(Duration::from_secs(1)).await.unwrap_err();
    assert_eq!(
        failed.to_string(),
        "the alarm of the Shelf \"one\" failed, and rings again after 2 seconds: the shelf's alarm fails once on purpose"
    );
    assert_eq!(one.rang().await.unwrap(), Some(0));
    shelves.advance(Duration::from_secs(2)).await.unwrap();
    assert_eq!(one.rang().await.unwrap(), Some(1));

    let flawed = Objects::<Flawed>::running(()).named("one").unwrap();
    assert_eq!(flawed.check().await.unwrap(), FLAWED);

    let resets = shelves.named("resets").unwrap();
    resets.add("Emma".to_owned()).await.unwrap();
    shelves.restart(&resets).unwrap();
    assert_eq!(resets.books().await.unwrap(), ["Emma"]);
    assert_eq!(resets.undone().await.unwrap(), 0);
    let first = "CREATE TABLE books (id TEXT)".to_owned();
    resets.ran(first, false).await.unwrap();
    shelves.restart(&resets).unwrap();
    let edited = resets.books().await.unwrap_err();
    assert_eq!(edited.to_string(), EDITED);
    let later = shelves.named("later").unwrap();
    later.ran(BOOKS[0].to_owned(), true).await.unwrap();
    shelves.restart(&later).unwrap();
    assert_eq!(later.books().await.unwrap(), [""; 0]);
    later.wipe().await.unwrap();
    assert_eq!(later.books().await.unwrap(), [""; 0]);
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn an_objects_storage_does_what_it_says() {
    // Local Wrangler looks into the object's database without its class.
    // https://developers.cloudflare.com/workers/local-development/local-explorer/
    const API: &str = "/cdn-cgi/local/explorer/api/workers/durable_objects/namespaces";
    let tables = |object: &str| {
        let all = answer(API, Duration::from_secs(30)).1;
        let all: serde_json::Value = serde_json::from_slice(&all).unwrap();
        let mut all = all["result"].as_array().unwrap().iter();
        let shelf = all.find(|space| space["class"] == "Shelf").unwrap();
        let path = format!("{API}/{}/query", shelf["id"].as_str().unwrap());
        let sql = "SELECT name FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name";
        let body = serde_json::json!({"durable_object_name": object, "queries": [{"sql": sql}]});
        let said = post(&path, &body.to_string());
        let said: serde_json::Value = serde_json::from_str(&said).unwrap();
        let rows = said["result"][0]["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let names = rows.iter().map(|row| row[0].as_str().unwrap().to_owned());
        let ours = names.filter(|name| !name.starts_with("_"));
        ours.collect::<Vec<_>>()
    };
    let read = |path: &str| {
        let answered = answer(path, Duration::from_secs(30)).1;
        String::from_utf8(answered).unwrap()
    };
    let said = read("/shelf");
    assert_eq!(said.lines().collect::<Vec<_>>(), SHELF);
    let resets = [
        r#"Err("the call panic of the Durable Object class Shelf stopped because the Worker's code panicked; it starts again with its next event")"#,
        r#"["Emma"]"#,
        "0",
        EDITED,
        "[]",
        FLAWED,
    ];
    assert_eq!(read("/shelf/resets").lines().collect::<Vec<_>>(), resets);

    read("/shelf/key");
    assert_eq!(tables("keys"), [""; 0]);
    assert_eq!(read("/shelf/books"), "[]");
    assert_eq!(tables("wiped"), ["books", "prices", "spelter_steps"]);
    read("/shelf/wipe");
    assert_eq!(tables("wiped"), [""; 0]);
    assert_eq!(read("/shelf/books"), "[]");
    assert_eq!(tables("wiped"), ["books", "prices", "spelter_steps"]);
    let deadline = Instant::now() + Duration::from_secs(15);
    while read("/shelf/rang") != "Some(1)" {
        assert!(Instant::now() < deadline, "the alarm was not tried again");
        std::thread::sleep(Duration::from_millis(250));
    }
}

const TURNS: [(&str, &str); 6] = [
    (
        "shared",
        "done: a in, quick, quick, quick, quick, quick, quick, a out None Ok(None)",
    ),
    (
        "exclusive",
        "done: a in, a out, quick, quick, quick, quick, quick, quick None Ok(None)",
    ),
    (
        "nested",
        "done: b in, a in, a out, b out, quick, quick, quick, quick, quick, quick None Ok(None)",
    ),
    (
        "fails",
        "changed its mind: a in, a out, quick, quick, quick, quick, quick, quick None Ok(None)",
    ),
    (
        "restarts",
        "an object of the class Turns restarted: it was asked to:  Some(true) Err(\"an object of the class Turns restarted: it was asked to\")",
    ),
    (
        "restarts alone",
        "an object of the class Turns restarted: nobody was in the way:  Some(true) Err(\"an object of the class Turns restarted: nobody was in the way\")",
    ),
];

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn exclusive_work_lets_no_other_event_in_and_a_restart_ends_them_all() {
    let turn = |how: &str| {
        let said = answer(
            &format!("/turns/{}", how.replace(' ', "-")),
            Duration::from_secs(30),
        )
        .1;
        String::from_utf8(said).unwrap()
    };
    for (how, said) in TURNS {
        assert_eq!(turn(how), said, "{how}");
    }
    assert_eq!(
        turn("dropped"),
        "done: dropped, quick, quick, quick, quick, quick, quick, on None Ok(None)"
    );
    assert_eq!(
        turn("beside"),
        "done: c in, a in, a out, quick, quick, quick, quick, quick, quick, c out None Ok(None)"
    );
    assert!(turn("panics").contains("the Worker's code panicked"));
    assert_eq!(turn("exclusive"), TURNS[1].1);
    assert_eq!(
        turn("restores"),
        "This Durable Object's storage back-end does not implement point-in-time recovery.: quick, quick, quick, quick, quick, quick None Ok(None)"
    );
}

#[tokio::test]
async fn exclusive_work_and_a_restart_in_memory_do_the_same() {
    let turns = durable::Objects::<Turns>::running_with(|turns| CallsDeps {
        turns,
        echo: Service::answering(|_| async {
            tokio::task::yield_now().await;
            Ok(Response::ok(""))
        }),
        ..memory()
    });
    for (how, said) in TURNS {
        assert_eq!(take_turns(&turns, how).await.unwrap(), said, "{how}");
    }
}

const NOTED: [&str; 8] = [
    "3 stored, true",
    "alarm 0 true",
    "second",
    "third",
    "the next",
    "fail 1 Some((1, Some(\"the object stopped before it was done\")))",
    "alarm 1 true",
    "fail 2 Some((2, Some(\"the object stopped before it was done\")))",
];

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn jobs_share_the_one_alarm_and_outlive_a_crash() {
    let read = |path: &str| answer(path, Duration::from_secs(30)).1;
    let until = |name: &str, lines: usize| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let noted: (Vec<String>, usize) =
                serde_json::from_slice(&read(&format!("/errands/of/{name}"))).unwrap();
            if noted.0.len() >= lines && noted.1 == 0 {
                return noted.0;
            }
            assert!(Instant::now() < deadline, "{noted:?}");
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let crons = String::from_utf8(read("/errands/crons")).unwrap();
    assert_eq!(crons.lines().collect::<Vec<_>>(), COMES);
    read("/errands/go");
    read("/errands/die");
    read("/errands/wipe");
    read("/errands/tick");
    assert_eq!(until("one", NOTED.len()), NOTED);
    assert_eq!(until("dying", 5), ["a", "b", "c", "d", "died Some(2)"]);
    assert_eq!(until("wiped", 1), ["new"]);
    assert_eq!(until("ticking", 3), ["tick"; 3]);
}

const COMES: [&str; 8] = [
    "[28800, 111600, 198000]",
    "[5400, 91800, 174600]",
    "[1800, 88200, 178200]",
    "[3600, 7200, 10800]",
    "[308900, 913700, 1518500]",
    "[37395200, 37397900, 37438400]",
    "there is no time zone \"Europe/Nowhere\": write one such as Europe/Stockholm",
    "the cron expression \"0 9 * * 7\": a weekday is a name, SUN to SAT, or alone FRIL or FRI#1 to FRI#5: 1 is Sunday in a Worker's cron trigger and Monday elsewhere",
];

#[tokio::test]
async fn jobs_in_memory_run_in_the_same_order() {
    let errands = durable::Objects::<Errands>::running(());
    let crons = errands.named("crons").unwrap();
    let mut comes = Vec::new();
    for (cron, zone, from) in CRONS {
        comes.push(crons.comes(cron.into(), zone.into(), from).await.unwrap());
    }
    assert_eq!(comes, COMES);
    let ticking = errands.named("ticking").unwrap();
    ticking.tick_on().await.unwrap();
    let one = errands.named("one").unwrap();
    one.go().await.unwrap();
    errands.advance(Duration::from_secs(10)).await.unwrap();
    let (noted, left) = one.noted().await.unwrap();
    assert_eq!(
        (noted.iter().map(|line| &**line).collect(), left),
        (NOTED.to_vec(), 0)
    );
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn a_private_service_is_asked_from_this_machine_in_local_development() {
    let asked = || {
        let answered = answer("/wiki", Duration::from_secs(30)).1;
        String::from_utf8(answered).unwrap()
    };
    let refused = asked();
    let sentence = "in local development this machine asks for http://127.0.0.1:47391 itself, without the tunnel, and got no answer: ";
    assert!(
        refused.contains(sentence)
            && refused.ends_with("Join that network, or declare another host for the local stage"),
        "{refused}"
    );
    let service = std::net::TcpListener::bind(("127.0.0.1", 47391)).unwrap();
    let answering = std::thread::spawn(move || {
        let (mut stream, _) = service.accept().unwrap();
        let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
        let first = lines.next().unwrap().unwrap();
        for line in lines.map(Result::unwrap) {
            if line.is_empty() {
                break;
            }
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{first}",
            first.len()
        )
        .unwrap();
    });
    assert_eq!(asked(), "GET /page?of=notes HTTP/1.1");
    answering.join().unwrap();
}

#[test]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
fn converting_media_locally_fails_in_words() {
    assert_eq!(
        String::from_utf8(answer("/media", Duration::from_secs(30)).1).unwrap(),
        "local Wrangler cannot convert media, which only Cloudflare does; this works once deployed"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
async fn every_capability_in_memory_answers_as_local_wrangler_does() {
    let calls = worker_parity::the_calls();
    let recorded = std::env::var_os("SPELTER_PARITY_RECORDED");
    let (live, arrivals): (_, Option<Vec<Delivery>>) = match recorded
        .as_ref()
        .filter(|path| std::path::Path::new(path).exists())
    {
        Some(path) => serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap(),
        None => {
            let mut answers = Vec::new();
            for (index, _) in calls.chunks(worker_parity::CHUNK).enumerate() {
                let chunk: Vec<(String, Answer)> =
                    serde_json::from_slice(&get(&format!("/{index}"))).unwrap();
                answers.extend(chunk);
            }
            (answers, None)
        }
    };
    for (label, answer) in &live {
        if let Answer::Refused { message, .. } = answer {
            println!("local Wrangler refused {label}: {message}");
        }
    }
    let deps = memory();
    let in_memory = worker_parity::run(&deps, &calls).await;
    assert_eq!(live.len(), in_memory.len());
    let mut differences = Vec::new();
    let mut extras = Vec::new();
    for (call, ((label, deployed), (name, remembered))) in
        calls.iter().zip(live.iter().zip(&in_memory))
    {
        assert_eq!(label, name);
        let same = if let Some((local, expected)) = documented_limits(call) {
            if local == Answer::Done {
                match call {
                    Call::QueueSend(size) => extras.push("x".repeat(*size)),
                    Call::QueueSendBatch(count, size) => {
                        extras.extend(std::iter::repeat_n("x".repeat(*size), *count))
                    }
                    _ => unreachable!(),
                }
            }
            deployed == &local && remembered == &expected
        } else {
            deployed == remembered
        };
        if !same {
            let shown = |answer: &Answer| match answer {
                Answer::Keys(keys) => format!("{} keys, last {:?}", keys.len(), keys.last()),
                _ => format!("{answer:?}"),
            };
            differences.push(format!(
                "{label}:\n    Wrangler {}\n    memory   {}",
                shown(deployed),
                shown(remembered)
            ));
        }
        if let Call::D1Query(_, params, worker_parity::Read::Integer) = call
            && let [worker_parity::Param::Bool(value)] = params.as_slice()
            && deployed != &Answer::Json(serde_json::json!([i64::from(*value)]))
        {
            differences.push(format!("{label}: bound boolean became {deployed:?}"));
        }
        for answer in [deployed, remembered] {
            if let Answer::Refused { message, .. } = answer
                && [
                    "file://",
                    "/home/",
                    "/tmp/",
                    ".wasm:",
                    ".js:",
                    "\n    at ",
                    "JsValue(",
                ]
                .iter()
                .any(|trace| message.contains(trace))
            {
                differences.push(format!("{label}: stack or path in {message}"));
            }
        }
    }

    check_deliveries(&deps, &live, arrivals, recorded, extras, &mut differences).await;
    assert!(
        differences.is_empty(),
        "the forms in memory answer otherwise:\n{}",
        differences.join("\n")
    );
}

async fn check_deliveries(
    deps: &CallsDeps,
    live: &[(String, Answer)],
    arrivals: Option<Vec<Delivery>>,
    recorded: Option<std::ffi::OsString>,
    extras: Vec<String>,
    differences: &mut Vec<String>,
) {
    let mut kept = Vec::new();
    let mut retried = Vec::new();
    for messages in deps.letters.sent().chunks(10) {
        let batch = queues::Batch::<Letters>::new(messages.iter().cloned());
        let deliveries = worker_parity::process(&batch).await.unwrap();
        let marks = batch.retried();
        retried.extend(
            deliveries
                .iter()
                .filter(|d| marks.contains(&d.id))
                .map(|d| d.body.clone()),
        );
        kept.extend(deliveries);
    }
    let invalid = queues::Batch::<Letters>::new([worker_parity::Letter {
        body: String::new(),
    }]);
    assert!(worker_parity::process(&invalid).await.unwrap().is_empty());
    assert_eq!(invalid.retried(), ["0"]);
    let expected = ["fail", "retry"];
    let mut arrived = match arrivals {
        Some(recorded) => recorded,
        None => {
            let deadline = Instant::now() + Duration::from_secs(12);
            let all = loop {
                let all: Vec<Delivery> = serde_json::from_slice(&get("/arrived")).unwrap();
                if all.len() >= kept.len() + extras.len() + expected.len() + 2
                    || Instant::now() > deadline
                {
                    break all;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            };
            if let Some(path) = recorded {
                std::fs::write(path, serde_json::to_vec(&(live, &all)).unwrap()).unwrap();
            }
            all
        }
    };
    let malformed = arrived.iter().filter(|d| d.attempt == 0).count();
    assert_eq!(malformed, 2, "one malformed message and its retry");
    arrived.retain(|d| d.attempt != 0);
    for extra in extras {
        if let Some(index) = arrived
            .iter()
            .position(|d| d.attempt == 1 && d.body == extra)
        {
            arrived.remove(index);
        } else {
            differences.push("missing local delivery above the documented limit".into());
        }
    }
    let (first, later): (Vec<_>, Vec<_>) = arrived.iter().partition(|d| d.attempt == 1);
    if first.len() != kept.len() {
        differences.push(format!(
            "first deliveries: Wrangler {}, memory {}",
            first.len(),
            kept.len()
        ));
    }
    if let Some((index, (a, b))) = first
        .iter()
        .zip(&kept)
        .enumerate()
        .find(|(_, (a, b))| a.body != b.body || a.attempt != b.attempt)
    {
        let show = |d: &Delivery| {
            format!(
                "attempt {}, {} bytes starting with {:?}",
                d.attempt,
                d.body.len(),
                d.body.chars().take(24).collect::<String>()
            )
        };
        differences.push(format!(
            "delivery {index}: Wrangler {}, memory {}",
            show(a),
            show(b)
        ));
    }
    let redelivered: Vec<_> = later.iter().map(|d| d.body.as_str()).collect();
    if retried != expected
        || redelivered != expected
        || later
            .iter()
            .any(|d| d.attempt != 2 || !first.iter().any(|a| a.id == d.id && a.body == d.body))
    {
        let summary = |bodies: &[&str]| {
            let sample: Vec<_> = bodies
                .iter()
                .take(5)
                .map(|body| body.chars().take(24).collect::<String>())
                .collect();
            format!("{} messages starting with {sample:?}", bodies.len())
        };
        differences.push(format!(
            "queue retries: Wrangler {}, memory {}, expected {expected:?}",
            summary(&redelivered),
            summary(&retried.iter().map(String::as_str).collect::<Vec<_>>())
        ));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_calls_run_in_memory() {
    let answers = worker_parity::run(&memory(), &worker_parity::the_calls()).await;
    assert_eq!(answers.len(), worker_parity::the_calls().len());
}
