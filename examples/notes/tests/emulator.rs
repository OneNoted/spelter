//! Run with `scripts/aws-local --test` against a private AWS Emulator.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_ssm::types::ParameterType;
use spelter::prelude::*;
use spelter::serde_json::{Value, json};
use spelter::{Action, MemoryState, Options, SecretSource};
use spelter_aws::lambda::testing::{LocalLambda, with_local_bootstrap};
use spelter_aws::lambda::{self, Function};
use spelter_aws::s3;

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{prefix}-{}-{}", std::process::id(), nanos % 1_000_000)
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

// Seed the log API explicitly. Local invocations run in a separate process
// and do not test Lambda's log delivery to CloudWatch.
async fn check_log_reader(app: &spelter::App, function: &str, config: &aws_config::SdkConfig) {
    use aws_sdk_cloudwatchlogs::{Client, types::InputLogEvent};
    use spelter::{LogQuery, futures::TryStreamExt};
    use std::time::{SystemTime, UNIX_EPOCH};

    let client = Client::new(config);
    let group = format!("/aws/lambda/{function}");
    let options = Options::stage("test").include("Api");
    // The group is a resource of its own, declared with the function and
    // tagged as its own, with Lambda's own retention: none.
    let groups = client
        .describe_log_groups()
        .log_group_name_prefix(&group)
        .send()
        .await
        .unwrap();
    let made = groups
        .log_groups()
        .iter()
        .find(|g| g.log_group_name() == Some(group.as_str()))
        .expect("the deploy made the function's log group");
    assert_eq!(made.retention_in_days(), None);
    let tags = client
        .list_tags_for_resource()
        .resource_arn(made.log_group_arn().unwrap())
        .send()
        .await
        .unwrap();
    assert!(tags.tags().unwrap().contains_key("spelter:instance"));
    client
        .create_log_stream()
        .log_group_name(&group)
        .log_stream_name("example")
        .send()
        .await
        .unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let message = |timestamp, text| {
        InputLogEvent::builder()
            .timestamp(timestamp)
            .message(text)
            .build()
            .unwrap()
    };
    client
        .put_log_events()
        .log_group_name(&group)
        .log_stream_name("example")
        .log_events(message(now - 3000, "earlier"))
        .log_events(message(now - 2000, "latest"))
        .send()
        .await
        .unwrap();
    let fetch = |query| app.logs(&options, query);
    let recent = fetch(LogQuery {
        limit: Some(1),
        ..Default::default()
    })
    .await
    .unwrap()
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].id, "Api");
    assert_eq!(recent[0].source.as_deref(), Some("example"));
    assert_eq!(recent[0].message, "latest");
    let tail = fetch(LogQuery {
        since: Some(SystemTime::now() - Duration::from_secs(60)),
        tail: true,
        limit: Some(2),
    })
    .await
    .unwrap()
    .try_collect::<Vec<_>>();
    let lines = tokio::time::timeout(Duration::from_secs(10), tail)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        lines.iter().map(|l| l.message.as_str()).collect::<Vec<_>>(),
        ["earlier", "latest"]
    );
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn deploying_gives_the_function_exactly_what_its_bindings_name() -> Result<()> {
    with_local_bootstrap(binding_lifecycle()).await
}

