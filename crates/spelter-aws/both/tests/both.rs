use std::path::Path;

use serde_json::json;
use spelter::{Action, MemoryState, Options, Stack};
use spelter_aws::Aws;
use spelter_cloudflare::Cloudflare;
use spelter_cloudflare::simulator::{self, ACCOUNT};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CALLER: &str = "<GetCallerIdentityResponse><GetCallerIdentityResult><Arn>arn:aws:iam::123456789012:user/test</Arn><UserId>AIDA</UserId><Account>123456789012</Account></GetCallerIdentityResult></GetCallerIdentityResponse>";

async fn empty_aws() -> (MockServer, Aws) {
    let server = MockServer::start().await;
    let answer = |request: &Request| {
        let body = String::from_utf8_lossy(&request.body);
        let target = request.headers.get("x-amz-target");
        let target = target.map_or("", |target| target.to_str().unwrap());
        if body.contains("GetCallerIdentity") {
            ResponseTemplate::new(200).set_body_raw(CALLER, "text/xml")
        } else if target.ends_with("DescribeLogGroups") {
            ResponseTemplate::new(200).set_body_json(json!({"logGroups": []}))
        } else if request.url.path().ends_with("/event-source-mappings") {
            ResponseTemplate::new(200).set_body_json(json!({"EventSourceMappings": []}))
        } else {
            ResponseTemplate::new(404)
        }
    };
    Mock::given(any()).respond_with(answer).mount(&server).await;
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region("eu-north-1")
        .endpoint_url(server.uri())
        .credentials_provider(aws_credential_types::Credentials::for_tests())
        .load()
        .await;
    (server, Aws::from_config(config))
}

fn module(program: &str) -> Vec<u8> {
    let name = Path::new(program).file_name().unwrap();
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&out);
    let built = std::process::Command::new(program)
        .args(["build", "--out"])
        .arg(&out)
        .env_remove("SPELTER_WORKER_BIN")
        .status()
        .unwrap();
    assert!(built.success(), "{program}");
    std::fs::read(out.join("index_bg.wasm")).unwrap()
}

#[tokio::test]
#[ignore = "scripts/check core"]
async fn a_program_with_a_lambda_and_a_worker_builds_and_plans_both() {
    let executable = Path::new(env!("CARGO_TARGET_TMPDIR")).join("bootstrap");
    let elf = [&b"\x7fELF\x02\x01\x01"[..], &[0; 11], &[62, 0], &[0; 44]].concat();
    std::fs::write(&executable, elf).unwrap();
    // SAFETY: the only test in this binary; nothing else reads the
    // environment while it is set.
    unsafe {
        std::env::set_var("SPELTER_WORKER_BIN", "both-clouds");
        std::env::set_var("BOTH_CLOUDS_EXECUTABLE", &executable);
        std::env::set_var("BOTH_CLOUDS_UPLOAD_TOKEN", "token");
    }
    let (_aws, amazon) = empty_aws().await;
    let (cloudflare, _account) = simulator::account().await;
    let app = Stack::new("both-clouds")
        .state_key(spelter::Secret::new([7; 32]))
        .provide(amazon)
        .provide(Cloudflare::mock(cloudflare.uri()).account(ACCOUNT))
        .state(MemoryState::new())
        .program(both_clouds::stack);
    let plan = app.plan(&Options::stage("prod")).await.unwrap();
    for id in [
        "Photos", "Uploaded", "Upload", "Consume", "Resize", "Pages", "Front",
    ] {
        assert_eq!(plan.change(id).unwrap().action, Action::Create, "{id}");
    }

    let both = module(env!("CARGO_BIN_EXE_both-clouds"));
    let alone = module(env!("CARGO_BIN_EXE_front-alone"));
    let (with, without) = (both.len(), alone.len());
    assert!(
        with < without + 60_000,
        "{with} bytes with the Lambdas, {without} without"
    );
    for name in [
        "s3:GetObject",
        "sqs:SendMessage",
        "a photo needs the token",
        "image/png",
    ] {
        let carried = both
            .windows(name.len())
            .any(|bytes| bytes == name.as_bytes());
        assert!(!carried, "the Worker's module carries {name:?}");
    }
}
