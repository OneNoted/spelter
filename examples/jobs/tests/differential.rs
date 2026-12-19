use std::collections::HashMap;

use aws_sdk_s3::Client as S3;
use spelter::prelude::*;
use spelter::{ErrorKind, MemoryState, Options};
use spelter_aws::lambda::{self, InvokeError};
use spelter_aws::{Aws, s3, sqs};

spelter::declare! {
    pub Plain: s3::Bucket = s3::Bucket::new("Plain").force_destroy(true);
    pub Versioned: s3::Bucket = s3::Bucket::new("Versioned").versioning(true).force_destroy(true);
    pub Letters: sqs::Queue<jobs::Job> = sqs::Queue::new("Letters");
}

#[derive(Clone, Debug, PartialEq)]
enum Answer {
    Done,
    Bytes(String),
    Missing,
    Keys(Vec<String>),
    Count(usize),
    MessageId,
    Refused(ErrorKind, String),
}

fn refused(code: &str) -> Answer {
    Answer::Refused(ErrorKind::Other, code.to_owned())
}

fn answer<T>(result: Result<T>, ok: impl FnOnce(T) -> Answer) -> Answer {
    match result {
        Ok(value) => ok(value),
        Err(error) => {
            let message = error.message();
            let code = message.split(':').next().unwrap_or(message);
            Answer::Refused(error.kind(), code.to_owned())
        }
    }
}

fn read(result: Result<Option<Vec<u8>>>) -> Answer {
    answer(result, |body| match body {
        Some(bytes) => Answer::Bytes(String::from_utf8_lossy(&bytes).into_owned()),
        None => Answer::Missing,
    })
}

#[derive(Clone, Copy, Debug)]
enum Tag {
    Current,
    CurrentUnquoted,
    CurrentWeak,
    CurrentInAList,
    Other,
    Any,
}

