use std::collections::HashMap;

use serde_json::json;
use spelter::prelude::*;
mod common;
use spelter::Options;
use spelter_aws::lambda;

vars! {
    pub MaxNoteBytes: usize = 4096;
    pub Title: String = |stack| format!("Notes ({})", stack.stage);
}

spelter::secret! {
    pub WriteToken = "SPELTER_VALUES_WRITE_TOKEN";
}

#[derive(Bindings)]
pub struct ApiDeps {
    max_note_bytes: Var<MaxNoteBytes>,
    title: Var<Title>,
    token: SecretValue<WriteToken>,
}

async fn serve(deps: &ApiDeps, _: lambda::Request) -> Result<String> {
    Ok(format!(
        "{} {} {}",
        *deps.title,
        *deps.max_note_bytes,
        deps.token.expose().len()
    ))
}

async fn document(program: fn(Scope) -> Result<()>) -> Result<serde_json::Value> {
    let app = common::keyed("values").program(move |cx| async move {
        program(cx)?;
        Ok(Outputs::default())
    });
    Ok(app.document(&Options::stage("test")).await?.write())
}

fn given(document: &serde_json::Value, id: &str) -> serde_json::Value {
    document["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| resource["id"] == id)
        .unwrap()["given"]
        .clone()
}

#[tokio::test]
async fn a_variable_is_an_environment_variable_and_a_secret_is_wired_by_name() {
    let document = document(|cx| {
        cx.add(lambda::Function::new("Api").handler(serve));
        Ok(())
    })
    .await
    .unwrap();
    let given = given(&document, "Api");
    assert_eq!(given["max_note_bytes"]["capability"], "AWS.Lambda.Variable");
    assert_eq!(
        given["max_note_bytes"]["allow"],
        json!([{"variable": "MAX_NOTE_BYTES", "value": "4096"}])
    );
    assert_eq!(given["max_note_bytes"]["wiring"], "MAX_NOTE_BYTES");
    assert_eq!(
        given["title"]["allow"],
        json!([{"variable": "TITLE", "value": "Notes (test)"}])
    );
    assert_eq!(given["token"]["allow"], json!([]));
    assert_eq!(
        given["token"]["wiring"],
        json!({"$secret": "SPELTER_VALUES_WRITE_TOKEN"})
    );
}

#[derive(Bindings)]
pub struct LimitDeps {
    max_note_bytes: Var<MaxNoteBytes>,
}

#[tokio::test]
async fn a_cold_start_reads_the_variable_from_the_environment() {
    let config = aws_config::SdkConfig::builder().build();
    let environment = |entries: &[(&str, &str)]| -> HashMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    };
    let wiring = r#"{"max_note_bytes":"MAX_NOTE_BYTES"}"#;
    let started: LimitDeps = lambda::testing::cold_start(
        &config,
        &environment(&[("SPELTER_WIRING", wiring), ("MAX_NOTE_BYTES", "8192")]),
    )
    .await
    .unwrap();
    assert_eq!(*started.max_note_bytes, 8192);

    let missing = lambda::testing::cold_start::<LimitDeps>(
        &config,
        &environment(&[("SPELTER_WIRING", wiring)]),
    )
    .await
    .err()
    .unwrap();
    assert!(
        missing
            .to_string()
            .contains("the environment variable MAX_NOTE_BYTES is not set"),
        "{missing}"
    );
    let wrong = lambda::testing::cold_start::<LimitDeps>(
        &config,
        &environment(&[("SPELTER_WIRING", wiring), ("MAX_NOTE_BYTES", "many")]),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        wrong.to_string(),
        "the variable MAX_NOTE_BYTES is not a usize"
    );
}

vars! {
    pub AwsRegion: String = "elsewhere";
}

#[derive(Bindings)]
pub struct RegionDeps {
    region: Var<AwsRegion>,
}

async fn region(deps: &RegionDeps, _: String) -> Result<String> {
    Ok(deps.region.to_string())
}

