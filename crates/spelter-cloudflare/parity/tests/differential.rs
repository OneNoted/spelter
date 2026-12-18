//! The definition of correct for every Worker capability's form in memory:
//! the `Calls` Worker makes each call of [`worker_parity::the_calls`]
//! through the live bindings in local Wrangler, the same function makes it
//! here through the forms in memory, and what a handler saw must be the
//! same: the value, or the error's kind and message.
//!
//! Where Cloudflare's documentation says something other than local
//! Wrangler does, the case carries the documented answer and the page, the
//! form in memory must give that answer, and `docs/cloudflare.md` lists
//! the case as not yet verified on Cloudflare.
//!
//! Run by `scripts/check edge`, inside `dev`, which serves the Worker and
//! says where in `SPELTER_URL`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use spelter_cloudflare::worker::Service;
use spelter_cloudflare::{d1, kv, queues, r2};
use worker_parity::{Answer, CallsDeps, echo};

/// The calls' forms in memory.
fn memory() -> CallsDeps {
    CallsDeps {
        store: kv::Store::memory(),
        files: r2::Objects::memory(),
        rows: d1::Sql::memory(),
        letters: queues::Send::memory(),
        echo: Service::answering(|request| echo(&(), request)),
        arrived: kv::Store::memory(),
    }
}

/// Where Cloudflare documents another answer than local Wrangler gives,
/// by the call's label: the documented answer, and the page.
fn documented() -> Vec<(&'static str, Answer, &'static str)> {
    const QUEUES: &str = "https://developers.cloudflare.com/queues/platform/limits/";
    vec![(
        // "Maximum messages per sendBatch call: 100 (or 256KB in total)",
        // and "1 KB is measured as 1000 bytes": 4 messages of 64,001
        // bytes are over. Local Wrangler takes them.
        "QueueSendBatch(4, 63990)",
        Answer::Refused {
            kind: "Other".into(),
            message: "Queue send failed: the batch is 256004 bytes as JSON, over the 256000 a batch takes (15000)".into(),
        },
        QUEUES,
    )]
}

/// What a refusal says that a handler can act on: its kind, and the
/// service's code where its message has one (KV's status, R2's and
/// Queues' number, SQLite's code), else the whole message.
fn decisive(answer: &Answer) -> Answer {
    let Answer::Refused { kind, message } = answer else {
        return answer.clone();
    };
    let code = || -> Option<String> {
        if let Some(open) = message.rfind('(')
            && let Some(number) = message[open + 1..].strip_suffix(')')
            && number.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("({number})"));
        }
        if let Some((_, rest)) = message.split_once(" failed: ")
            && rest.len() >= 3
            && rest.as_bytes()[..3].iter().all(u8::is_ascii_digit)
        {
            return Some(rest[..3].to_owned());
        }
        message
            .split(|c: char| !(c.is_ascii_uppercase() || c == '_'))
            .find(|word| word.starts_with("SQLITE_"))
            .map(str::to_owned)
    };
    Answer::Refused {
        kind: kind.clone(),
        message: code().unwrap_or_else(|| message.clone()),
    }
}