#[derive(Clone, Copy, Debug)]
enum Version {
    First,
    Latest,
    OfKey(&'static str),
    Null,
    Malformed,
}

#[derive(Clone, Debug)]
enum Call {
    Put(String, &'static str),
    PutWithOptions(&'static str, &'static str),
    Get(String),
    Range(&'static str, &'static str),
    IfMatch(&'static str, Tag),
    IfNoneMatch(&'static str, Tag),
    Conditions(&'static str, Tag, Tag),
    RangeIfMatch(&'static str, &'static str, Tag),
    Version(&'static str, Version),
    VersionRange(&'static str, Version, &'static str),
    VersionGet(&'static str, Version),
    Delete(String),
    List(&'static str),
    Versions(&'static str),
    Etag(&'static str),
}

use Call::*;

fn put(key: &str, body: &'static str) -> Call {
    Put(key.to_owned(), body)
}

fn get(key: &str) -> Call {
    Get(key.to_owned())
}

fn delete(key: &str) -> Call {
    Delete(key.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum On {
    Both,
    Plain,
    Versioned,
}

struct Case {
    on: On,
    call: Call,
    documented: Option<(Answer, &'static str)>,
}

fn both(call: Call) -> Case {
    Case {
        on: On::Both,
        call,
        documented: None,
    }
}

fn only(on: On, call: Call) -> Case {
    Case {
        on,
        call,
        documented: None,
    }
}

fn documented(call: Call, answer: Answer, page: &'static str) -> Case {
    Case {
        on: On::Both,
        call,
        documented: Some((answer, page)),
    }
}

const RANGE: &str = "https://www.rfc-editor.org/rfc/rfc9110.html#name-range";
const BYTE_RANGES: &str = "https://www.rfc-editor.org/rfc/rfc9110.html#name-byte-ranges";

fn s3_cases() -> Vec<Case> {
    let long = "k".repeat(1100);
    vec![
        both(put("note", "bread and milk")),
        both(put("empty", "")),
        both(PutWithOptions("styled", "<p>hi</p>")),
        both(put("a/1", "one")),
        both(put("a/2", "two")),
        both(put("b/1", "three")),
        both(put("ab", "beside")),
        both(put("a\u{1}b", "control")),
        both(put("a b", "space")),
        both(put("a+b", "plus")),
        both(put("a%2Bb", "percent")),
        both(put("", "x")),
        both(Put("k".repeat(1024), "longest")),
        both(Put("j".repeat(1025), "x")),
        both(Put(long.clone(), "x")),
        both(Put("é".repeat(513), "1,026 bytes")),
        both(get("note")),
        both(get("empty")),
        both(get("styled")),
        both(get("missing")),
        both(Get(long.clone())),
        both(get("")),
        both(Etag("note")),
        both(Etag("empty")),
        both(Range("note", "bytes=1-2")),
        both(Range("note", "bytes=3-")),
        both(Range("note", "bytes=-4")),
        both(Range("note", "bytes=3-100")),
        both(Range("note", "bytes=-100")),
        both(Range("note", "bytes= 1-2 ")),
        both(Range("note", " bytes=1-2")),
        both(Range("note", "bytes=100-")),
        both(Range("note", "bytes=-0")),
        both(Range("note", "bytes=5-2")),
        both(Range("note", "0-3")),
        both(Range("note", "bytes=0-0,2-3")),
        both(Range("note", "bytes=a-b")),
        both(Range("empty", "bytes=0-")),
        documented(
            Range("empty", "bytes=-1"),
            Answer::Bytes(String::new()),
            BYTE_RANGES,
        ),
        both(Range("missing", "bytes=0-1")),
        both(IfMatch("note", Tag::Current)),
        both(IfMatch("note", Tag::CurrentUnquoted)),
        both(IfMatch("note", Tag::CurrentWeak)),
        both(IfMatch("note", Tag::CurrentInAList)),
        both(IfMatch("note", Tag::Other)),
        both(IfMatch("note", Tag::Any)),
        both(IfMatch("missing", Tag::Other)),
        both(IfMatch("missing", Tag::Any)),
        both(IfNoneMatch("note", Tag::Current)),
        both(IfNoneMatch("note", Tag::CurrentUnquoted)),
        both(IfNoneMatch("note", Tag::CurrentWeak)),
        both(IfNoneMatch("note", Tag::CurrentInAList)),
        both(IfNoneMatch("note", Tag::Other)),
        both(IfNoneMatch("note", Tag::Any)),
        both(IfNoneMatch("missing", Tag::Any)),
        both(Conditions("note", Tag::Current, Tag::Current)),
        both(Conditions("note", Tag::Other, Tag::Current)),
        both(Conditions("note", Tag::Current, Tag::Other)),
        documented(
            RangeIfMatch("note", "bytes=100-", Tag::Other),
            refused("PreconditionFailed"),
            RANGE,
        ),
        both(put("note", "bread")),
        both(Version("note", Version::First)),
        both(Version("note", Version::Latest)),
        both(Version("note", Version::Null)),
        both(Version("note", Version::OfKey("a/1"))),
        both(Version("note", Version::Malformed)),
        both(Version("missing", Version::Malformed)),
        both(Version("missing", Version::OfKey("a/1"))),
        both(VersionRange("note", Version::First, "bytes=0-4")),
        both(VersionGet("note", Version::First)),
        both(VersionGet("missing", Version::OfKey("a/1"))),
        both(delete("note")),
        both(get("note")),
        both(Versions("note")),
        only(On::Versioned, Version("note", Version::Latest)),
        only(
            On::Versioned,
            VersionRange("note", Version::Latest, "bytes=0-1"),
        ),
        only(On::Versioned, VersionGet("note", Version::Latest)),
        only(On::Versioned, Version("note", Version::First)),
        both(IfMatch("note", Tag::Any)),
        both(delete("ghost")),
        both(Versions("ghost")),
        both(get("ghost")),
        both(Delete(long)),
        both(delete("")),
        both(put("note", "again")),
        both(get("note")),
        both(Versions("note")),
        both(List("")),
        both(List("a/")),
        both(List("a")),
        both(List("a\u{1}")),
        both(List("a+")),
        both(List("zzz")),
    ]
}

struct Side<B> {
    get: s3::GetObject<B>,
    version: s3::GetObjectVersion<B>,
    put: s3::PutObject<B>,
    delete: s3::DeleteObject<B>,
    list: s3::ListObjects<B>,
    store: Store,
    seen: HashMap<String, Vec<String>>,
}

enum Store {
    Live(S3, String),
    Memory(s3::Memory),
}

fn decoded(key: Option<&str>) -> String {
    let key = key.unwrap_or_default().replace('+', " ");
    percent_encoding::percent_decode_str(&key)
        .decode_utf8()
        .unwrap()
        .into_owned()
}

impl Store {
    async fn latest(&self, key: &str) -> Option<String> {
        match self {
            Store::Live(client, bucket) => {
                let page = client
                    .list_object_versions()
                    .bucket(bucket)
                    .prefix(key)
                    .encoding_type(aws_sdk_s3::types::EncodingType::Url)
                    .send()
                    .await
                    .unwrap();
                let versions = page
                    .versions()
                    .iter()
                    .map(|v| (v.key(), v.is_latest(), v.version_id()));
                let markers = page
                    .delete_markers()
                    .iter()
                    .map(|m| (m.key(), m.is_latest(), m.version_id()));
                versions
                    .chain(markers)
                    .find(|(k, latest, _)| decoded(*k) == key && *latest == Some(true))
                    .and_then(|(_, _, id)| id.map(str::to_owned))
            }
            Store::Memory(memory) => memory.versions(key).pop(),
        }
    }

    async fn count(&self, key: &str) -> usize {
        match self {
            Store::Live(client, bucket) => {
                let page = client
                    .list_object_versions()
                    .bucket(bucket)
                    .prefix(key)
                    .encoding_type(aws_sdk_s3::types::EncodingType::Url)
                    .send()
                    .await
                    .unwrap();
                page.versions()
                    .iter()
                    .filter(|v| decoded(v.key()) == key)
                    .count()
                    + page
                        .delete_markers()
                        .iter()
                        .filter(|m| decoded(m.key()) == key)
                        .count()
            }
            Store::Memory(memory) => memory.versions(key).len(),
        }
    }

    async fn etag(&self, key: &str) -> Option<String> {
        match self {
            Store::Live(client, bucket) => client
                .head_object()
                .bucket(bucket)
                .key(key)
                .send()
                .await
                .ok()
                .and_then(|head| head.e_tag().map(str::to_owned)),
            Store::Memory(memory) => memory.etag(key),
        }
    }
}

impl<B> Side<B>
where
    B: Declare<Resource = s3::Bucket> + Default + 'static,
{
    async fn live(aws: &Aws, deployment: &spelter::Deployment, id: &str) -> Self {
        let get: s3::GetObject<B> = aws.client(deployment, id).await.unwrap();
        let bucket = get.bucket().to_owned();
        Side {
            version: aws.client(deployment, id).await.unwrap(),
            put: aws.client(deployment, id).await.unwrap(),
            delete: aws.client(deployment, id).await.unwrap(),
            list: aws.client(deployment, id).await.unwrap(),
            get,
            store: Store::Live(S3::new(aws.config().await), bucket),
            seen: HashMap::new(),
        }
    }

    fn memory(memory: s3::Memory) -> Self {
        Side {
            get: s3::GetObject::memory(&memory),
            version: s3::GetObjectVersion::memory(&memory),
            put: s3::PutObject::memory(&memory),
            delete: s3::DeleteObject::memory(&memory),
            list: s3::ListObjects::memory(&memory),
            store: Store::Memory(memory),
            seen: HashMap::new(),
        }
    }

    async fn tag(&self, key: &str, tag: Tag) -> String {
        let current = self.store.etag(key).await.unwrap_or_else(|| "\"0\"".into());
        match tag {
            Tag::Current => current,
            Tag::CurrentUnquoted => current.trim_matches('"').to_owned(),
            Tag::CurrentWeak => format!("W/{current}"),
            Tag::CurrentInAList => format!("\"00000000000000000000000000000000\", {current}"),
            Tag::Other => "\"00000000000000000000000000000000\"".into(),
            Tag::Any => "*".into(),
        }
    }

    fn version(&self, key: &str, version: Version) -> String {
        let seen = |key: &str| self.seen.get(key).cloned().unwrap_or_default();
        match version {
            Version::First => seen(key).first().cloned(),
            Version::Latest => seen(key).last().cloned(),
            Version::OfKey(other) => seen(other).first().cloned(),
            Version::Null => Some("null".into()),
            Version::Malformed => Some("v99".into()),
        }
        .unwrap_or_else(|| "null".into())
    }

    async fn record(&mut self, key: &str) {
        if let Some(id) = self.store.latest(key).await {
            self.seen.entry(key.to_owned()).or_default().push(id);
        }
    }

    async fn call(&mut self, call: &Call) -> Answer {
        match call {
            Put(key, body) => {
                let done = answer(self.put.put(key, *body).await, |()| Answer::Done);
                self.record(key).await;
                done
            }
            PutWithOptions(key, body) => {
                let request = self
                    .put
                    .request(key, *body)
                    .content_type("text/html; charset=utf-8")
                    .cache_control("max-age=60")
                    .metadata("origin", "differential");
                let done = answer(request.send().await, |()| Answer::Done);
                self.record(key).await;
                done
            }
            Get(key) => read(self.get.get(key).await),
            Range(key, range) => read(self.get.request(key).range(*range).send().await),
            IfMatch(key, tag) => {
                let tag = self.tag(key, *tag).await;
                read(self.get.request(key).if_match(tag).send().await)
            }
            IfNoneMatch(key, tag) => {
                let tag = self.tag(key, *tag).await;
                read(self.get.request(key).if_none_match(tag).send().await)
            }
            Conditions(key, matching, none) => {
                let (matching, none) = (self.tag(key, *matching).await, self.tag(key, *none).await);
                let request = self.get.request(key).if_match(matching).if_none_match(none);
                read(request.send().await)
            }
            RangeIfMatch(key, range, tag) => {
                let tag = self.tag(key, *tag).await;
                read(
                    self.get
                        .request(key)
                        .range(*range)
                        .if_match(tag)
                        .send()
                        .await,
                )
            }
            Version(key, version) => {
                let id = self.version(key, *version);
                read(self.version.request(key, &id).send().await)
            }
            VersionRange(key, version, range) => {
                let id = self.version(key, *version);
                read(self.version.request(key, &id).range(*range).send().await)
            }
            VersionGet(key, version) => {
                let id = self.version(key, *version);
                read(self.version.get(key, &id).await.map(Some))
            }
            Delete(key) => {
                let done = answer(self.delete.delete(key).await, |()| Answer::Done);
                self.record(key).await;
                done
            }
            List(prefix) => answer(self.list.keys(prefix).await, Answer::Keys),
            Versions(key) => Answer::Count(self.store.count(key).await),
            Etag(key) => match self.store.etag(key).await {
                Some(tag) => Answer::Bytes(tag),
                None => Answer::Missing,
            },
        }
    }
}

async fn compare<B>(
    name: &str,
    which: On,
    live: &mut Side<B>,
    memory: &mut Side<B>,
    unverified: &mut Vec<String>,
) -> Vec<String>
where
    B: Declare<Resource = s3::Bucket> + Default + 'static,
{
    let mut differences = Vec::new();
    for case in s3_cases() {
        if case.on != On::Both && case.on != which {
            continue;
        }
        let (deployed, in_memory) = (live.call(&case.call).await, memory.call(&case.call).await);
        let shown = format!("{name} {:?}", case.call)
            .chars()
            .take(120)
            .collect::<String>();
        match case.documented {
            None if deployed != in_memory => differences.push(format!(
                "{shown}: emulator {deployed:?}, memory {in_memory:?}"
            )),
            Some((documented, page)) => {
                if in_memory != documented {
                    differences.push(format!(
                        "{shown}: documented {documented:?} ({page}), memory {in_memory:?}"
                    ));
                }
                unverified.push(format!(
                    "{shown}: emulator {deployed:?}, documented {documented:?} ({page})"
                ));
            }
            None => {}
        }
    }
    differences
}

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{prefix}-{}-{}", std::process::id(), nanos % 1_000_000)
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn buckets_and_queues_in_memory_answer_as_the_emulator_does() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let app = Stack::new(unique("differential").as_str())
        .state(MemoryState::new())
        .program(|cx| async move {
            cx.add(Plain);
            cx.add(Versioned);
            cx.add(Letters);
            Ok(spelter::Outputs::default())
        });
    let options = Options::stage("test");
    let deployment = app.deploy(&options).await.unwrap();
    let aws = Aws::from_config(config.clone());

    let mut unverified = Vec::new();
    let mut differences = compare(
        "plain",
        On::Plain,
        &mut Side::<Plain>::live(&aws, &deployment, "Plain").await,
        &mut Side::memory(s3::Memory::new()),
        &mut unverified,
    )
    .await;
    differences.extend(
        compare(
            "versioned",
            On::Versioned,
            &mut Side::<Versioned>::live(&aws, &deployment, "Versioned").await,
            &mut Side::memory(s3::Memory::versioned()),
            &mut unverified,
        )
        .await,
    );

    let live: sqs::Send<Letters> = aws.client(&deployment, "Letters").await.unwrap();
    let memory = sqs::Send::<Letters>::memory();
    let job = |body: String| jobs::Job { body };
    let largest = 1_048_576 - 11;
    let letters = [
        job("first".into()),
        job("a\u{1}b \"quoted\" \u{10000}".into()),
        job("x".repeat(largest)),
        job("x".repeat(largest + 1)),
        job("a\u{FFFE}b".into()),
        job("a\u{FFFF}b".into()),
    ];
    let mut accepted = Vec::new();
    for letter in &letters {
        let id = |id: String| {
            let shaped = id.len() == 36
                && id.char_indices().all(|(at, c)| match at {
                    8 | 13 | 18 | 23 => c == '-',
                    _ => c.is_ascii_hexdigit(),
                });
            if shaped {
                Answer::MessageId
            } else {
                Answer::Bytes(id)
            }
        };
        let (deployed, in_memory) = (
            answer(live.send(letter).await, id),
            answer(memory.send(letter).await, id),
        );
        if deployed == Answer::MessageId {
            accepted.push(letter.body.clone());
        }
        if deployed != in_memory {
            differences.push(format!(
                "sqs send of {} bytes: emulator {deployed:?}, memory {in_memory:?}",
                letter.body.len()
            ));
        }
    }
    let sqs = aws_sdk_sqs::Client::new(&config);
    let url = deployment
        .resources_of::<sqs::Queue<()>>()
        .unwrap()
        .remove("Letters")
        .unwrap()
        .url;
    let mut arrived = Vec::new();
    while arrived.len() < accepted.len() {
        let page = sqs
            .receive_message()
            .queue_url(&url)
            .max_number_of_messages(10)
            .wait_time_seconds(1)
            .send()
            .await
            .unwrap();
        for message in page.messages() {
            let job: jobs::Job = spelter::serde_json::from_str(message.body().unwrap()).unwrap();
            arrived.push(job.body);
        }
    }
    arrived.sort();
    let mut kept: Vec<String> = memory.sent().into_iter().map(|job| job.body).collect();
    kept.sort();
    if arrived != kept {
        differences.push("the queue in memory kept other messages than SQS delivered".into());
    }

    for line in &unverified {
        println!("documented, not the emulator's answer: {line}");
    }
    app.destroy(&options).await.unwrap();
    assert!(
        differences.is_empty(),
        "the forms in memory answer otherwise:\n{}",
        differences.join("\n")
    );
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_bucket_holding_keys_xml_cannot_carry_is_destroyed() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let app = Stack::new(unique("controlkeys").as_str())
        .state(MemoryState::new())
        .program(|cx| async move {
            cx.add(Versioned);
            Ok(spelter::Outputs::default())
        });
    let options = Options::stage("test");
    let deployment = app.deploy(&options).await.unwrap();
    let aws = Aws::from_config(config.clone());
    let put: s3::PutObject<Versioned> = aws.client(&deployment, "Versioned").await.unwrap();
    let delete: s3::DeleteObject<Versioned> = aws.client(&deployment, "Versioned").await.unwrap();
    let list: s3::ListObjects<Versioned> = aws.client(&deployment, "Versioned").await.unwrap();
    for key in ["a\u{1}b", "\u{1f}", "a&b<c>", "plain", "a b+c"] {
        put.put(key, "first").await.unwrap();
        put.put(key, "second").await.unwrap();
    }
    delete.delete("a\u{1}b").await.unwrap();
    assert_eq!(
        list.keys("").await.unwrap(),
        ["\u{1f}", "a b+c", "a&b<c>", "plain"]
    );
    let bucket = put.bucket().to_owned();
    app.destroy(&options)
        .await
        .expect("a bucket holding a key XML cannot carry is destroyed");
    assert!(
        S3::new(&config)
            .head_bucket()
            .bucket(&bucket)
            .send()
            .await
            .is_err(),
        "the bucket is still there"
    );
}

fn invoked(result: std::result::Result<String, InvokeError>) -> String {
    match result {
        Ok(id) => format!("Ok({})", id.len()),
        Err(error) => {
            let variant = format!("{error:?}");
            let variant = variant
                .split([' ', '(', '{'])
                .next()
                .unwrap_or_default()
                .to_owned();
            let kind = spelter::Error::from(error);
            let message: Vec<&str> = kind.message().splitn(3, ": ").take(2).collect();
            format!("{variant} {:?} {}", kind.kind(), message.join(": "))
        }
    }
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn invoke_in_memory_answers_as_a_deployed_call_does() {
    use spelter_aws::lambda::testing::LocalStack;

    let config = spelter_aws::emulator::config().await.unwrap();
    let app = Stack::new("jobs").program(jobs::stack);
    let binary = std::env::var_os("SPELTER_TEST_BOOTSTRAP")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_jobs").into());
    let local = LocalStack::start(&app, "differential_dev", binary)
        .await
        .unwrap();
    let through = Aws::from_config(
        config
            .to_builder()
            .endpoint_url(local.invoke_endpoint())
            .build(),
    );
    let live: lambda::Invoke<jobs::Publish> =
        through.client(&local.deployment, "Publish").await.unwrap();
    let deps = std::sync::Arc::new(jobs::PublishDeps {
        jobs: sqs::Send::memory(),
    });
    let memory = lambda::Invoke::<jobs::Publish>::answering(move |job| {
        let deps = deps.clone();
        async move { jobs::publish(&deps, job).await }
    });
    let calls = [
        jobs::Job {
            body: "first".into(),
        },
        jobs::Job {
            body: "a\u{FFFE}b".into(),
        },
        jobs::Job {
            body: "x".repeat(6 * 1024 * 1024),
        },
    ];
    let mut differences = Vec::new();
    for job in &calls {
        let (deployed, in_memory) = (
            invoked(live.invoke(job).await),
            invoked(memory.invoke(job).await),
        );
        if deployed != in_memory {
            differences.push(format!(
                "invoke with {} bytes: deployed {deployed}, memory {in_memory}",
                job.body.len()
            ));
        }
    }
    assert!(
        differences.is_empty(),
        "Invoke in memory answers otherwise:\n{}",
        differences.join("\n")
    );
}