#[tokio::test]
async fn a_variable_named_like_lambdas_own_is_refused() {
    let error = document(|cx| {
        cx.add(lambda::Function::new("Region").handler(region));
        Ok(())
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("the variable AwsRegion is the environment variable AWS_REGION, and Lambda reserves AWS_REGION and sets it itself"),
        "{error}"
    );
}

vars! {
    pub Path: String = "/opt/bin";
    pub LdPreload: String = "/tmp/x.so";
}

#[derive(Bindings)]
#[allow(dead_code)]
pub struct PathDeps {
    path: Var<Path>,
}

#[derive(Bindings)]
#[allow(dead_code)]
pub struct PreloadDeps {
    preload: Var<LdPreload>,
}

async fn path(_: &PathDeps, _: String) -> Result<String> {
    Ok(String::new())
}

async fn preload(_: &PreloadDeps, _: String) -> Result<String> {
    Ok(String::new())
}

#[tokio::test]
async fn a_variable_named_like_one_the_runtime_reads_is_refused() {
    let error = document(|cx| {
        cx.add(lambda::Function::new("Path").handler(path));
        Ok(())
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("the variable Path is the environment variable PATH, and PATH configures the runtime. Rename the variable or set it explicitly with Function::env"),
        "{error}"
    );
    let error = document(|cx| {
        cx.add(lambda::Function::new("Preload").handler(preload));
        Ok(())
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("LD_PRELOAD"), "{error}");
}

vars! {
    pub RustLog: String = "debug";
    pub SslCertFile: String = "/tmp/ca.pem";
    pub AwsXrayContextMissing: String = "IGNORE_ERROR";
    pub LambdaStage: String = "blue";
}

#[derive(Bindings)]
#[allow(dead_code)]
pub struct RustLogDeps {
    value: Var<RustLog>,
}

async fn rust_log(_: &RustLogDeps, _: String) -> Result<String> {
    Ok(String::new())
}

#[derive(Bindings)]
#[allow(dead_code)]
pub struct CertDeps {
    value: Var<SslCertFile>,
}

async fn cert(_: &CertDeps, _: String) -> Result<String> {
    Ok(String::new())
}

#[derive(Bindings)]
#[allow(dead_code)]
pub struct XrayDeps {
    value: Var<AwsXrayContextMissing>,
}

async fn xray(_: &XrayDeps, _: String) -> Result<String> {
    Ok(String::new())
}

#[derive(Bindings)]
#[allow(dead_code)]
pub struct StageDeps {
    value: Var<LambdaStage>,
}

async fn stage(_: &StageDeps, _: String) -> Result<String> {
    Ok(String::new())
}

#[tokio::test]
async fn a_variable_the_process_reads_is_refused_and_function_env_is_named() {
    for (function, name) in [
        (
            (|cx: Scope| {
                cx.add(lambda::Function::new("Log").handler(rust_log));
                Ok(())
            }) as fn(Scope) -> Result<()>,
            "RUST_LOG",
        ),
        (
            |cx| {
                cx.add(lambda::Function::new("Cert").handler(cert));
                Ok(())
            },
            "SSL_CERT_FILE",
        ),
        (
            |cx| {
                cx.add(lambda::Function::new("Xray").handler(xray));
                Ok(())
            },
            "AWS_XRAY_CONTEXT_MISSING",
        ),
    ] {
        let error = document(function).await.unwrap_err().to_string();
        assert!(
            error.contains(&format!(
                "is the environment variable {name}, and {name} configures the runtime. Rename the variable or set it explicitly with Function::env"
            )),
            "{error}"
        );
    }
    let document = document(|cx| {
        cx.add(lambda::Function::new("Stage").handler(stage));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        given(&document, "Stage")["value"]["allow"][0]["variable"],
        "LAMBDA_STAGE"
    );
}

#[tokio::test]
async fn function_env_takes_what_aws_does_not_reserve() {
    let set = |name: &'static str| async move {
        document(match name {
            "AWS_XRAY_CONTEXT_MISSING" => |cx| {
                cx.add(
                    lambda::Function::new("Api")
                        .handler(serve)
                        .env([("AWS_XRAY_CONTEXT_MISSING", "IGNORE_ERROR")]),
                );
                Ok(())
            },
            "RUST_LOG" => |cx| {
                cx.add(
                    lambda::Function::new("Api")
                        .handler(serve)
                        .env([("RUST_LOG", "debug")]),
                );
                Ok(())
            },
            "AWS_LAMBDA_RUNTIME_API" => |cx| {
                cx.add(
                    lambda::Function::new("Api")
                        .handler(serve)
                        .env([("AWS_LAMBDA_RUNTIME_API", "127.0.0.1:1")]),
                );
                Ok(())
            },
            "SPELTER_STAGE" => |cx| {
                cx.add(
                    lambda::Function::new("Api")
                        .handler(serve)
                        .env([("SPELTER_STAGE", "x")]),
                );
                Ok(())
            },
            "1ST" => |cx| {
                cx.add(
                    lambda::Function::new("Api")
                        .handler(serve)
                        .env([("1ST", "x")]),
                );
                Ok(())
            },
            "A-B" => |cx| {
                cx.add(
                    lambda::Function::new("Api")
                        .handler(serve)
                        .env([("A-B", "x")]),
                );
                Ok(())
            },
            _ => |cx| {
                cx.add(
                    lambda::Function::new("Api")
                        .handler(serve)
                        .env([("X", "x")]),
                );
                Ok(())
            },
        })
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
    };
    set("AWS_XRAY_CONTEXT_MISSING").await.unwrap();
    set("RUST_LOG").await.unwrap();
    let refused = set("AWS_LAMBDA_RUNTIME_API").await.unwrap_err();
    assert!(
        refused.contains(
            "Function::env sets AWS_LAMBDA_RUNTIME_API, and Lambda reserves AWS_LAMBDA_RUNTIME_API"
        ),
        "{refused}"
    );
    let refused = set("SPELTER_STAGE").await.unwrap_err();
    assert!(
        refused.contains("names that start with SPELTER_ are Spelter's"),
        "{refused}"
    );
    for name in ["1ST", "A-B", "X"] {
        let refused = set(name).await.unwrap_err();
        assert!(
            refused.contains(&format!(
                "Function::env sets {name}, and Lambda takes a name that starts with a letter"
            )),
            "{refused}"
        );
    }
}

mod first {
    spelter::vars! { pub Limit: u32 = 1; }
}

mod second {
    spelter::vars! { pub Limit: u32 = 2; }
}

#[derive(Bindings)]
#[allow(dead_code)]
pub struct TwoLimits {
    first: Var<first::Limit>,
    second: Var<second::Limit>,
}

async fn limits(_: &TwoLimits, _: String) -> Result<String> {
    Ok(String::new())
}

async fn refused_before_anything_is_written(function: fn(&Scope) -> Result<()>) -> String {
    let config = aws_config::SdkConfig::builder()
        .endpoint_url("http://127.0.0.1:9")
        .region(aws_config::Region::new("us-east-1"))
        .behavior_version(aws_config::BehaviorVersion::latest())
        .build();
    let state = spelter::MemoryState::new();
    let app = common::keyed("values")
        .provide(spelter_aws::Aws::from_config(config))
        .state(state.clone())
        .program(move |cx| async move {
            cx.add(spelter_aws::s3::Bucket::new("First"));
            function(&cx)?;
            Ok(Outputs::default())
        });
    let options = Options::stage("test");
    let error = app.deploy(&options).await.err().unwrap().to_string();
    assert!(
        app.resources(&options).await.unwrap().is_empty(),
        "the refused deploy recorded resources"
    );
    error
}

#[tokio::test]
async fn two_variables_under_one_name_are_refused_before_anything_is_written() {
    let error = refused_before_anything_is_written(|cx| {
        cx.add(lambda::Function::new("Limits").handler(limits));
        Ok(())
    })
    .await;
    assert!(
        error.contains("two fields set the environment variable LIMIT to different values"),
        "{error}"
    );
}

#[tokio::test]
async fn a_variable_function_env_also_sets_is_refused_before_anything_is_written() {
    let error = refused_before_anything_is_written(|cx| {
        cx.add(
            lambda::Function::new("Api")
                .handler(serve)
                .env([("MAX_NOTE_BYTES", "1")]),
        );
        Ok(())
    })
    .await;
    assert!(
        error.contains(
            "the environment variable MAX_NOTE_BYTES is set by Function::env and is a declared variable"
        ),
        "{error}"
    );
    let error = refused_before_anything_is_written(|cx| {
        cx.add(
            lambda::Function::new("Api")
                .handler(serve)
                .env([("AWS_REGION", "elsewhere")]),
        );
        Ok(())
    })
    .await;
    assert!(
        error.contains("Function::env sets AWS_REGION, and Lambda reserves AWS_REGION"),
        "{error}"
    );
}

#[derive(Clone, Copy)]
pub struct Level(u32);

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "level-{}", self.0)
    }
}

