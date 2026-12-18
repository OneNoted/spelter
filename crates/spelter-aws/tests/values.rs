//! A declared variable and a declared secret, given to a Lambda function:
//! what the function is granted, and what its code reads when it starts.

use std::collections::HashMap;

use serde_json::json;
use spelter::prelude::*;
use spelter::{Options, Stack};
use spelter_aws::lambda;

vars! {
    /// The longest note, in bytes.
    pub MaxNoteBytes: usize = 4096;
    /// The site's title, per stage.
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
    let app = Stack::new("values").program(move |cx| async move {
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

/// A variable is an environment variable named after its declaration,
/// with the value for the stage, shown as it is. A secret is wired by
/// name, never by value, and asks the role for nothing of its own.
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

/// The running code finds a variable by the rule the deployer named it
/// by, in the environment Lambda starts it with.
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
    /// Named like a variable Lambda sets itself.
    pub AwsRegion: String = "elsewhere";
}

#[derive(Bindings)]
pub struct RegionDeps {
    region: Var<AwsRegion>,
}

async fn region(deps: &RegionDeps, _: String) -> Result<String> {
    Ok(deps.region.to_string())
}

/// A variable named like one Lambda or Spelter sets is refused when the
/// program declares it, before anything is planned.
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
        error.contains("the variable AwsRegion is the environment variable AWS_REGION, and names that start with AWS_ are Lambda's or Spelter's"),
        "{error}"
    );
}
