use std::sync::{Arc, Mutex};

use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_credential_types::{Credentials, provider::SharedCredentialsProvider};
use aws_smithy_eventstream::frame::write_message_to;
use aws_smithy_types::event_stream::{Header, HeaderValue, Message as Frame};
use bytes::Bytes;
use spelter::ErrorKind;
use spelter::futures::{StreamExt, stream};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

use super::*;

spelter::declare! {
    pub Nova: Model = Model::new("Nova", "amazon.nova-micro-v1:0");
}

const RECORDED: &[u8] = include_bytes!("tests/stream.bin");

async fn read(parts: Vec<Vec<u8>>) -> Vec<Result<Piece>> {
    let parts = parts.into_iter().map(|part| Ok(Bytes::from(part)));
    wire::pieces(stream::iter(parts).boxed()).collect().await
}

fn frame(headers: &[(&str, HeaderValue)], body: &str) -> Vec<u8> {
    let headers = headers
        .iter()
        .map(|(name, value)| Header::new((*name).to_owned(), value.clone()));
    let frame = headers.fold(Frame::new(body.to_owned()), Frame::add_header);
    let mut bytes = Vec::new();
    write_message_to(&frame, &mut bytes).unwrap();
    bytes
}

fn text(value: &str) -> HeaderValue {
    HeaderValue::String(value.to_owned().into())
}

fn event(name: &str, body: &str) -> Vec<u8> {
    frame(
        &[
            (":event-type", text(name)),
            (":message-type", text("event")),
        ],
        body,
    )
}

#[tokio::test]
async fn a_recorded_answer_reads_the_same_however_it_arrives() {
    let whole = read(vec![RECORDED.to_vec()]).await;
    let whole: Vec<Piece> = whole.into_iter().collect::<Result<_>>().unwrap();
    let events: Vec<&str> = whole.iter().map(|piece| piece.event.as_str()).collect();
    let deltas = ["contentBlockDelta"; 3];
    assert_eq!(events[0], "messageStart");
    assert_eq!(events[1..4], deltas);
    assert_eq!(events[4..], ["contentBlockStop", "messageStop", "metadata"]);
    let said: String = whole.iter().filter_map(Piece::text).collect();
    assert_eq!(said, "Hello! It's");
    assert_eq!(whole[5].stop_reason(), Some("max_tokens"));
    let usage = whole[6].usage().unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (3, 5));

    for size in [1, 2, 3, 7, 100, 187, 1000] {
        let parts = RECORDED.chunks(size).map(<[u8]>::to_vec).collect();
        let parts: Result<Vec<Piece>> = read(parts).await.into_iter().collect();
        assert_eq!(parts.unwrap(), whole, "{size}");
    }
    for end in 0..RECORDED.len() {
        let mut cut = read(vec![RECORDED[..end].to_vec()]).await;
        let last = cut.pop();
        assert!(cut.iter().all(Result::is_ok));
        match last {
            Some(Err(error)) => assert_eq!(error.kind(), ErrorKind::NotReady, "{end}"),
            last => assert_eq!(last.unwrap().unwrap().event, "messageStop", "{end}"),
        }
    }
}

#[tokio::test]
async fn a_connection_that_is_lost_can_be_tried_again() {
    let lost = Err(Error::msg("Network connection lost."));
    let parts = [Ok(Bytes::from_static(&RECORDED[..300])), lost];
    let mut said: Vec<_> = wire::pieces(stream::iter(parts).boxed()).collect().await;
    let error = said.pop().unwrap().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotReady);
    let why = "the model's answer broke off: Network connection lost.";
    assert_eq!(error.to_string(), why);
}