impl std::str::FromStr for Level {
    type Err = std::num::ParseIntError;
    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        text.parse().map(Level)
    }
}

pub struct Code(String);

impl std::fmt::Display for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for Code {
    type Err = std::convert::Infallible;
    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        Ok(Code(text.to_lowercase()))
    }
}

vars! {
    pub StartLevel: Level = Level(3);
    pub Shout: Code = Code("ABC".into());
}

#[derive(Bindings)]
#[allow(dead_code)]
pub struct LevelDeps {
    level: Var<StartLevel>,
}

#[derive(Bindings)]
#[allow(dead_code)]
pub struct ShoutDeps {
    shout: Var<Shout>,
}

async fn level(_: &LevelDeps, _: String) -> Result<String> {
    Ok(String::new())
}

async fn shout(_: &ShoutDeps, _: String) -> Result<String> {
    Ok(String::new())
}

#[tokio::test]
async fn a_variable_whose_text_does_not_read_back_is_refused_at_the_deployer() {
    let error = document(|cx| {
        cx.add(lambda::Function::new("Level").handler(level));
        Ok(())
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("the variable StartLevel is \"level-3\" for this stage, and a Level cannot read that text back"),
        "{error}"
    );
    let error = document(|cx| {
        cx.add(lambda::Function::new("Shout").handler(shout));
        Ok(())
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error
            .contains("the variable Shout is \"ABC\" for this stage, and it reads back as \"abc\""),
        "{error}"
    );
}