async fn binding_lifecycle() {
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
                let api = cx.add(notes::api().memory(memory));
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
    assert_eq!(plan.count(Action::Create), 3, "{plan}");
    // The function's log group is in the plan, as a resource of its own.
    let logs = plan
        .change("ApiLogs")
        .expect("the plan shows the log group");
    assert_eq!(logs.kind, "AWS.Logs.LogGroup");
    assert_eq!(logs.action, Action::Create);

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
    check_log_reader(&app, &function, &config).await;
    let role: String = deployment.output("role").unwrap();
    let parameter: String = deployment.output("secrets").unwrap();
    let url: Option<String> = deployment.output("url").unwrap();
    assert!(url.as_ref().is_some_and(|url| url.starts_with("http")));
    // Callers reach the version behind the alias: its URL is the one
    // reported, and `$LATEST` has none.
    let alias = lambda_client
        .get_alias()
        .function_name(&function)
        .name("live")
        .send()
        .await
        .unwrap();
    assert_eq!(
        deployment.resources["Api"]["arn"].as_str(),
        alias.alias_arn()
    );
    let on_alias = lambda_client
        .get_function_url_config()
        .function_name(&function)
        .qualifier("live")
        .send()
        .await
        .unwrap();
    assert_eq!(Some(on_alias.function_url()), url.as_deref());
    assert!(
        lambda_client
            .get_function_url_config()
            .function_name(&function)
            .send()
            .await
            .is_err()
    );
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
    assert_eq!(grants[0].allow[0]["actions"], json!(["s3:GetObject"]));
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

    // The inline policy covers current notes, the token parameter and the
    // function's own log group.
    let objects = format!("{bucket_arn}/*");
    let account = deployment.resources["Api"]["role_arn"]
        .as_str()
        .unwrap()
        .split(':')
        .nth(4)
        .unwrap()
        .to_owned();
    let pairs = granted(&iam, &role).await;
    let group = format!("arn:aws:logs:us-east-1:{account}:log-group:/aws/lambda/{function}:*");
    assert_eq!(pairs.len(), 6, "{pairs:?}");
    assert_eq!(
        pairs[0],
        ("logs:CreateLogStream".to_string(), group.clone())
    );
    assert_eq!(pairs[1], ("logs:PutLogEvents".to_string(), group));
    assert_eq!(pairs[2], ("s3:GetObject".to_string(), objects.clone()));
    assert_eq!(pairs[3], ("s3:ListBucket".to_string(), bucket_arn.clone()));
    assert_eq!(pairs[4], ("s3:PutObject".to_string(), objects));
    assert_eq!(pairs[5].0, "ssm:GetParameter");
    assert!(
        pairs[5].1.ends_with(&format!(":parameter{parameter}")),
        "{}",
        pairs[5].1
    );
    // Nothing else: no managed policy that writes any log group.
    let attached = iam
        .list_attached_role_policies()
        .role_name(&role)
        .send()
        .await
        .unwrap();
    assert!(attached.attached_policies().is_empty(), "{attached:?}");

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
    let logs = aws_sdk_cloudwatchlogs::Client::new(&config);
    let left = logs
        .describe_log_groups()
        .log_group_name_prefix(format!("/aws/lambda/{function}"))
        .send()
        .await
        .unwrap();
    assert!(
        left.log_groups().is_empty(),
        "the log group outlived its function"
    );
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
    let pinned = ssm
        .put_parameter()
        .name(&parameter)
        .value(json!({ "token": "open sesame" }).to_string())
        .r#type(ParameterType::SecureString)
        .send()
        .await
        .unwrap()
        .version();
    // Simulate rotation between deployment and a cold start of the old
    // function. Its bindings must still select the version it approved.
    ssm.put_parameter()
        .name(&parameter)
        .value(json!({ "token": "unreviewed rotation" }).to_string())
        .r#type(ParameterType::SecureString)
        .overwrite(true)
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
    .envs(local.secret_wiring(&parameter, pinned))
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

async fn open(_: &Vault, _: Value) -> Result<Value, lambda::Error> {
    Ok(Value::Null)
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn rotating_a_secret_updates_the_parameter_and_restarts_the_function() -> Result<()> {
    with_local_bootstrap(rotate_secret()).await
}

async fn rotate_secret() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let lambda_client = aws_sdk_lambda::Client::new(&config);
    let ssm = aws_sdk_ssm::Client::new(&config);
    *ROTATING.lock().unwrap() = "first value".to_string();

    let stack = unique("notes-rotate");
    let app = Stack::new(stack.as_str())
        .state(MemoryState::new())
        .program(|cx| async move {
            let vault = cx.add(Function::new("Vault").handler(open));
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
    let deployment = app.deploy(&options).await.unwrap();
    let name: String = deployment.output("name").unwrap();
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
    assert!(metadata["auth"]["aws"]["setup"].is_string());
    let auth = cli(&[
        "--profile",
        "default",
        "--backend",
        "unused",
        "auth",
        "status",
        "aws",
    ]);
    assert_eq!(auth["provider"], "aws");
    assert!(auth["principal"].is_string());
    assert!(auth["destination"].as_str().unwrap().starts_with(&format!(
        "aws:{}:us-east-1:",
        identity["account"].as_str().unwrap()
    )));
    let fixed = spelter_aws::Aws::profile("default", "eu-north-1");
    assert_eq!(
        fixed.config().await.region().unwrap().as_ref(),
        "eu-north-1"
    );
    let explicit = std::process::Command::new(env!("CARGO_BIN_EXE_notes"))
        .env_remove("NOTES_WRITE_TOKEN")
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "synthetic-should-not-be-used")
        .args(["--profile", "default", "provider", "aws", "whoami"])
        .output()
        .unwrap();
    assert!(
        explicit.status.success(),
        "AWS ignored the requested profile in favor of ambient credentials"
    );
    let missing = std::process::Command::new(env!("CARGO_BIN_EXE_notes"))
        .env_remove("NOTES_WRITE_TOKEN")
        .args(["--profile", "definitely-missing", "auth", "status", "aws"])
        .output()
        .unwrap();
    assert!(
        !missing.status.success(),
        "a missing explicit profile fell back to the environment"
    );
    let listed = cli(&["list", "AWS.S3.Bucket"]);
    assert!(listed.as_array().unwrap().iter().any(|b| b["name"] == name));
    let found = cli(&[
        "list",
        "AWS.S3.Bucket",
        "--where",
        &format!("name={name}"),
        "--where",
        "/tags/team=notes",
        "--limit",
        "1",
    ]);
    assert_eq!(found[0]["name"], name);
    assert_eq!(
        cli(&[
            "list",
            "AWS.S3.Bucket",
            "--where",
            &format!("name={name}"),
            "--where",
            "/tags/team=other"
        ]),
        json!([])
    );
    let mut ids = Vec::new();
    for data in ["first", "second"] {
        let saved = client
            .put_object()
            .bucket(&name)
            .key("key")
            .body(ByteStream::from_static(data.as_bytes()))
            .send()
            .await
            .unwrap();
        ids.push(saved.version_id().unwrap().to_owned());
    }
    let aws = spelter_aws::Aws::from_config(config);
    let latest = aws
        .client::<s3::GetObject<notes::Notes>>(&deployment, "Data")
        .await
        .unwrap();
    let history = aws
        .client::<s3::GetObjectVersion<notes::Notes>>(&deployment, "Data")
        .await
        .unwrap();
    assert_eq!(latest.get("key").await.unwrap().unwrap(), b"second");
    assert_eq!(history.get("key", &ids[0]).await.unwrap(), b"first");
    assert!(history.get("key", "missing").await.is_err());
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
    assert_eq!(latest.get("key").await.unwrap(), None);
    assert_eq!(history.get("key", &ids[1]).await.unwrap(), b"second");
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

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_function_cannot_take_or_delete_another_instances_role_or_parameter() -> Result<()> {
    with_local_bootstrap(check_component_ownership()).await?
}

async fn check_component_ownership() -> Result<()> {
    use aws_sdk_ssm::types::ResourceTypeForTagging;

    let config = spelter_aws::emulator::config().await?;
    let lambda = aws_sdk_lambda::Client::new(&config);
    let ssm = aws_sdk_ssm::Client::new(&config);
    let iam = aws_sdk_iam::Client::new(&config);
    let stack = unique("notes-identity");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |memory| {
        Stack::new(stack.as_str())
            .state(state.clone())
            .program(move |cx| async move {
                let api = cx.add(notes::api().memory(memory));
                Ok(outputs! { name: api.name, arn: api.arn, secrets: api.secrets_parameter })
            })
    };
    let deployed = app(256_u32).deploy(&options).await?;
    let function: String = deployed.output("name")?;
    // Tags are the function's, not its alias's.
    let arn: String = deployed.output("arn")?;
    let arn = arn
        .strip_suffix(":live")
        .expect("callers use the alias")
        .to_owned();
    let parameter: String = deployed.output("secrets")?;
    let change = app(512_u32);
    let (_, review) = change.save_plan(&options).await?;
    let before = change.resources(&options).await?;
    let owner = before
        .iter()
        .find(|r| r.id() == "Api")
        .unwrap()
        .current()
        .instance()
        .to_owned();
    const MARKER: &str = "spelter:instance";
    for component in ["role", "parameter", "function"] {
        for instance in ["different", owner.as_str()] {
            match component {
                "role" => {
                    iam.tag_role()
                        .role_name(&function)
                        .tags(
                            aws_sdk_iam::types::Tag::builder()
                                .key(MARKER)
                                .value(instance)
                                .build()?,
                        )
                        .send()
                        .await
                        .unwrap();
                }
                "parameter" => {
                    ssm.add_tags_to_resource()
                        .resource_type(ResourceTypeForTagging::Parameter)
                        .resource_id(&parameter)
                        .tags(
                            aws_sdk_ssm::types::Tag::builder()
                                .key(MARKER)
                                .value(instance)
                                .build()?,
                        )
                        .send()
                        .await
                        .unwrap();
                }
                _ => {
                    lambda
                        .tag_resource()
                        .resource(&arn)
                        .tags(MARKER, instance)
                        .send()
                        .await
                        .unwrap();
                }
            }
            if instance != owner {
                assert!(
                    change
                        .apply_saved(&review, review.digest(), false)
                        .await
                        .is_err(),
                    "lost {component} ownership"
                );
                assert!(
                    change.plan(&options).await.is_err(),
                    "unowned {component} in plan"
                );
                assert_eq!(change.resources(&options).await?, before);
            } else {
                assert_eq!(change.plan(&options).await?.count(Action::Update), 1);
            }
        }
    }
    change.apply_saved(&review, review.digest(), false).await?;
    // Even an interrupted create or delete can leave only an auxiliary
    // object. Its name must never be treated as evidence of ownership.
    lambda
        .delete_function()
        .function_name(&function)
        .send()
        .await
        .unwrap();
    let tag = |value: String| {
        iam.tag_role()
            .role_name(&function)
            .tags(
                aws_sdk_iam::types::Tag::builder()
                    .key(MARKER)
                    .value(value)
                    .build()
                    .unwrap(),
            )
            .send()
    };
    tag("different".into()).await.unwrap();
    assert!(change.destroy(&options).await.is_err());
    iam.get_role().role_name(&function).send().await.unwrap();
    ssm.get_parameter().name(&parameter).send().await.unwrap();
    tag(owner).await.unwrap();
    change.destroy(&options).await?;
    Ok(())
}

/// Reads notes. One version of the code.
#[derive(Bindings)]
struct Reader {
    #[allow(dead_code)]
    read: s3::GetObject<notes::Notes>,
}

/// Reads and writes notes. The next version of the code, with a binding
/// more: neither starts with the other's wiring.
#[derive(Bindings)]
struct Writer {
    #[allow(dead_code)]
    read: s3::GetObject<notes::Notes>,
    #[allow(dead_code)]
    write: s3::PutObject<notes::Notes>,
}

async fn ignore<B>(_: &B, _: Value) -> Result<Value, lambda::Error> {
    Ok(Value::Null)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Code {
    Reader,
    Writer,
}

impl Code {
    fn other(self) -> Code {
        match self {
            Code::Reader => Code::Writer,
            Code::Writer => Code::Reader,
        }
    }
}

/// An HTTP client that lets a number of calls that change something
/// through, then never answers another one: the deploying process was
/// killed. Reads always go through.
mod killed {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicIsize, Ordering};

    use aws_smithy_runtime_api::client::http::{
        HttpClient, HttpConnector, HttpConnectorFuture, SharedHttpConnector, http_client_fn,
    };
    use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
    use tokio::sync::Notify;

    #[derive(Debug)]
    struct Cut {
        inner: SharedHttpConnector,
        budget: Arc<AtomicIsize>,
        hung: Arc<Notify>,
    }

    /// Whether a request changes something: a Lambda or S3 call that is
    /// not a GET, or an IAM, STS, SSM or CloudWatch Logs action that does
    /// not read.
    fn changes(request: &HttpRequest) -> bool {
        let target = request
            .headers()
            .get("x-amz-target")
            .map(|t| t.rsplit('.').next().unwrap_or(t).to_owned());
        let action = request
            .body()
            .bytes()
            .and_then(|body| std::str::from_utf8(body).ok())
            .and_then(|body| {
                body.split('&')
                    .find_map(|pair| pair.strip_prefix("Action="))
                    .map(str::to_owned)
            });
        match target.or(action) {
            Some(operation) => !["Get", "List", "Describe"]
                .iter()
                .any(|read| operation.starts_with(read)),
            None => !matches!(request.method(), "GET" | "HEAD"),
        }
    }

    impl HttpConnector for Cut {
        fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
            if changes(&request) && self.budget.fetch_sub(1, Ordering::SeqCst) <= 0 {
                self.hung.notify_one();
                return HttpConnectorFuture::new(std::future::pending());
            }
            self.inner.call(request)
        }
    }

    /// `config` with a client that lets `calls` changing calls through.
    /// The notification fires when the next one is held.
    pub fn after(
        calls: isize,
        config: &aws_config::SdkConfig,
    ) -> (aws_config::SdkConfig, Arc<Notify>) {
        // The client the SDK would choose, which trusts the emulator's
        // certificate through SSL_CERT_FILE.
        let inner = config.http_client().unwrap_or_else(|| {
            use aws_smithy_http_client::tls;
            aws_smithy_http_client::Builder::new()
                .tls_provider(tls::Provider::Rustls(
                    tls::rustls_provider::CryptoMode::AwsLc,
                ))
                .build_https()
        });
        let budget = Arc::new(AtomicIsize::new(calls));
        let hung = Arc::new(Notify::new());
        let held = hung.clone();
        let client = http_client_fn(move |settings, components| {
            SharedHttpConnector::new(Cut {
                inner: inner.http_connector(settings, components),
                budget: budget.clone(),
                hung: held.clone(),
            })
        });
        (config.to_builder().http_client(client).build(), hung)
    }
}

/// Start, as a cold start would, the version of the function a caller of
/// `arn` reaches now. `codes` tells which code each published hash is.
async fn reached(
    config: &aws_config::SdkConfig,
    arn: &str,
    codes: &[(String, Code)],
) -> Result<Code> {
    use base64::Engine;
    use lambda::testing::cold_start;
    let live = aws_sdk_lambda::Client::new(config)
        .get_function_configuration()
        .function_name(arn)
        .send()
        .await?;
    let hash: String = base64::engine::general_purpose::STANDARD
        .decode(live.code_sha256().unwrap_or_default())?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let code = codes
        .iter()
        .find(|(known, _)| *known == hash)
        .map(|(_, code)| *code)
        .ok_or_else(|| spelter::Error::msg(format!("callers reach unknown code {hash}")))?;
    let environment = live
        .environment()
        .and_then(|e| e.variables())
        .cloned()
        .unwrap_or_default();
    match code {
        Code::Reader => cold_start::<Reader>(config, &environment).await.map(drop),
        Code::Writer => cold_start::<Writer>(config, &environment).await.map(drop),
    }
    .map_err(|error| {
        error.context(format!(
            "a cold start of the {code:?} code that {arn} reaches"
        ))
    })?;
    Ok(code)
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn callers_reach_new_code_and_wiring_together_even_when_a_deploy_is_killed() -> Result<()> {
    // Each code is a prebuilt file of its own, so no placeholder.
    rewire().await
}

/// A deploy that changes a function's code and its bindings never lets a
/// caller reach one without the other: not while it runs, not when it is
/// killed between any two calls that change something, and the next
/// deploy finishes what the killed one began.
async fn rewire() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let lambda_client = aws_sdk_lambda::Client::new(&config);
    let iam = aws_sdk_iam::Client::new(&config);
    let folder = tempfile_folder();
    let build = |code: Code| {
        let path = folder.join(format!("{code:?}"));
        std::fs::write(&path, format!("#!/bin/sh\n# {code:?}\nexit 1\n")).unwrap();
        lambda::Build::new().prebuilt(path)
    };
    let (reader, writer) = (build(Code::Reader), build(Code::Writer));
    let state = MemoryState::new();
    let stack = unique("notes-rewire");
    let options = Options::stage("test");
    let app = |code: Code, config: aws_config::SdkConfig| {
        let (reader, writer) = (reader.clone(), writer.clone());
        Stack::new(stack.as_str())
            .state(state.clone())
            .provide(spelter_aws::Aws::from_config(config))
            .program(move |cx| {
                let (reader, writer) = (reader.clone(), writer.clone());
                async move {
                    cx.add(notes::Notes);
                    macro_rules! api {
                        ($bindings:ty, $build:expr) => {{
                            let api = cx.add(
                                Function::new("Api")
                                    .handler(ignore::<$bindings>)
                                    .build($build)
                                    .timeout(1u32),
                            );
                            outputs! { arn: api.arn, code: api.code_sha256, role: api.role_name, function: api.name }
                        }};
                    }
                    Ok(match code {
                        Code::Reader => api!(Reader, reader),
                        Code::Writer => api!(Writer, writer),
                    })
                }
            })
    };
    // Both codes' hashes, from plans of a stage that has nothing, so that
    // a caller reaching either is recognised at any moment.
    let mut codes = Vec::new();
    for code in [Code::Reader, Code::Writer] {
        let plan = app(code, config.clone())
            .plan(&Options::stage("hashes"))
            .await?;
        let hash = plan
            .change("Api")
            .and_then(|change| change.props.iter().find(|p| p.path == "code"))
            .and_then(|prop| prop.after.as_ref()?["sha256"].as_str().map(str::to_owned))
            .expect("the plan names the code's hash");
        codes.push((hash, code));
    }
    assert_ne!(codes[0].0, codes[1].0);
    let deployed = app(Code::Reader, config.clone()).deploy(&options).await?;
    assert_eq!(deployed.output::<String>("code")?, codes[0].0);
    let arn: String = deployed.output("arn")?;
    let role: String = deployed.output("role")?;
    let function: String = deployed.output("function")?;
    assert!(arn.ends_with(":live"), "{arn}");

    // The deploy that changes code and bindings, with callers starting the
    // function all the while.
    let running = std::sync::atomic::AtomicBool::new(true);
    let (deployed, starts) = tokio::join!(
        async {
            let deployed = app(Code::Writer, config.clone()).deploy(&options).await;
            running.store(false, std::sync::atomic::Ordering::SeqCst);
            deployed
        },
        async {
            let mut seen = Vec::new();
            while running.load(std::sync::atomic::Ordering::SeqCst) {
                seen.push(
                    reached(&config, &arn, &codes)
                        .await
                        .map_err(|e| e.to_string()),
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            seen
        }
    );
    assert_eq!(deployed?.output::<String>("code")?, codes[1].0);
    assert!(starts.len() > 5, "only {} cold starts", starts.len());
    let failed: Vec<_> = starts.iter().filter_map(|s| s.as_ref().err()).collect();
    assert!(failed.is_empty(), "failed cold starts: {failed:?}");
    assert_eq!(reached(&config, &arn, &codes).await?, Code::Writer);
    // The check can fail: each code refuses the other's wiring.
    let latest = lambda_client
        .get_function_configuration()
        .function_name(&arn)
        .send()
        .await?;
    let environment = latest
        .environment()
        .and_then(|e| e.variables())
        .unwrap()
        .clone();
    assert!(
        lambda::testing::cold_start::<Reader>(&config, &environment)
            .await
            .is_err()
    );

    let mut current = Code::Writer;
    let mut kills = 0;
    for calls in 0.. {
        let target = current.other();
        let (cut, hung) = killed::after(calls, &config);
        let killable = app(target, cut);
        let finished = tokio::select! {
            result = killable.deploy(&options) => { result?; true }
            () = hung.notified() => false,
        };
        // Whatever the killed deploy left, callers start.
        let after_kill = reached(&config, &arn, &codes)
            .await
            .map_err(|e| e.context(format!("after a kill at call {calls}")))?;
        if !finished {
            kills += 1;
            // The next deploy finishes what the killed one began.
            app(target, config.clone()).deploy(&options).await?;
        } else {
            assert_eq!(after_kill, target);
        }
        assert_eq!(
            reached(&config, &arn, &codes).await?,
            target,
            "after a kill at call {calls}"
        );
        let plan = app(target, config.clone()).plan(&options).await?;
        assert!(plan.is_noop(), "after a kill at call {calls}: {plan}");
        // The role allows exactly what the reached code needs.
        let writes = granted(&iam, &role)
            .await
            .iter()
            .any(|(action, _)| action == "s3:PutObject");
        assert_eq!(
            writes,
            target == Code::Writer,
            "after a kill at call {calls}"
        );
        let versions = lambda_client
            .list_versions_by_function()
            .function_name(&function)
            .send()
            .await?;
        let published = versions
            .versions()
            .iter()
            .filter(|v| v.version() != Some("$LATEST"))
            .count();
        assert!(
            published <= 3,
            "{published} versions after a kill at call {calls}"
        );
        current = target;
        if finished {
            break;
        }
    }
    println!("killed {kills} deploys, one at each call that changes something");
    assert!(kills >= 6, "the deploys were killed at {kills} points only");
    app(current, config.clone()).destroy(&options).await?;
    assert!(
        lambda_client
            .get_function()
            .function_name(&function)
            .send()
            .await
            .is_err()
    );
    Ok(())
}

/// A folder under the target directory for files a test writes.
fn tempfile_folder() -> std::path::PathBuf {
    let folder = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(unique("code"));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_function_deployed_with_the_managed_logging_policy_moves_off_it_and_logs_throughout()
-> Result<()> {
    with_local_bootstrap(move_off_managed_logging()).await?
}

/// A function deployed before the provider scoped logging has the managed
/// `AWSLambdaBasicExecutionRole`, no logging statement of its own, and a
/// log group Lambda made, untagged. Its next deploy gives it its own
/// statement first and only then detaches the managed policy, so at no
/// moment may it not log. The group, named after the function's generated
/// name, is the function's: it is tagged, and it goes with the function.
async fn move_off_managed_logging() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let iam = aws_sdk_iam::Client::new(&config);
    let logs = aws_sdk_cloudwatchlogs::Client::new(&config);
    let state = MemoryState::new();
    let stack = unique("notes-logging");
    let options = Options::stage("test");
    let app = |memory: u32, config: aws_config::SdkConfig| {
        Stack::new(stack.as_str())
            .state(state.clone())
            .provide(spelter_aws::Aws::from_config(config))
            .program(move |cx| async move {
                let logger = cx.add(Function::new("Logger").handler(ignore::<()>).memory(memory));
                Ok(outputs! { role: logger.role_name, function: logger.name })
            })
    };
    let deployed = app(256, config.clone()).deploy(&options).await?;
    let role: String = deployed.output("role")?;
    let function: String = deployed.output("function")?;
    let group = format!("/aws/lambda/{function}");
    let managed = "arn:aws:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole";
    let may_log = async || -> Result<bool> {
        let attached = iam
            .list_attached_role_policies()
            .role_name(&role)
            .send()
            .await?;
        let managed = attached
            .attached_policies()
            .iter()
            .any(|p| p.policy_arn() == Some(managed));
        let own = granted_or_none(&iam, &role)
            .await
            .iter()
            .any(|(action, resource)| {
                action == "logs:PutLogEvents" && resource.ends_with(&format!("{group}:*"))
            });
        Ok(managed || own)
    };
    logs.delete_log_group()
        .log_group_name(&group)
        .send()
        .await?;
    logs.create_log_group()
        .log_group_name(&group)
        .send()
        .await?;

    // Kill the upgrading deploy at each call that changes something, and
    // check the role may log whatever it left.
    let mut memory = 256;
    for calls in 0.. {
        // As an earlier version of the provider left it.
        iam.attach_role_policy()
            .role_name(&role)
            .policy_arn(managed)
            .send()
            .await?;
        let _ = iam
            .delete_role_policy()
            .role_name(&role)
            .policy_name("spelter-bindings")
            .send()
            .await;
        assert!(may_log().await?);
        memory = if memory == 256 { 512 } else { 256 };
        let (cut, hung) = killed::after(calls, &config);
        let killable = app(memory, cut);
        let finished = tokio::select! {
            result = killable.deploy(&options) => { result?; true }
            () = hung.notified() => false,
        };
        assert!(may_log().await?, "no logging after a kill at call {calls}");
        if !finished {
            app(memory, config.clone()).deploy(&options).await?;
        }
        let attached = iam
            .list_attached_role_policies()
            .role_name(&role)
            .send()
            .await?;
        assert!(attached.attached_policies().is_empty(), "{attached:?}");
        assert!(may_log().await?);
        assert!(app(memory, config.clone()).plan(&options).await?.is_noop());
        if finished {
            assert!(calls > 3, "killed at {calls} points only");
            break;
        }
    }

    // The group made by hand, untagged, is the function's own by its name:
    // nothing refused it, and it goes with the function.
    let arn = format!(
        "{}:log-group:{group}",
        deployed_role_arn_prefix(&iam, &role).await?
    );
    let tags = logs
        .list_tags_for_resource()
        .resource_arn(&arn)
        .send()
        .await?;
    assert!(tags.tags().is_none_or(|t| t.is_empty()), "{tags:?}");
    app(memory, config.clone()).destroy(&options).await?;
    let left = logs
        .describe_log_groups()
        .log_group_name_prefix(&group)
        .send()
        .await?;
    assert!(left.log_groups().is_empty(), "{left:?}");
    Ok(())
}

/// The `arn:PARTITION:logs:REGION:ACCOUNT` prefix of the account a role is
/// in, for the emulator's region.
async fn deployed_role_arn_prefix(iam: &aws_sdk_iam::Client, role: &str) -> Result<String> {
    let role = iam.get_role().role_name(role).send().await?;
    let account = role
        .role()
        .unwrap()
        .arn()
        .split(':')
        .nth(4)
        .unwrap()
        .to_owned();
    Ok(format!("arn:aws:logs:us-east-1:{account}"))
}

/// [`granted`], or nothing when the role has no inline policy.
async fn granted_or_none(iam: &aws_sdk_iam::Client, role: &str) -> Vec<(String, String)> {
    match iam
        .get_role_policy()
        .role_name(role)
        .policy_name("spelter-bindings")
        .send()
        .await
    {
        Ok(_) => granted(iam, role).await,
        Err(_) => Vec::new(),
    }
}