/// `GET path` on the Worker `dev` serves, and the body.
fn get(path: &str) -> Vec<u8> {
    let url = std::env::var("SPELTER_URL").expect("run inside dev, which sets SPELTER_URL");
    let address = url
        .strip_prefix("http://")
        .expect("dev serves on http")
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(300)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut stream = BufReader::new(stream);
    let mut lines = stream
        .by_ref()
        .lines()
        .map(|line| line.unwrap().to_ascii_lowercase());
    let status = lines.next().unwrap();
    assert!(status.starts_with("http/1.1 200"), "{status}");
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
    body
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "scripts/check edge runs it inside local Wrangler"]
async fn every_capability_in_memory_answers_as_local_wrangler_does() {
    // `SPELTER_PARITY_RECORDED` names a file of answers an earlier run
    // recorded there, to compare the forms in memory again without a
    // Worker, as when each is broken in turn to see that this test notices.
    let recorded = std::env::var_os("SPELTER_PARITY_RECORDED");
    let (live, arrivals): (Vec<(String, Answer)>, Option<Vec<String>>) = match recorded
        .as_ref()
        .filter(|path| std::path::Path::new(path).exists())
    {
        Some(path) => serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap(),
        None => {
            let mut answers = Vec::new();
            for (index, _) in worker_parity::the_calls()
                .chunks(worker_parity::CHUNK)
                .enumerate()
            {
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
    let in_memory = worker_parity::run(&deps, &worker_parity::the_calls()).await;
    assert_eq!(live.len(), in_memory.len());
    let documented = documented();
    let mut differences = Vec::new();
    for ((label, deployed), (_, remembered)) in live.iter().zip(&in_memory) {
        let shown = |answer: &Answer| {
            let text = format!("{answer:?}");
            text.chars().take(300).collect::<String>()
        };
        match documented.iter().find(|(case, _, _)| case == label) {
            Some((_, answer, page)) => {
                println!(
                    "documented, not local Wrangler's answer: {label}: Wrangler {}, documented {} ({page})",
                    shown(deployed),
                    shown(answer)
                );
                if decisive(remembered) != decisive(answer) {
                    differences.push(format!(
                        "{label}: documented {} ({page}), memory {}",
                        shown(answer),
                        shown(remembered)
                    ));
                }
            }
            None if decisive(deployed) != decisive(remembered) => differences.push(format!(
                "{label}:\n    Wrangler {}\n    memory   {}",
                shown(deployed),
                shown(remembered)
            )),
            None => {}
        }
    }

    // What the queue delivered is what the queue in memory kept, but for
    // a batch local Wrangler takes and the documentation does not.
    let mut kept: Vec<String> = deps.letters.sent().into_iter().map(|l| l.body).collect();
    kept.sort();
    let mut not_documented = Vec::new();
    for (call, (label, deployed)) in worker_parity::the_calls().iter().zip(&live) {
        if let worker_parity::Call::QueueSendBatch(count, size) = call
            && *deployed == Answer::Done
            && documented.iter().any(|(case, _, _)| case == label)
        {
            not_documented.extend(std::iter::repeat_n(*size, *count));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let arrived = loop {
        let mut arrived: Vec<String> = match &arrivals {
            Some(arrived) => arrived.clone(),
            None => serde_json::from_slice(&get("/arrived")).unwrap(),
        };
        for size in &not_documented {
            if let Some(at) = arrived.iter().position(|body| body.len() == *size) {
                arrived.remove(at);
            }
        }
        arrived.sort();
        if arrived.len() >= kept.len() || Instant::now() > deadline {
            break arrived;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    if let Some(path) = recorded.filter(|_| arrivals.is_none()) {
        let all: Vec<String> = serde_json::from_slice(&get("/arrived")).unwrap();
        std::fs::write(path, serde_json::to_vec(&(&live, all)).unwrap()).unwrap();
    }
    if arrived != kept {
        differences.push(format!(
            "the queue delivered {} messages of {:?} bytes, and the queue in memory kept {} of {:?} bytes",
            arrived.len(),
            arrived.iter().map(String::len).collect::<Vec<_>>(),
            kept.len(),
            kept.iter().map(String::len).collect::<Vec<_>>(),
        ));
    }
    assert!(
        differences.is_empty(),
        "the forms in memory answer otherwise:\n{}",
        differences.join("\n")
    );
}

/// The list runs through the forms in memory alone, with no Worker.
#[tokio::test(flavor = "current_thread")]
async fn the_calls_run_in_memory() {
    let answers = worker_parity::run(&memory(), &worker_parity::the_calls()).await;
    assert_eq!(answers.len(), worker_parity::the_calls().len());
}
