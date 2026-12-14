//! Run with `scripts/aws-local --test` against a private AWS Emulator.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_ssm::types::ParameterType;
use spelter::prelude::*;
use spelter::serde_json::{Value, json};
use spelter::{Action, MemoryState, Options, SecretSource};
use spelter_aws::lambda::testing::LocalLambda;
use spelter_aws::lambda::{self, Build, Function};
use spelter_aws::s3;

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{prefix}-{}-{}", std::process::id(), nanos % 1_000_000)
}

/// A stand-in for a function's code. Building the real program for Lambda
/// takes a minute, and the emulator stores a function's code without ever
/// running it, so a placeholder is enough to exercise the lifecycle. The
/// runtime test below runs the real program.
fn placeholder() -> Build {
    let path = std::env::temp_dir().join(format!("spelter-notes-bootstrap-{}", std::process::id()));
    std::fs::write(&path, b"#!/bin/sh\necho this is not the real function\n").unwrap();
    Build::new().prebuilt(path)
}

/// IAM returns policy documents percent-encoded.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Every `(action, resource)` pair the function's role is allowed.
async fn granted(iam: &aws_sdk_iam::Client, role: &str) -> Vec<(String, String)> {
    let policy = iam
        .get_role_policy()
        .role_name(role)
        .policy_name("spelter-bindings")
        .send()
        .await
        .unwrap();
    let document: Value =
        spelter::serde_json::from_str(&percent_decode(policy.policy_document())).unwrap();
    let mut pairs = Vec::new();
    for statement in document["Statement"].as_array().unwrap() {
        assert_eq!(statement["Effect"], "Allow");
        for action in statement["Action"].as_array().unwrap() {
            for resource in statement["Resource"].as_array().unwrap() {
                pairs.push((
                    action.as_str().unwrap().to_string(),
                    resource.as_str().unwrap().to_string(),
                ));
            }
        }
    }
    pairs.sort();
    pairs
}