#[tokio::test]
async fn what_amazons_encoder_writes_is_read() {
    let headers = [
        ("yes", HeaderValue::Bool(true)),
        ("byte", HeaderValue::Byte(1)),
        ("short", HeaderValue::Int16(1)),
        ("int", HeaderValue::Int32(1)),
        ("long", HeaderValue::Int64(1)),
        ("bytes", HeaderValue::ByteArray(Bytes::from_static(b"ab"))),
        ("id", HeaderValue::Uuid(1)),
        (":event-type", text("contentBlockDelta")),
    ];
    let hello = frame(&headers, r#"{"delta":{"text":"h\u00e9"}}"#);
    let stop = event("messageStop", r#"{"stopReason":"end_turn"}"#);
    let read = read(vec![[hello, stop].concat()]).await;
    let read: Vec<Piece> = read.into_iter().collect::<Result<_>>().unwrap();
    assert_eq!(read[0].text(), Some("h\u{e9}"));
    assert_eq!(read.len(), 2);
}

#[tokio::test]
async fn an_error_in_a_stream_ends_it() {
    let hello = event("contentBlockDelta", r#"{"delta":{"text":"hi"}}"#);
    for (code, kind) in [
        ("throttlingException", ErrorKind::NotReady),
        ("serviceUnavailableException", ErrorKind::NotReady),
        ("internalServerException", ErrorKind::NotReady),
        ("validationException", ErrorKind::Invalid),
        ("modelStreamErrorException", ErrorKind::Other),
    ] {
        let headers = [
            (":exception-type", text(code)),
            (":message-type", text("exception")),
        ];
        let refusal = frame(&headers, r#"{"message":"no"}"#);
        let mut said = read(vec![hello.clone(), refusal, hello.clone()]).await;
        let error = said.pop().unwrap().unwrap_err();
        assert_eq!((error.kind(), said.len()), (kind, 1), "{code}");
        assert_eq!(error.to_string(), format!("{code}: no"));
    }
    let headers = [
        (":message-type", text("error")),
        (":error-code", text("Broken")),
        (":error-message", text("why")),
    ];
    let error = read(vec![frame(&headers, "")]).await.pop().unwrap();
    assert_eq!(error.unwrap_err().to_string(), "Broken: why");
}

#[tokio::test]
async fn what_is_no_event_stream_is_refused_before_it_is_held() {
    let summed = |mut bytes: Vec<u8>, upto: usize| {
        let sum = wire::sum(&bytes[..upto]).to_be_bytes();
        bytes[upto..upto + 4].copy_from_slice(&sum);
        bytes
    };
    let written = event("a", "{}");
    let changed = |at: usize, to: u8| {
        let mut bytes = written.clone();
        bytes[at] = to;
        let end = bytes.len() - 4;
        summed(bytes, end)
    };
    let prelude = |length: u32, headers: u32| {
        let lengths = [length.to_be_bytes(), headers.to_be_bytes(), [0; 4]].concat();
        summed(lengths, 8)
    };
    for bytes in [
        b"<html>an error page</html>".to_vec(),
        vec![0; 12],
        prelude(16, 1),
        prelude(u32::MAX, 0),
        changed(12, 200),
        changed(12 + 1 + ":event-type".len(), 11),
    ] {
        let error = read(vec![bytes]).await.pop().unwrap().unwrap_err();
        assert!(error.to_string().contains("not a sound"), "{error}");
    }
}

#[tokio::test]
async fn an_answer_with_any_bit_changed_is_not_read_to_its_end() {
    let whole = read(vec![RECORDED.to_vec()]).await;
    let whole: Vec<Piece> = whole.into_iter().map(Result::unwrap).collect();
    for at in 0..RECORDED.len() {
        let mut bytes = RECORDED.to_vec();
        bytes[at] ^= 1 << (at % 8);
        let mut read = read(vec![bytes]).await;
        assert!(read.pop().unwrap().is_err(), "{at}");
        let before = read.into_iter().map(Result::unwrap);
        assert!(before.zip(&whole).all(|(read, sent)| read == *sent), "{at}");
    }
}

const CALLER: &str = "<GetCallerIdentityResponse><GetCallerIdentityResult><Arn>arn:aws:iam::123456789012:user/test</Arn><UserId>AIDA</UserId><Account>123456789012</Account></GetCallerIdentityResult></GetCallerIdentityResponse>";

#[derive(Clone, Default)]
struct Amazon(Arc<Mutex<Vec<String>>>);

impl Amazon {
    async fn answering(
        &self,
        answer: impl Fn(&str, usize) -> ResponseTemplate + Send + Sync + 'static,
    ) -> (MockServer, SdkConfig) {
        let server = MockServer::start().await;
        let asked = self.0.clone();
        let respond = move |request: &wiremock::Request| {
            if request.url.path() == "/" {
                return ResponseTemplate::new(200).set_body_raw(CALLER, "text/xml");
            }
            let headers = &request.headers;
            let signed = headers["authorization"].to_str().unwrap();
            assert!(
                signed.contains("/eu-north-1/bedrock/aws4_request"),
                "{signed}"
            );
            assert_eq!(headers["x-amz-security-token"], "session");
            let path = request.url.path().to_owned();
            let mut asked = asked.lock().unwrap();
            asked.push(format!("{} {path}", request.method));
            answer(&path, asked.len())
        };
        Mock::given(any())
            .respond_with(respond)
            .mount(&server)
            .await;
        let session = Some("session".to_owned());
        let credentials = Credentials::new("key", "secret", session, None, "test");
        let config = SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("eu-north-1"))
            .credentials_provider(SharedCredentialsProvider::new(credentials))
            .endpoint_url(server.uri())
            .build();
        (server, config)
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

async fn in_a_function(config: &SdkConfig) -> Converse<Nova> {
    let env = Env::new(config.clone(), Default::default());
    let model = "eu.amazon.nova-micro-v1:0".to_owned();
    <Converse<Nova> as Bindings<Function>>::connect(model, &env)
        .await
        .unwrap()
}

const ANSWER: &str = r#"{"metrics":{"latencyMs":1},"output":{"message":{"content":[{"reasoningContent":{}},{"text":"Hello! "},{"text":"It's"}],"role":"assistant"}},"stopReason":"max_tokens","usage":{"inputTokens":3,"outputTokens":5,"totalTokens":8}}"#;

#[tokio::test]
async fn a_function_asks_and_tries_again_until_the_first_byte() {
    let amazon = Amazon::default();
    let busy = r#"{"message":"busy"}"#;
    let (server, config) = amazon
        .answering(move |path, asked| match (path.ends_with("stream"), asked) {
            (_, 1) => ResponseTemplate::new(503).set_body_string(busy),
            (false, _) => ResponseTemplate::new(200).set_body_string(ANSWER),
            (true, _) => ResponseTemplate::new(200).set_body_bytes(&RECORDED[..900]),
        })
        .await;
    let nova = in_a_function(&config).await;
    let messages = [
        Message::System("Be short."),
        Message::User("Hi"),
        Message::Assistant("Yes?"),
        Message::User("Hello"),
    ];
    let answer = nova.chat(&messages).await.unwrap();
    assert_eq!(answer.text(), "Hello! It's");
    assert_eq!(answer.message()["role"], "assistant");
    assert_eq!(answer.stop_reason(), "max_tokens");
    assert_eq!(answer.usage().output_tokens, 5);
    let path = "POST /model/eu.amazon.nova-micro-v1%3A0/converse";
    assert_eq!(amazon.asked(), [path; 2]);
    let sent = server.received_requests().await.unwrap();
    let turn = |role: &str, text: &str| json!({"role": role, "content": [{"text": text}]});
    let turns = [
        turn("user", "Hi"),
        turn("assistant", "Yes?"),
        turn("user", "Hello"),
    ];
    let sent: Value = serde_json::from_slice(&sent[1].body).unwrap();
    assert_eq!(
        sent,
        json!({"system": [{"text": "Be short."}], "messages": turns})
    );

    let mut pieces = nova.stream(&messages).await.unwrap();
    let mut said = String::new();
    let broke = loop {
        match pieces.next().await.unwrap() {
            Ok(piece) => said.extend(piece.text().map(str::to_owned)),
            Err(error) => break error,
        }
    };
    assert_eq!(
        (said.as_str(), broke.kind()),
        ("Hello! It's", ErrorKind::NotReady)
    );
    assert!(pieces.next().await.is_none());
    assert_eq!(
        amazon.asked(),
        [format!("{path}-stream"), format!("{path}-stream")]
    );
}

#[tokio::test]
async fn a_refusal_says_what_bedrock_says() {
    let amazon = Amazon::default();
    let (_server, config) = amazon
        .answering(|_, _| {
            ResponseTemplate::new(403)
                .insert_header("x-amzn-errortype", "AccessDeniedException:http://x")
                .set_body_string(r#"{"message":"You don't have access"}"#)
        })
        .await;
    let nova = in_a_function(&config).await;
    let said = "AccessDeniedException: You don't have access";
    let refused = nova.chat(&[Message::User("Hi")]).await.unwrap_err();
    assert_eq!(refused.to_string(), said);
    let refused = nova.stream(&[Message::User("Hi")]).await.err().unwrap();
    assert_eq!(refused.to_string(), said);
    assert_eq!(amazon.asked().len(), 2);
}

#[tokio::test]
async fn an_empty_answer_is_an_error_and_no_panic() {
    let amazon = Amazon::default();
    let (_server, config) = amazon.answering(|_, _| ResponseTemplate::new(200)).await;
    let nova = in_a_function(&config).await;
    nova.chat(&[Message::User("Hi")]).await.unwrap_err();
    let mut pieces = nova.stream(&[Message::User("Hi")]).await.unwrap();
    let error = pieces.next().await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "the model's answer broke off");
}

const EU: [&str; 3] = [
    "arn:aws:bedrock:eu-north-1:123456789012:inference-profile/eu.amazon.nova-micro-v1:0",
    "arn:aws:bedrock:eu-north-1::foundation-model/amazon.nova-micro-v1:0",
    "arn:aws:bedrock:eu-west-1::foundation-model/amazon.nova-micro-v1:0",
];
const GLOBAL: [&str; 3] = [
    "arn:aws:bedrock:eu-north-1:123456789012:inference-profile/global.amazon.nova-micro-v1:0",
    "arn:aws:bedrock:::foundation-model/amazon.nova-micro-v1:0",
    "arn:aws:bedrock:eu-north-1::foundation-model/amazon.nova-micro-v1:0",
];

fn profile(arns: &[&str]) -> Value {
    let models: Vec<Value> = arns[1..]
        .iter()
        .map(|arn| json!({ "modelArn": arn }))
        .collect();
    json!({
        "inferenceProfileId": arns[0].rsplit('/').next(),
        "inferenceProfileArn": arns[0],
        "models": models,
    })
}

async fn looked_up(
    model: Model,
    types: &'static [&'static str],
    ways: Vec<Value>,
    terms: &'static str,
) -> std::result::Result<Vec<String>, String> {
    let amazon = Amazon::default();
    let respond = move |path: &str, _| {
        let (kind, named) = path[1..].split_once('/').unwrap_or((&path[1..], ""));
        let answer = match kind {
            "inference-profiles" => json!({ "inferenceProfileSummaries": ways }),
            _ if named != "amazon.nova-micro-v1%3A0" => {
                let said = r#"{"message":"The provided model identifier is invalid."}"#;
                return ResponseTemplate::new(400)
                    .insert_header("x-amzn-errortype", "ValidationException")
                    .set_body_string(said);
            }
            "foundation-models" => json!({ "modelDetails": {
                "modelArn": EU[1],
                "inferenceTypesSupported": types,
            } }),
            _ if terms == "DENIED" => return ResponseTemplate::new(403),
            _ => json!({ "agreementAvailability": { "status": terms } }),
        };
        ResponseTemplate::new(200).set_body_json(answer)
    };
    let (_server, config) = amazon.answering(respond).await;
    let app = Stack::new("test")
        .provide(Aws::from_config(config))
        .state(spelter::MemoryState::new())
        .program(move |cx| {
            let model = model.clone();
            async move {
                let model = cx.lookup(model);
                Ok(outputs! { id: model.id, arns: model.arns })
            }
        });
    let options = spelter::Options {
        stage: Some("test".to_owned()),
        ..Default::default()
    };
    let plan = app
        .plan(&options)
        .await
        .map_err(|error| error.to_string())?;
    let change = &plan.changes[0];
    let lines = change.lines.iter().map(|line| line.text(change.action));
    Ok(lines.collect())
}

#[tokio::test]
async fn a_local_function_starts_without_asking_bedrock() {
    let amazon = Amazon::default();
    let (_server, config) = amazon.answering(|_, _| ResponseTemplate::new(500)).await;
    let props = ModelProps {
        model: "amazon.nova-micro-v1:0".to_owned(),
        through: None,
    };
    let identity = spelter::Identity {
        stack: "test",
        stage: "dev",
        id: "Nova",
        instance: "lookup",
        naming_id: None,
    };
    let request = spelter::Observe {
        identity,
        props: &props,
        attrs: None,
    };
    let found = spelter::Provider::<Model>::observe(&Aws::for_dev(config), request).await;
    assert_eq!(found.unwrap().unwrap().attrs.arns, [EU[1]]);
    assert!(amazon.asked().is_empty());
}

fn nova() -> Model {
    Model::new("Nova", "amazon.nova-micro-v1:0")
}

#[tokio::test]
async fn a_model_is_reached_by_the_narrowest_way() {
    let profiled = &["INFERENCE_PROFILE"][..];
    let ways = || vec![profile(&GLOBAL), profile(&EU)];
    let found = looked_up(nova(), profiled, ways(), "AVAILABLE").await;
    assert_eq!(found.unwrap(), ["answered in eu-north-1, eu-west-1"]);
    let here = &["ON_DEMAND", "INFERENCE_PROFILE"][..];
    let found = looked_up(nova(), here, ways(), "AVAILABLE").await;
    assert_eq!(found.unwrap(), [""; 0]);
    let global = nova().through("global");
    let found = looked_up(global, here, ways(), "AVAILABLE").await;
    assert_eq!(found.unwrap(), ["any commercial AWS region may answer"]);
    let elsewhere = vec![profile(&[EU[0], EU[2]])];
    let found = looked_up(nova(), profiled, elsewhere, "AVAILABLE").await;
    assert_eq!(found.unwrap(), ["answered in eu-west-1"]);
}

#[tokio::test]
async fn a_model_without_one_way_near_the_region_is_refused_with_the_choices() {
    let profiled = &["INFERENCE_PROFILE"][..];
    let alone = vec![profile(&GLOBAL)];
    let said =
        "choose which regions may answer for amazon.nova-micro-v1:0: from eu-north-1 there is";
    for model in [nova(), nova().through("eu")] {
        let refused = looked_up(model, profiled, alone.clone(), "AVAILABLE").await;
        let refused = refused.unwrap_err();
        assert!(
            refused.ends_with(&format!("{said} `.through(\"global\")`")),
            "{refused}"
        );
    }
    let other = EU.map(|arn| arn.replace("/eu.", "/ca."));
    let two = vec![profile(&EU), profile(&other.each_ref().map(String::as_str))];
    let refused = looked_up(nova(), profiled, two, "AVAILABLE").await;
    let refused = refused.unwrap_err();
    assert!(
        refused.ends_with("`.through(\"eu\")` or `.through(\"ca\")`"),
        "{refused}"
    );
    let refused = looked_up(nova(), profiled, Vec::new(), "AVAILABLE").await;
    assert!(refused.unwrap_err().contains("does not answer for"));
    let named = Model::new("Nova", "eu.amazon.nova-micro-v1:0");
    let refused = looked_up(named, profiled, vec![profile(&EU)], "AVAILABLE").await;
    let refused = refused.unwrap_err();
    assert!(refused.contains("without `eu.` or `global.`"), "{refused}");
}

#[tokio::test]
async fn a_plan_says_when_nobody_has_accepted_the_terms() {
    let here = &["ON_DEMAND"][..];
    for (status, said) in [
        ("NOT_AVAILABLE", "nobody has accepted the terms"),
        ("PENDING", "is AVAILABLE, and it is PENDING"),
        ("DENIED", "could not see whether this account has accepted"),
    ] {
        let notes = looked_up(nova(), here, Vec::new(), status).await.unwrap();
        assert!(notes.len() == 1 && notes[0].contains(said), "{notes:?}");
    }
}

#[tokio::test]
async fn a_native_test_can_say_what_a_model_can() {
    let ask = [Message::User("Hi")];
    let answering = |reply: fn() -> Result<Reply>| Converse::<Nova>::answering(move |_| reply());
    let stopped = answering(|| Ok(Reply::pieces(["no"]).stopping("content_filtered")));
    let answer = stopped.chat(&ask).await.unwrap();
    assert_eq!(
        (answer.text().as_str(), answer.stop_reason()),
        ("no", "content_filtered")
    );
    let mut pieces = stopped.stream(&ask).await.unwrap();
    let mut last = None;
    while let Some(piece) = pieces.next().await {
        last = piece.unwrap().stop_reason().map(str::to_owned).or(last);
    }
    assert_eq!(last.as_deref(), Some("content_filtered"));

    let broken = answering(|| Ok(Reply::pieces(["a", "b"]).breaking(Error::not_ready("lost"))));
    assert!(broken.chat(&ask).await.is_err());
    let texts: Vec<_> = broken.stream(&ask).await.unwrap().text().collect().await;
    assert_eq!(texts.iter().filter(|text| text.is_ok()).count(), 2);
    assert!(texts[2].is_err() && texts.len() == 3);

    let refused = answering(|| Err(Error::msg("AccessDeniedException")));
    assert!(refused.stream(&ask).await.is_err());

    let tool = json!({ "toolUse": { "toolUseId": "1", "name": "weather", "input": {} } });
    let calls = Converse::<Nova>::answering(move |_| Ok(Reply::blocks(vec![tool.clone()])));
    let answer = calls
        .converse(json!({ "messages": [], "toolConfig": {} }))
        .await
        .unwrap();
    assert_eq!(answer.stop_reason(), "tool_use");
    assert_eq!(answer.message()["content"][0]["toolUse"]["name"], "weather");
}

#[cfg(feature = "cloudflare")]
#[test]
fn a_turn_said_to_workers_ai_is_one_for_bedrock() {
    let turns: [Message; 1] = [spelter_cloudflare::ai::Message::User("Hi")];
    assert_eq!(
        said(&turns)["messages"][0]["content"],
        json!([{ "text": "Hi" }])
    );
}