/// Everything a stage has in state, as text.
async fn everything_recorded(app: &spelter::App, options: &Options) -> String {
    let rows = app.resources(options).await.unwrap();
    let outputs = app.outputs(options).await.unwrap();
    format!(
        "{} {}",
        spelter::serde_json::to_string(&rows).unwrap(),
        spelter::serde_json::to_string(&outputs).unwrap()
    )
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn deploying_gives_the_function_exactly_what_its_bindings_name() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let token = std::env::var("NOTES_WRITE_TOKEN")
        .expect("scripts/aws-local --test sets NOTES_WRITE_TOKEN");
    let s3_client = aws_sdk_s3::Client::new(&config);
    let lambda_client = aws_sdk_lambda::Client::new(&config);
    let iam = aws_sdk_iam::Client::new(&config);
    let ssm = aws_sdk_ssm::Client::new(&config);

    let stack = unique("notes-deploy");
    let memory = Arc::new(std::sync::atomic::AtomicU32::new(256));
    let program_memory = memory.clone();
    let app = Stack::new(stack.as_str())
        .state(MemoryState::new())
        .program(move |cx| {
            let memory = program_memory.load(std::sync::atomic::Ordering::SeqCst);
            async move {
                let api = cx.add(notes::api().build(placeholder()).memory(memory));
                let bucket = cx.add(notes::Notes);
                Ok(outputs! {
                    url: api.url,
                    function: api.name,
                    role: api.role_name,
                    secrets: api.secrets_parameter,
                    bucket: bucket.name,
                    bucket_arn: bucket.arn,
                })
            }
        });
    let options = Options::stage("test");

    let plan = app.plan(&options).await.unwrap();
    assert_eq!(plan.count(Action::Create), 2, "{plan}");

    let deployment = app.deploy(&options).await.unwrap();
    let aws = spelter_aws::Aws::from_config(config.clone());
    let write = aws
        .client::<s3::PutObject<notes::Notes>>(&deployment, "Notes")
        .await
        .unwrap();
    let read = aws
        .client::<s3::GetObject<notes::Notes>>(&deployment, "Notes")
        .await
        .unwrap();
    let delete = aws
        .client::<s3::DeleteObject<notes::Notes>>(&deployment, "Notes")
        .await
        .unwrap();
    write.put("seed", [0, 255]).await.unwrap();
    assert_eq!(read.get("seed").await.unwrap().unwrap(), [0, 255]);
    delete.delete("seed").await.unwrap();
    assert_eq!(read.get("seed").await.unwrap(), None);
    assert!(
        aws.client::<s3::GetObject<notes::Notes>>(&deployment, "Api")
            .await
            .is_err()
    );
    let bucket: String = deployment.output("bucket").unwrap();
    let bucket_arn: String = deployment.output("bucket_arn").unwrap();
    let function: String = deployment.output("function").unwrap();
    let role: String = deployment.output("role").unwrap();
    let parameter: String = deployment.output("secrets").unwrap();
    let url: Option<String> = deployment.output("url").unwrap();
    assert!(url.is_some_and(|url| url.starts_with("http")));
    s3_client
        .head_bucket()
        .bucket(&bucket)
        .send()
        .await
        .expect("the bucket exists");

    // Review the actual requests alongside the human-readable descriptions.
    let grants = &plan.change("Api").unwrap().grants;
    assert_eq!(
        grants.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            "may read Notes",
            "is given token (AWS.Lambda.Secret)",
            "may write to Notes"
        ]
    );
    let planned_bucket = plan.change("Notes").unwrap().target.as_ref().unwrap();
    let object = format!("arn:aws:s3:::{planned_bucket}/*");
    assert_eq!(
        grants[0].allow[0]["actions"],
        json!(["s3:GetObject", "s3:GetObjectVersion"])
    );
    assert_eq!(grants[0].allow[0]["resources"], json!([object]));
    assert_eq!(grants[0].allow[1]["actions"], json!(["s3:ListBucket"]));
    assert_eq!(grants[2].allow[0]["actions"], json!(["s3:PutObject"]));
    assert_eq!(grants[2].allow[0]["resources"], json!([object]));
    assert!(
        !spelter::serde_json::to_string(&plan)
            .unwrap()
            .contains(&token)
    );

    // The function was told where its bucket and its secrets are. The
    // secret itself is nowhere in its configuration.
    let live = lambda_client
        .get_function_configuration()
        .function_name(&function)
        .send()
        .await
        .unwrap();
    let variables = live.environment().and_then(|env| env.variables()).unwrap();
    let wiring: Value = spelter::serde_json::from_str(&variables["SPELTER_WIRING"]).unwrap();
    assert_eq!(wiring, json!({ "read": bucket, "write": bucket }));
    assert_eq!(
        variables.get("SPELTER_FUNCTION").map(String::as_str),
        Some("Api")
    );
    assert_eq!(variables.get("SPELTER_SECRETS"), Some(&parameter));
    assert!(
        variables.values().all(|value| !value.contains(&token)),
        "the secret is in the function's environment"
    );
    assert_eq!(live.memory_size(), Some(256));

    // The secret is in an encrypted parameter.
    let stored = ssm
        .get_parameter()
        .name(&parameter)
        .with_decryption(true)
        .send()
        .await
        .unwrap();
    let stored = stored.parameter().unwrap();
    assert_eq!(stored.r#type(), Some(&ParameterType::SecureString));
    assert_eq!(
        spelter::serde_json::from_str::<Value>(stored.value().unwrap()).unwrap(),
        json!({ "token": token })
    );

    // The role may do what `Api` names, on what it names, and nothing else.
    let objects = format!("{bucket_arn}/*");
    let pairs = granted(&iam, &role).await;
    assert_eq!(pairs.len(), 5, "{pairs:?}");
    assert_eq!(pairs[0], ("s3:GetObject".to_string(), objects.clone()));
    assert_eq!(
        pairs[1],
        ("s3:GetObjectVersion".to_string(), objects.clone())
    );
    assert_eq!(pairs[2], ("s3:ListBucket".to_string(), bucket_arn.clone()));
    assert_eq!(pairs[3], ("s3:PutObject".to_string(), objects));
    assert_eq!(pairs[4].0, "ssm:GetParameter");
    assert!(
        pairs[4].1.ends_with(&format!(":parameter{parameter}")),
        "{}",
        pairs[4].1
    );

    // State knows a secret was deployed, and does not know the secret.
    let recorded = everything_recorded(&app, &options).await;
    assert!(!recorded.contains(&token), "state holds the secret");
    assert!(recorded.contains("$sealed"));

    // Nothing changed, so nothing is planned.
    assert!(app.plan(&options).await.unwrap().is_noop());

    // A changed prop updates the function in place.
    memory.store(512, std::sync::atomic::Ordering::SeqCst);
    let plan = app.plan(&options).await.unwrap();
    assert_eq!(plan.change("Api").unwrap().action, Action::Update, "{plan}");
    assert_eq!(plan.change("Notes").unwrap().action, Action::Noop);
    let updated = app.deploy(&options).await.unwrap();
    assert_eq!(updated.output::<String>("function").unwrap(), function);
    let live = lambda_client
        .get_function_configuration()
        .function_name(&function)
        .send()
        .await
        .unwrap();
    assert_eq!(live.memory_size(), Some(512));

    // Destroy removes the function, its role, its secrets and the bucket,
    // objects and all.
    s3_client
        .put_object()
        .bucket(&bucket)
        .key("left-behind")
        .body(ByteStream::from_static(b"x"))
        .send()
        .await
        .unwrap();
    app.destroy(&options).await.unwrap();
    assert!(
        s3_client
            .head_bucket()
            .bucket(&bucket)
            .send()
            .await
            .is_err()
    );
    assert!(
        lambda_client
            .get_function()
            .function_name(&function)
            .send()
            .await
            .is_err()
    );
    assert!(iam.get_role().role_name(&role).send().await.is_err());
    assert!(ssm.get_parameter().name(&parameter).send().await.is_err());
    assert!(app.resources(&options).await.unwrap().is_empty());
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn the_deployed_program_serves_requests_with_the_clients_and_secret_it_was_given() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let s3_client = aws_sdk_s3::Client::new(&config);
    let ssm = aws_sdk_ssm::Client::new(&config);
    let bucket = unique("notes-runtime");
    let parameter = format!("/spelter/{bucket}/secrets");
    s3_client
        .create_bucket()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    ssm.put_parameter()
        .name(&parameter)
        .value(json!({ "token": "open sesame" }).to_string())
        .r#type(ParameterType::SecureString)
        .send()
        .await
        .unwrap();

    // Start the program the way Lambda does: the same binary, told which
    // function it is and what a deploy would have wired to each field of
    // `Api`. The secret is not in its environment; it fetches it.
    let local = LocalLambda::start().await.unwrap();
    let mut function = tokio::process::Command::new(
        std::env::var_os("SPELTER_TEST_BOOTSTRAP")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_notes").into()),
    )
    .envs(local.env("Api", "test"))
    .envs(local.wiring(&json!({ "read": bucket, "write": bucket })))
    .envs(local.secret_wiring(&parameter))
    .env_remove("NOTES_WRITE_TOKEN")
    .kill_on_drop(true)
    .spawn()
    .unwrap();

    let exchange = async {
        let refused = local.http("PUT", "/shopping", "milk").await.unwrap();
        assert_eq!(
            (refused.status, refused.text().as_str()),
            (401, "writing needs the write token\n")
        );
        let wrong = [("Authorization", "Bearer open says me")];
        let refused = local
            .http_with_headers("PUT", "/shopping", &wrong, "milk")
            .await
            .unwrap();
        assert_eq!(refused.status, 401);

        let right = [("Authorization", "Bearer open sesame")];
        let saved = local
            .http_with_headers("PUT", "/shopping", &right, "milk, eggs")
            .await
            .unwrap();
        assert_eq!(
            (saved.status, saved.text().as_str()),
            (200, "saved shopping\n")
        );

        let read = local.http("GET", "/shopping", "").await.unwrap();
        assert_eq!((read.status, read.text().as_str()), (200, "milk, eggs"));

        let missing = local.http("GET", "/nothing", "").await.unwrap();
        assert_eq!(
            (missing.status, missing.text().as_str()),
            (404, "there is no note called nothing\n")
        );

        assert_eq!(
            local.http("DELETE", "/shopping", "").await.unwrap().status,
            405
        );
        assert_eq!(local.http("GET", "/", "").await.unwrap().status, 400);
    };
    tokio::select! {
        () = exchange => {}
        status = function.wait() => panic!("the function exited early: {status:?}"),
        () = tokio::time::sleep(Duration::from_secs(60)) => panic!("the function did not answer within a minute"),
    }

    // The note really is in the bucket, written by the function.
    let stored = s3_client
        .get_object()
        .bucket(&bucket)
        .key("shopping")
        .send()
        .await
        .unwrap();
    assert_eq!(stored.body.collect().await.unwrap().to_vec(), b"milk, eggs");

    function.kill().await.unwrap();
    s3_client
        .delete_object()
        .bucket(&bucket)
        .key("shopping")
        .send()
        .await
        .unwrap();
    s3_client
        .delete_bucket()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    ssm.delete_parameter()
        .name(&parameter)
        .send()
        .await
        .unwrap();
}

static ROTATING: Mutex<String> = Mutex::new(String::new());

/// A secret whose value the test controls, standing in for one that is
/// rotated between two deploys.
struct Rotating;

impl SecretSource for Rotating {
    const NAME: &'static str = "ROTATING_SECRET";

    fn read() -> Result<Secret<String>> {
        Ok(Secret::new(ROTATING.lock().unwrap().clone()))
    }
}

#[derive(Bindings)]
struct Vault {
    #[allow(dead_code)]
    secret: lambda::SecretValue<Rotating>,
}

async fn open(_: &Vault, _: lambda::Event<Value>) -> Result<Value, lambda::Error> {
    Ok(Value::Null)
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn rotating_a_secret_updates_the_parameter_and_restarts_the_function() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let lambda_client = aws_sdk_lambda::Client::new(&config);
    let ssm = aws_sdk_ssm::Client::new(&config);
    *ROTATING.lock().unwrap() = "first value".to_string();

    let stack = unique("notes-rotate");
    let app = Stack::new(stack.as_str())
        .state(MemoryState::new())
        .program(|cx| async move {
            let vault = cx.add(Function::new("Vault").build(placeholder()).events(open));
            Ok(outputs! { function: vault.name, secrets: vault.secrets_parameter })
        });
    let options = Options::stage("test");
    let deployment = app.deploy(&options).await.unwrap();
    let function: String = deployment.output("function").unwrap();
    let parameter: String = deployment.output("secrets").unwrap();

    let version_in_function = || async {
        let live = lambda_client
            .get_function_configuration()
            .function_name(&function)
            .send()
            .await
            .unwrap();
        let variables = live.environment().and_then(|env| env.variables()).unwrap();
        variables["SPELTER_SECRETS_VERSION"].clone()
    };
    let value_in_parameter = || async {
        let stored = ssm
            .get_parameter()
            .name(&parameter)
            .with_decryption(true)
            .send()
            .await
            .unwrap();
        spelter::serde_json::from_str::<Value>(stored.parameter().unwrap().value().unwrap())
            .unwrap()
    };
    assert_eq!(
        value_in_parameter().await,
        json!({ "secret": "first value" })
    );
    let first_version = version_in_function().await;

    // The same secret again is recognized from its fingerprint.
    assert!(app.plan(&options).await.unwrap().is_noop());

    // A new value is an update that says a secret changed, and not to what.
    *ROTATING.lock().unwrap() = "second value".to_string();
    let plan = app.plan(&options).await.unwrap();
    let rendered = plan.to_string();
    assert_eq!(
        plan.change("Vault").unwrap().action,
        Action::Update,
        "{rendered}"
    );
    assert!(
        rendered.contains("~ is given a different secret (AWS.Lambda.Secret)"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("first value") && !rendered.contains("second value"),
        "{rendered}"
    );

    app.deploy(&options).await.unwrap();
    assert_eq!(
        value_in_parameter().await,
        json!({ "secret": "second value" })
    );
    assert_ne!(
        version_in_function().await,
        first_version,
        "a new version in the environment makes Lambda start fresh instances"
    );
    let recorded = everything_recorded(&app, &options).await;
    assert!(
        !recorded.contains("first value") && !recorded.contains("second value"),
        "{recorded}"
    );

    app.destroy(&options).await.unwrap();
    assert!(ssm.get_parameter().name(&parameter).send().await.is_err());
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_bucket_made_by_someone_else_is_not_taken_over_without_asking() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let s3_client = aws_sdk_s3::Client::new(&config);
    let name = unique("notes-foreign");
    s3_client
        .create_bucket()
        .bucket(&name)
        .send()
        .await
        .unwrap();

    let stack = unique("notes-adopt");
    let bucket_name = name.clone();
    let app = Stack::new(stack.as_str())
        .state(MemoryState::new())
        .program(move |cx| {
            let name = bucket_name.clone();
            async move {
                cx.add(
                    s3::Bucket::new("Existing")
                        .name(name)
                        .tags([("team", "notes")]),
                );
                Ok(())
            }
        });
    let options = Options::stage("test");

    let error = app.deploy(&options).await.unwrap_err().to_string();
    assert!(error.contains("--adopt"), "{error}");
    let tags = s3_client.get_bucket_tagging().bucket(&name).send().await;
    assert!(
        tags.map(|tags| tags.tag_set().is_empty()).unwrap_or(true),
        "a refused bucket is untouched"
    );

    let adopt = Options {
        adopt: true,
        ..options.clone()
    };
    app.deploy(&adopt).await.unwrap();
    let tags = s3_client
        .get_bucket_tagging()
        .bucket(&name)
        .send()
        .await
        .unwrap();
    let team = tags
        .tag_set()
        .iter()
        .find(|tag| tag.key() == "team")
        .map(|tag| tag.value());
    assert_eq!(team, Some("notes"));
    assert!(app.plan(&options).await.unwrap().is_noop());

    app.destroy(&options).await.unwrap();
    assert!(s3_client.head_bucket().bucket(&name).send().await.is_err());
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn bucket_versioning_drift_repair_and_last_declaration_cleanup() {
    use aws_sdk_s3::types::{BucketVersioningStatus, VersioningConfiguration};
    use spelter::Drift;
    let config = spelter_aws::emulator::config().await.unwrap();
    let client = aws_sdk_s3::Client::new(&config);
    let stack = unique("versions");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = Stack::new(&stack)
        .state(state.clone())
        .program(|cx| async move {
            let bucket = cx.add(
                s3::Bucket::new("Data")
                    .versioning(true)
                    .force_destroy(true)
                    .tags([("team", "notes")]),
            );
            Ok(outputs! { name:bucket.name })
        });
    let name: String = app.deploy(&options).await.unwrap().output("name").unwrap();
    let buckets = app.list::<s3::Bucket>(&options).await.unwrap();
    let item = buckets.iter().find(|b| b.name == name).unwrap();
    assert_eq!(item.versioning, Some(true));
    assert_eq!(item.tags.get("team").unwrap(), "notes");
    let cli = |args: &[&str]| {
        let reply = std::process::Command::new(env!("CARGO_BIN_EXE_notes"))
            .env_remove("NOTES_WRITE_TOKEN")
            .args(args)
            .output()
            .unwrap();
        assert!(
            reply.status.success(),
            "{}",
            String::from_utf8_lossy(&reply.stderr)
        );
        spelter::serde_json::from_slice::<Value>(&reply.stdout).unwrap()
    };
    let metadata = cli(&["providers"]);
    assert!(metadata["commands"]["aws"]["whoami"].is_string());
    let identity = cli(&["--profile", "default", "provider", "aws", "whoami"]);
    assert_eq!(identity["region"], "us-east-1");
    assert!(identity["account"].is_string());
    let listed = cli(&["list", "AWS.S3.Bucket"]);
    assert!(listed.as_array().unwrap().iter().any(|b| b["name"] == name));
    for data in ["first", "second"] {
        client
            .put_object()
            .bucket(&name)
            .key("key")
            .body(ByteStream::from_static(data.as_bytes()))
            .send()
            .await
            .unwrap();
    }
    client
        .delete_object()
        .bucket(&name)
        .key("key")
        .send()
        .await
        .unwrap();
    let versions = client
        .list_object_versions()
        .bucket(&name)
        .send()
        .await
        .unwrap();
    assert_eq!(versions.versions().len(), 2);
    assert_eq!(versions.delete_markers().len(), 1);
    assert_eq!(app.drift(&options).await.unwrap().exit_code(), 0);
    client
        .put_bucket_versioning()
        .bucket(&name)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Suspended)
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        app.drift(&options).await.unwrap().resources["Data"],
        Drift::Changed
    );
    app.repair(&options).await.unwrap();
    assert_eq!(app.drift(&options).await.unwrap().exit_code(), 0);
    assert!(app.plan(&options).await.unwrap().is_noop());
    let empty = Stack::new(&stack)
        .state(state)
        .program(|_| async { Ok(()) });
    empty.deploy(&options).await.unwrap();
    assert!(client.head_bucket().bucket(name).send().await.is_err());
}
