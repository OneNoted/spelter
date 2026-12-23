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

mod kill;

fn keyed(name: &str) -> Stack {
    Stack::new(name).state_passphrase_env("STATE_PASSPHRASE")
}

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{prefix}-{}-{}", std::process::id(), nanos % 1_000_000)
}

async fn granted(iam: &aws_sdk_iam::Client, role: &str) -> Vec<(String, String)> {
    let policy = iam
        .get_role_policy()
        .role_name(role)
        .policy_name("spelter-bindings")
        .send()
        .await
        .unwrap();
    let document: Value =
        spelter::serde_json::from_str(&kill::percent_decode(policy.policy_document())).unwrap();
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

async fn everything_recorded(app: &spelter::App, options: &Options) -> String {
    let rows = app.resources(options).await.unwrap();
    let outputs = app.outputs(options).await.unwrap();
    format!(
        "{} {}",
        spelter::serde_json::to_string(&rows).unwrap(),
        spelter::serde_json::to_string(&outputs).unwrap()
    )
}

async fn check_log_reader(app: &spelter::App, group: &str, config: &aws_config::SdkConfig) {
    use aws_sdk_cloudwatchlogs::{Client, types::InputLogEvent};
    use spelter::{LogQuery, futures::TryStreamExt};
    use std::time::{SystemTime, UNIX_EPOCH};

    let client = Client::new(config);
    let options = Options::stage("test").include("Api");
    let groups = client
        .describe_log_groups()
        .log_group_name_prefix(group)
        .send()
        .await
        .unwrap();
    let made = groups
        .log_groups()
        .iter()
        .find(|g| g.log_group_name() == Some(group))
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
        .log_group_name(group)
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
        .log_group_name(group)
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
    let app = keyed(stack.as_str())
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
    let group = deployment.resources["ApiLogs"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    check_log_reader(&app, &group, &config).await;
    let role: String = deployment.output("role").unwrap();
    let parameter: String = deployment.output("secrets").unwrap();
    let url: Option<String> = deployment.output("url").unwrap();
    assert!(url.as_ref().is_some_and(|url| url.starts_with("http")));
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

    let grants = &plan.change("Api").unwrap().grants;
    assert_eq!(grants[0].to_string(), "may write logs to ApiLogs");
    let grants = &grants[1..];
    assert_eq!(
        grants.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            "is given max_note_bytes (AWS.Lambda.Variable)",
            "may read Notes",
            "is given token (AWS.Lambda.Secret)",
            "may write to Notes"
        ]
    );
    let planned_bucket = plan.change("Notes").unwrap().target.as_ref().unwrap();
    let object = format!("arn:aws:s3:::{planned_bucket}/*");
    assert_eq!(
        grants[0].allow[0],
        json!({"variable": "MAX_NOTE_BYTES", "value": "4096"})
    );
    assert_eq!(grants[1].allow[0]["actions"], json!(["s3:GetObject"]));
    assert_eq!(grants[1].allow[0]["resources"], json!([object]));
    assert_eq!(grants[1].allow[1]["actions"], json!(["s3:ListBucket"]));
    assert_eq!(grants[3].allow[0]["actions"], json!(["s3:PutObject"]));
    assert_eq!(grants[3].allow[0]["resources"], json!([object]));
    assert!(
        !spelter::serde_json::to_string(&plan)
            .unwrap()
            .contains(&token)
    );

    let live = lambda_client
        .get_function_configuration()
        .function_name(&function)
        .send()
        .await
        .unwrap();
    let variables = live.environment().and_then(|env| env.variables()).unwrap();
    let wiring: Value = spelter::serde_json::from_str(&variables["SPELTER_WIRING"]).unwrap();
    assert_eq!(
        wiring,
        json!({ "read": bucket, "write": bucket, "max_note_bytes": "MAX_NOTE_BYTES" })
    );
    assert_eq!(
        variables.get("MAX_NOTE_BYTES").map(String::as_str),
        Some("4096")
    );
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

    let objects = format!("{bucket_arn}/*");
    let account = deployment.resources["Api"]["role_arn"]
        .as_str()
        .unwrap()
        .split(':')
        .nth(4)
        .unwrap()
        .to_owned();
    let pairs = granted(&iam, &role).await;
    let group = format!("arn:aws:logs:us-east-1:{account}:log-group:{group}:*");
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
    let attached = iam
        .list_attached_role_policies()
        .role_name(&role)
        .send()
        .await
        .unwrap();
    assert!(attached.attached_policies().is_empty(), "{attached:?}");

    let recorded = everything_recorded(&app, &options).await;
    assert!(!recorded.contains(&token), "state holds the secret");
    assert!(recorded.contains("$sealed"));

    assert!(app.plan(&options).await.unwrap().is_noop());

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
        .log_group_name_prefix(deployment.resources["ApiLogs"]["name"].as_str().unwrap())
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
    ssm.put_parameter()
        .name(&parameter)
        .value(json!({ "token": "unreviewed rotation" }).to_string())
        .r#type(ParameterType::SecureString)
        .overwrite(true)
        .send()
        .await
        .unwrap();

    let local = LocalLambda::start().await.unwrap();
    let mut function =
        tokio::process::Command::new(
            std::env::var_os("SPELTER_TEST_BOOTSTRAP")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_notes").into()),
        )
        .envs(local.env("Api", "test"))
        .envs(local.wiring(
            &json!({ "read": bucket, "write": bucket, "max_note_bytes": "MAX_NOTE_BYTES" }),
        ))
        .envs(local.secret_wiring(&parameter, pinned))
        .env("MAX_NOTE_BYTES", "16")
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

        let long = local
            .http_with_headers("PUT", "/shopping", &right, "milk, eggs and bread")
            .await
            .unwrap();
        assert_eq!(
            (long.status, long.text().as_str()),
            (413, "a note is at most 16 bytes\n")
        );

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

struct Rotating;

impl SecretSource for Rotating {
    const NAME: &'static str = "ROTATING_SECRET";

    fn read() -> Result<Secret<String>> {
        Ok(Secret::new(ROTATING.lock().unwrap().clone()))
    }
}

#[derive(Bindings)]
struct VaultDeps {
    #[allow(dead_code)]
    secret: spelter::SecretValue<Rotating>,
}

async fn open(_: &VaultDeps, _: Value) -> spelter::Result<Value> {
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
    let app = keyed(stack.as_str())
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

    assert!(app.plan(&options).await.unwrap().is_noop());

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

static LIMIT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

vars! {
    Limit: usize = |_stack| LIMIT.load(std::sync::atomic::Ordering::SeqCst);
}

static CHANGING: Mutex<String> = Mutex::new(String::new());

struct Changing;

impl SecretSource for Changing {
    const NAME: &'static str = "CHANGING_SECRET";

    fn read() -> Result<Secret<String>> {
        Ok(Secret::new(CHANGING.lock().unwrap().clone()))
    }
}

#[derive(Bindings)]
struct LimitsDeps {
    limit: Var<Limit>,
    secret: SecretValue<Changing>,
}

async fn limits(deps: &LimitsDeps, _: Value) -> spelter::Result<Value> {
    Ok(json!([*deps.limit, deps.secret.expose()]))
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_changed_variable_and_secret_are_planned_and_reach_the_code() -> Result<()> {
    with_local_bootstrap(change_values()).await
}

async fn change_values() {
    let config = spelter_aws::emulator::config().await.unwrap();
    let lambda_client = aws_sdk_lambda::Client::new(&config);
    LIMIT.store(4096, std::sync::atomic::Ordering::SeqCst);
    *CHANGING.lock().unwrap() = "first secret".to_string();

    let stack = unique("notes-values");
    let app = keyed(stack.as_str())
        .state(MemoryState::new())
        .program(|cx| async move {
            let function = cx.add(Function::new("Limits").handler(limits));
            Ok(outputs! { function: function.name })
        });
    let options = Options::stage("test");
    let deployment = app.deploy(&options).await.unwrap();
    let function: String = deployment.output("function").unwrap();

    let environment = || async {
        let live = lambda_client
            .get_function_configuration()
            .function_name(&function)
            .qualifier("live")
            .send()
            .await
            .unwrap();
        live.environment()
            .and_then(|env| env.variables())
            .unwrap()
            .clone()
    };
    let started = || async {
        let deps: LimitsDeps = lambda::testing::cold_start(&config, &environment().await)
            .await
            .unwrap();
        (*deps.limit, deps.secret.expose().clone())
    };
    let env = environment().await;
    assert_eq!(env["LIMIT"], "4096");
    assert!(!env.values().any(|value| value.contains("first secret")));
    assert_eq!(started().await, (4096, "first secret".to_string()));
    assert!(app.plan(&options).await.unwrap().is_noop());

    LIMIT.store(8192, std::sync::atomic::Ordering::SeqCst);
    *CHANGING.lock().unwrap() = "second secret".to_string();
    let plan = app.plan(&options).await.unwrap();
    let rendered = plan.to_string();
    assert_eq!(
        plan.change("Limits").unwrap().action,
        Action::Update,
        "{rendered}"
    );
    assert!(
        rendered.contains("~ is given a different limit (AWS.Lambda.Variable)")
            && rendered.contains(r#"[{"value":"8192","variable":"LIMIT"}]"#),
        "{rendered}"
    );
    assert!(
        rendered.contains("~ is given a different secret (AWS.Lambda.Secret)"),
        "{rendered}"
    );
    assert!(!rendered.contains("second secret"), "{rendered}");

    app.deploy(&options).await.unwrap();
    assert_eq!(environment().await["LIMIT"], "8192");
    assert_eq!(started().await, (8192, "second secret".to_string()));
    let recorded = everything_recorded(&app, &options).await;
    assert!(
        !recorded.contains("first secret") && !recorded.contains("second secret"),
        "{recorded}"
    );
    assert!(app.plan(&options).await.unwrap().is_noop());
    app.destroy(&options).await.unwrap();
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
        keyed(stack.as_str())
            .state(state.clone())
            .program(move |cx| async move {
                let api = cx.add(notes::api().memory(memory));
                Ok(outputs! { name: api.name, arn: api.arn, secrets: api.secrets_parameter })
            })
    };
    let deployed = app(256_u32).deploy(&options).await?;
    let function: String = deployed.output("name")?;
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
                let held = match component {
                    "parameter" => format!("It is held by the owner of parameter {parameter}."),
                    _ => format!("It is held by the owner of {component} {function}."),
                };
                let refused = change
                    .apply_saved(&review, review.digest(), false)
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("lost {component} ownership"))
                    .to_string();
                assert!(refused.contains(&held), "{refused}");
                let refused = change
                    .plan(&options)
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("unowned {component} in plan"))
                    .to_string();
                assert!(refused.contains(&held), "{refused}");
                assert_eq!(change.resources(&options).await?, before);
            } else {
                assert_eq!(change.plan(&options).await?.count(Action::Update), 1);
            }
        }
    }
    change.apply_saved(&review, review.digest(), false).await?;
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
    let found_out = async |what: String| {
        for refused in [
            app(1024_u32).plan(&options).await.map(drop),
            change.drift(&options).await.map(drop),
        ] {
            let refused = refused
                .err()
                .unwrap_or_else(|| panic!("{what} of another instance found out only at apply"))
                .to_string();
            assert!(
                refused.contains(&format!("cannot confirm ownership of {what}"))
                    && refused.contains("different"),
                "{refused}"
            );
        }
    };
    found_out(format!("role {function}")).await;
    assert!(change.destroy(&options).await.is_err());
    iam.get_role().role_name(&function).send().await.unwrap();
    ssm.get_parameter().name(&parameter).send().await.unwrap();
    tag(owner.clone()).await.unwrap();
    ssm.add_tags_to_resource()
        .resource_type(ResourceTypeForTagging::Parameter)
        .resource_id(&parameter)
        .tags(
            aws_sdk_ssm::types::Tag::builder()
                .key(MARKER)
                .value("different")
                .build()?,
        )
        .send()
        .await
        .unwrap();
    found_out(format!("parameter {parameter}")).await;
    ssm.add_tags_to_resource()
        .resource_type(ResourceTypeForTagging::Parameter)
        .resource_id(&parameter)
        .tags(
            aws_sdk_ssm::types::Tag::builder()
                .key(MARKER)
                .value(&owner)
                .build()?,
        )
        .send()
        .await
        .unwrap();
    change.destroy(&options).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_function_someone_else_now_holds_is_reported_as_theirs() -> Result<()> {
    with_local_bootstrap(someone_elses_function()).await?
}

async fn someone_elses_function() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let lambda = aws_sdk_lambda::Client::new(&config);
    let iam = aws_sdk_iam::Client::new(&config);
    let options = Options::stage("test");
    let stack = unique("notes-taken");
    let state = MemoryState::new();
    let app = || logged(&stack, &state, config.clone(), true);
    let function: String = app().deploy(&options).await?.output("function")?;
    let trust = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Service":"lambda.amazonaws.com"},"Action":"sts:AssumeRole"}]}"#;
    let other = iam
        .create_role()
        .role_name(format!("{stack}-other"))
        .assume_role_policy_document(trust)
        .send()
        .await?;
    let other = other.role().unwrap().arn().to_owned();
    lambda
        .update_function_configuration()
        .function_name(&function)
        .role(&other)
        .send()
        .await?;
    let mut version = None;
    for _ in 0..30 {
        match lambda
            .publish_version()
            .function_name(&function)
            .send()
            .await
        {
            Ok(published) => {
                version = published.version().map(str::to_owned);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
    let version = version.expect("Lambda published the version under the other role");
    lambda
        .update_alias()
        .function_name(&function)
        .name("live")
        .function_version(&version)
        .send()
        .await?;
    let arn = kill::behind_alias(&lambda, &function)
        .await?
        .unwrap()
        .function_arn()
        .unwrap()
        .rsplit_once(':')
        .unwrap()
        .0
        .to_owned();
    lambda
        .tag_resource()
        .resource(&arn)
        .tags("spelter:instance", "someone-else")
        .send()
        .await?;
    let report = app().drift(&options).await?;
    assert_eq!(report.resources["Api"], spelter::Drift::Unowned);
    let forced = Options {
        force: true,
        ..Options::stage("test")
    };
    let refused = app().plan(&forced).await.map(drop).unwrap_err().to_string();
    assert!(
        refused.contains(&format!("It is held by the owner of function {function}")),
        "{refused}"
    );
    Ok(())
}

#[derive(Bindings)]
struct Reader {
    #[allow(dead_code)]
    read: s3::GetObject<notes::Notes>,
}

#[derive(Bindings)]
struct Writer {
    #[allow(dead_code)]
    read: s3::GetObject<notes::Notes>,
    #[allow(dead_code)]
    write: s3::PutObject<notes::Notes>,
    #[allow(dead_code)]
    token: spelter::SecretValue<KillToken>,
}

static KILL_TOKEN: Mutex<String> = Mutex::new(String::new());

static KILL_SECRET: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct KillToken;

impl SecretSource for KillToken {
    const NAME: &'static str = "KILL_TEST_TOKEN";

    fn read() -> Result<Secret<String>> {
        Ok(Secret::new(KILL_TOKEN.lock().unwrap().clone()))
    }
}

async fn page<B>(_: &B, _: lambda::Request) -> spelter::Result<String> {
    Ok(String::new())
}

async fn ignore<B>(_: &B, _: Value) -> spelter::Result<Value> {
    Ok(Value::Null)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Code {
    Reader,
    Writer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Target {
    code: Code,
    token: &'static str,
}

const READS: Target = Target {
    code: Code::Reader,
    token: "",
};
const WRITES: Target = Target {
    code: Code::Writer,
    token: "first",
};
const ROTATED: Target = Target {
    code: Code::Writer,
    token: "second",
};

struct Rewired {
    config: aws_config::SdkConfig,
    stack: String,
    state: MemoryState,
    reader: lambda::Build,
    writer: lambda::Build,
    timeout: u32,
    finish: bool,
    codes: Vec<(String, Code)>,
}

impl Rewired {
    async fn new(name: &str, timeout: u32) -> Result<Self> {
        let config = spelter_aws::emulator::config().await?;
        let folder = tempfile_folder();
        let build = |code: Code| {
            let path = folder.join(format!("{code:?}"));
            std::fs::write(&path, format!("#!/bin/sh\n# {code:?}\nexit 1\n")).unwrap();
            lambda::Build::new().prebuilt(path)
        };
        let mut rewired = Rewired {
            config,
            stack: unique(name),
            state: MemoryState::new(),
            reader: build(Code::Reader),
            writer: build(Code::Writer),
            timeout,
            finish: false,
            codes: Vec::new(),
        };
        for target in [READS, WRITES] {
            let plan = rewired
                .app(target, rewired.config.clone())
                .plan(&Options::stage("hashes"))
                .await?;
            let hash = plan
                .change("Api")
                .and_then(|change| change.props.iter().find(|p| p.path == "code"))
                .and_then(|prop| prop.after.as_ref()?["sha256"].as_str().map(str::to_owned))
                .expect("the plan names the code's hash");
            rewired.codes.push((hash, target.code));
        }
        assert_ne!(rewired.codes[0].0, rewired.codes[1].0);
        Ok(rewired)
    }

    fn app(&self, target: Target, config: aws_config::SdkConfig) -> spelter::App {
        *KILL_TOKEN.lock().unwrap() = target.token.to_owned();
        let (reader, writer) = (self.reader.clone(), self.writer.clone());
        let (timeout, finish) = (self.timeout, self.finish);
        keyed(self.stack.as_str())
            .state(self.state.clone())
            .provide(spelter_aws::Aws::from_config(config))
            .program(move |cx| {
                let (reader, writer) = (reader.clone(), writer.clone());
                async move {
                    cx.add(notes::Notes);
                    macro_rules! api {
                        ($bindings:ty, $build:expr) => {{
                            let mut api = Function::new("Api")
                                .handler(page::<$bindings>)
                                .build($build)
                                .timeout(timeout)
                                .url(true)
                                .log_retention(7u32);
                            if finish {
                                api = api.let_old_invocations_finish();
                            }
                            let api = cx.add(api);
                            outputs! { url: api.url, function: api.name }
                        }};
                    }
                    Ok(match target.code {
                        Code::Reader => api!(Reader, reader),
                        Code::Writer => api!(Writer, writer),
                    })
                }
            })
    }

    async fn deploy(&self, target: Target) -> Result<spelter::Deployment> {
        self.app(target, self.config.clone())
            .deploy(&Options::stage("test"))
            .await
    }

    async fn killable(&self, target: Target, kill: &kill::Kill) -> Result<bool> {
        let app = self.app(target, kill.config.clone());
        let options = Options::stage("test");
        Ok(tokio::select! {
            result = app.deploy(&options) => { result?; true }
            () = kill.hung.notified() => false,
        })
    }

    async fn callers_can_start(&self) -> Result<Option<Code>> {
        let lambda = aws_sdk_lambda::Client::new(&self.config);
        let iam = aws_sdk_iam::Client::new(&self.config);
        let logs = aws_sdk_cloudwatchlogs::Client::new(&self.config);
        let Some(function) = kill::function_named(&lambda, &format!("{}-Api-", self.stack)).await?
        else {
            return Ok(None);
        };
        let Some(live) = kill::behind_alias(&lambda, &function).await? else {
            return Ok(None);
        };
        let hash = kill::code_hash(live.code_sha256())?;
        let code = self
            .codes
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
            Code::Reader => lambda::testing::cold_start::<Reader>(&self.config, &environment)
                .await
                .map(drop),
            Code::Writer => lambda::testing::cold_start::<Writer>(&self.config, &environment)
                .await
                .map(drop),
        }
        .map_err(|error| {
            error.context(format!("a cold start of the {code:?} code callers reach"))
        })?;
        let account = live.function_arn().unwrap().split(':').nth(4).unwrap();
        let wiring: Value = spelter::serde_json::from_str(&environment["SPELTER_WIRING"]).unwrap();
        let bucket = wiring["read"].as_str().unwrap();
        let group = logs_to(&live);
        let needs = self.needs(code, (account, &function, &group), bucket);
        let granted = kill::granted(&iam, &function).await;
        let missing: Vec<_> = needs.difference(&granted).collect();
        assert!(
            missing.is_empty(),
            "the {code:?} code callers reach may not {missing:?}"
        );
        assert!(
            kill::log_group(&logs, &group).await?.is_some(),
            "callers reach {function}, which has no log group"
        );
        Ok(Some(code))
    }

    fn needs(
        &self,
        code: Code,
        (account, function, group): (&str, &str, &str),
        bucket: &str,
    ) -> std::collections::BTreeSet<(String, String)> {
        let objects = format!("arn:aws:s3:::{bucket}/*");
        let mut extra = vec![
            ("s3:GetObject", objects.clone()),
            ("s3:ListBucket", format!("arn:aws:s3:::{bucket}")),
        ];
        if code == Code::Writer {
            extra.push(("s3:PutObject", objects));
            extra.push((
                "ssm:GetParameter",
                format!("arn:aws:ssm:us-east-1:{account}:parameter/spelter/{function}/secrets"),
            ));
        }
        kill::needs(account, group, extra)
    }

    async fn settled(&self, target: Target, when: &str) -> Result<()> {
        let lambda = aws_sdk_lambda::Client::new(&self.config);
        let iam = aws_sdk_iam::Client::new(&self.config);
        let ssm = aws_sdk_ssm::Client::new(&self.config);
        let logs = aws_sdk_cloudwatchlogs::Client::new(&self.config);
        assert_eq!(self.callers_can_start().await?, Some(target.code), "{when}");
        let plan = self
            .app(target, self.config.clone())
            .plan(&Options::stage("test"))
            .await?;
        assert!(plan.is_noop(), "{when}: {plan}");
        let function = kill::function_named(&lambda, &format!("{}-Api-", self.stack))
            .await?
            .unwrap();
        let live = kill::behind_alias(&lambda, &function).await?.unwrap();
        let account = live.function_arn().unwrap().split(':').nth(4).unwrap();
        let wiring: Value = spelter::serde_json::from_str(
            &live.environment().unwrap().variables().unwrap()["SPELTER_WIRING"],
        )
        .unwrap();
        let group = logs_to(&live);
        let needs = self.needs(
            target.code,
            (account, &function, &group),
            wiring["read"].as_str().unwrap(),
        );
        assert_eq!(kill::granted(&iam, &function).await, needs, "{when}");
        let parameter = ssm
            .get_parameter()
            .name(format!("/spelter/{function}/secrets"))
            .send()
            .await;
        assert_eq!(parameter.is_ok(), target.code == Code::Writer, "{when}");
        let versions = kill::published(&lambda, &function).await?;
        assert!(versions.len() <= 3, "{when}: versions {versions:?}");
        assert_eq!(
            kill::log_group(&logs, &group).await?,
            Some(Some(7)),
            "{when}"
        );
        let on_alias = lambda
            .get_function_url_config()
            .function_name(&function)
            .qualifier("live")
            .send()
            .await;
        assert!(on_alias.is_ok(), "{when}: the alias has no URL");
        let unqualified = lambda
            .get_function_url_config()
            .function_name(&function)
            .send()
            .await;
        assert!(unqualified.is_err(), "{when}: $LATEST has a URL");
        Ok(())
    }
}

fn logs_to(
    version: &aws_sdk_lambda::operation::get_function_configuration::GetFunctionConfigurationOutput,
) -> String {
    let config = version.logging_config();
    let group = config.and_then(|config| config.log_group());
    group
        .expect("Lambda reports where a version logs")
        .to_owned()
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn callers_reach_new_code_and_wiring_together_even_when_a_deploy_is_killed() -> Result<()> {
    rewire().await
}

async fn rewire() -> Result<()> {
    let _alone = KILL_SECRET.lock().await;
    let rewired = Rewired::new("notes-rewire", 1).await?;

    let mut points = Vec::new();
    let mut kills = 0;
    for calls in 0.. {
        rewired
            .app(READS, rewired.config.clone())
            .destroy(&Options::stage("test"))
            .await?;
        let kill = kill::after(calls, &rewired.config);
        let finished = rewired.killable(READS, &kill).await?;
        let when = format!("after a kill at call {calls} of the first deploy");
        let reached = rewired
            .callers_can_start()
            .await
            .map_err(|e| e.context(when.clone()))?;
        assert!(reached.is_none_or(|code| code == Code::Reader), "{when}");
        if !finished {
            kills += 1;
            rewired.deploy(READS).await?;
        }
        rewired.settled(READS, &when).await?;
        if finished {
            let seen = kill.seen.lock().unwrap().clone();
            assert!(seen.iter().any(|op| op == "CreateAlias"), "{seen:?}");
            points.push(("first deploy", kills));
            break;
        }
    }

    let changes = [
        ("adding a binding and a secret", READS, WRITES),
        ("changing the secret", WRITES, ROTATED),
        ("removing a binding and the secret", ROTATED, READS),
    ];
    let mut killed = [0; 3];
    let mut done = [false; 3];
    for calls in 0.. {
        for (index, (name, from, to)) in changes.iter().enumerate() {
            let when = format!("after a kill at call {calls} while {name}");
            assert_eq!(
                rewired.callers_can_start().await?,
                Some(from.code),
                "{when}"
            );
            if done[index] {
                rewired.deploy(*to).await?;
                rewired.settled(*to, &when).await?;
                continue;
            }
            let kill = kill::after(calls, &rewired.config);
            let finished = rewired.killable(*to, &kill).await?;
            let reached = rewired
                .callers_can_start()
                .await
                .map_err(|e| e.context(when.clone()))?;
            assert!(
                reached == Some(from.code) || reached == Some(to.code),
                "{when}: callers reach {reached:?}"
            );
            if finished {
                done[index] = true;
                let seen = kill.seen.lock().unwrap().clone();
                assert!(
                    seen.iter().any(|op| op == "UpdateAlias"),
                    "{name} never moved the alias: {seen:?}"
                );
            } else {
                killed[index] += 1;
                rewired.deploy(*to).await?;
            }
            rewired.settled(*to, &when).await?;
        }
        if done.iter().all(|d| *d) {
            break;
        }
    }
    for (index, (name, _, _)) in changes.iter().enumerate() {
        points.push((name, killed[index]));
    }
    let total: usize = points.iter().map(|(_, n)| n).sum();
    println!("killed {total} deploys, at every call that changes something: {points:?}");
    for (name, count) in &points {
        assert!(*count >= 4, "{name} was killed at {count} points only");
    }
    rewired
        .app(READS, rewired.config.clone())
        .destroy(&Options::stage("test"))
        .await?;
    let lambda = aws_sdk_lambda::Client::new(&rewired.config);
    assert!(
        kill::function_named(&lambda, &format!("{}-Api-", rewired.stack))
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn ten_deploys_that_stop_between_publishing_and_pruning_leave_at_most_three_versions()
-> Result<()> {
    let _alone = KILL_SECRET.lock().await;
    let rewired = Rewired::new("notes-versions", 1).await?;
    rewired.deploy(READS).await?;
    let lambda = aws_sdk_lambda::Client::new(&rewired.config);
    let function = kill::function_named(&lambda, &format!("{}-Api-", rewired.stack))
        .await?
        .unwrap();
    let mut target = READS;
    for attempt in 0..10 {
        target = [WRITES, ROTATED, READS][attempt % 3];
        let stop = if attempt % 2 == 0 {
            "PublishVersion"
        } else {
            "UpdateAlias"
        };
        let kill = kill::after_operation(stop, &rewired.config);
        let finished = rewired.killable(target, &kill).await?;
        let seen = kill.seen.lock().unwrap().clone();
        assert!(!finished, "nothing was killed after {stop}: {seen:?}");
        assert_eq!(seen.last().map(String::as_str), Some(stop), "{seen:?}");
        rewired.callers_can_start().await?;
        let versions = kill::published(&lambda, &function).await?;
        assert!(
            versions.len() <= 3,
            "{} versions after {} deploys stopped after {stop}: {versions:?}",
            versions.len(),
            attempt + 1
        );
    }
    rewired.deploy(target).await?;
    rewired
        .settled(target, "after the deploy that finished")
        .await?;
    rewired
        .app(target, rewired.config.clone())
        .destroy(&Options::stage("test"))
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_deploy_stopped_while_it_waits_is_finished_by_the_next_without_waiting_again()
-> Result<()> {
    let _alone = KILL_SECRET.lock().await;
    let rewired = Rewired::new("notes-drain", 30).await?;
    rewired.deploy(WRITES).await?;
    let lambda = aws_sdk_lambda::Client::new(&rewired.config);
    let iam = aws_sdk_iam::Client::new(&rewired.config);
    let ssm = aws_sdk_ssm::Client::new(&rewired.config);
    let function = kill::function_named(&lambda, &format!("{}-Api-", rewired.stack))
        .await?
        .unwrap();
    let writes = |granted: &std::collections::BTreeSet<(String, String)>| {
        granted.iter().any(|(action, _)| action == "s3:PutObject")
    };

    let kill = kill::after(1 << 30, &rewired.config);
    let app = rewired.app(READS, kill.config.clone());
    let options = Options::stage("test");
    let deploy = app.deploy(&options);
    let moved = async {
        while !kill
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|op| op == "UpdateAlias")
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    };
    tokio::select! {
        result = deploy => panic!("the deploy did not wait: {:?}", result.map(drop)),
        () = moved => {}
    }
    assert_eq!(rewired.callers_can_start().await?, Some(Code::Reader));
    assert!(writes(&kill::granted(&iam, &function).await));
    let parameter = format!("/spelter/{function}/secrets");
    assert!(ssm.get_parameter().name(&parameter).send().await.is_ok());
    assert_eq!(kill::published(&lambda, &function).await?.len(), 2);

    let started = std::time::Instant::now();
    rewired.deploy(READS).await?;
    let took = started.elapsed();
    assert!(
        (Duration::from_secs(15)..Duration::from_secs(28)).contains(&took),
        "the next deploy took {took:?}, for the 20 seconds that remained of a 30 second wait"
    );
    assert!(!writes(&kill::granted(&iam, &function).await));
    assert!(ssm.get_parameter().name(&parameter).send().await.is_err());
    rewired.settled(READS, "after the interrupted wait").await?;
    assert_eq!(kill::published(&lambda, &function).await?.len(), 1);
    rewired
        .app(READS, rewired.config.clone())
        .destroy(&options)
        .await?;
    Ok(())
}

async fn draining(lambda: &aws_sdk_lambda::Client, function: &str) -> Result<(String, u64)> {
    let alias = lambda
        .get_alias()
        .function_name(function)
        .name("live")
        .send()
        .await?;
    let description = alias.description().unwrap_or_default();
    description
        .split_once(" Version ")
        .and_then(|(_, rest)| rest.split_once(" may run until "))
        .and_then(|(version, rest)| {
            let until = rest.split(' ').next()?.parse().ok()?;
            Some((version.to_owned(), until))
        })
        .ok_or_else(|| spelter::Error::msg(format!("the alias does not say: {description:?}")))
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_version_still_draining_stays_until_its_time_is_up_when_the_next_deploy_comes_at_once()
-> Result<()> {
    let _alone = KILL_SECRET.lock().await;
    let mut rewired = Rewired::new("notes-early", 20).await?;
    rewired.deploy(READS).await?;
    let lambda = aws_sdk_lambda::Client::new(&rewired.config);
    let function = kill::function_named(&lambda, &format!("{}-Api-", rewired.stack))
        .await?
        .unwrap();

    rewired.timeout = 5;
    let before = release_now();
    rewired.deploy(WRITES).await?;
    let (old, until) = draining(&lambda, &function).await?;
    assert!(
        (before + 20..=release_now() + 20).contains(&until),
        "{old} drains until {until}, not 20 seconds after {before}"
    );

    let deploy = rewired.deploy(READS);
    let watch = async {
        let mut seen = 0;
        loop {
            let versions = kill::published(&lambda, &function).await?;
            let now = release_now();
            if now >= until {
                return Ok::<_, spelter::Error>(seen);
            }
            assert!(
                versions.contains(&old),
                "version {old} was deleted {} seconds before its drain was up: {versions:?}",
                until - now
            );
            seen += 1;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let (deployed, watched) = tokio::join!(deploy, watch);
    deployed?;
    assert!(
        watched? > 0,
        "the drain of {old} was over before the watch first looked; run it again"
    );
    assert!(release_now() >= until, "the deploy did not wait for {old}");
    let versions = kill::published(&lambda, &function).await?;
    assert!(
        !versions.contains(&old),
        "{old} outlived its drain: {versions:?}"
    );
    rewired.settled(READS, "after the second move").await?;
    rewired
        .app(READS, rewired.config.clone())
        .destroy(&Options::stage("test"))
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_deploy_waits_at_most_a_minute_for_old_invocations_unless_asked_to_let_them_finish()
-> Result<()> {
    let _alone = KILL_SECRET.lock().await;
    let lambda_client = aws_sdk_lambda::Client::new(&spelter_aws::emulator::config().await?);
    for (finish, expected) in [(false, 60), (true, 120)] {
        let mut rewired = Rewired::new("notes-cap", 120).await?;
        rewired.finish = finish;
        rewired.deploy(READS).await?;
        let before = release_now();
        rewired.deploy(WRITES).await?;
        let function = kill::function_named(&lambda_client, &format!("{}-Api-", rewired.stack))
            .await?
            .unwrap();
        let alias = lambda_client
            .get_alias()
            .function_name(&function)
            .name("live")
            .send()
            .await?;
        let description = alias.description().unwrap_or_default();
        let until: u64 = description
            .split(" may run until ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or_else(|| panic!("the alias does not say: {description:?}"));
        assert!(
            (before + expected..=release_now() + expected).contains(&until),
            "with let_old_invocations_finish {finish}, the old version drains until {until}, not {expected} seconds after {before}"
        );
        rewired
            .app(WRITES, rewired.config.clone())
            .destroy(&Options::stage("test"))
            .await?;
    }
    Ok(())
}

fn release_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn tempfile_folder() -> std::path::PathBuf {
    let folder = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(unique("code"));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_log_group_changed_or_deleted_by_hand_is_drift_and_one_made_by_someone_else_is_not_taken()
-> Result<()> {
    with_local_bootstrap(log_group_drift()).await?
}

async fn log_group_drift() -> Result<()> {
    use spelter_aws::logs;
    let config = spelter_aws::emulator::config().await?;
    let client = aws_sdk_cloudwatchlogs::Client::new(&config);
    let stack = unique("notes-groups");
    let audit = format!("/audit/{stack}");
    let options = Options::stage("test");
    let state = MemoryState::new();
    let app = |adopt: bool| {
        let audit = audit.clone();
        Stack::new(stack.as_str())
            .state(state.clone())
            .provide(spelter_aws::Aws::from_config(config.clone()))
            .program(move |cx| {
                let audit = audit.clone();
                async move {
                    let api = cx.add(
                        Function::new("Api")
                            .handler(ignore::<()>)
                            .log_retention(7u32),
                    );
                    if adopt {
                        cx.add(logs::Group::new("Audit").name(audit).retention(30u32));
                    }
                    Ok(outputs! { function: api.name })
                }
            })
    };
    let deployed = app(false).deploy(&options).await?;
    let group = deployed.resources["ApiLogs"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let retention =
        async || -> Result<Option<i32>> { Ok(kill::log_group(&client, &group).await?.flatten()) };
    assert_eq!(retention().await?, Some(7));

    client
        .put_retention_policy()
        .log_group_name(&group)
        .retention_in_days(30)
        .send()
        .await?;
    let report = app(false).drift(&options).await?;
    assert_eq!(report.resources["ApiLogs"], spelter::Drift::Changed);
    let plan = app(false).plan(&options).await?;
    assert_eq!(
        plan.change("ApiLogs").unwrap().action,
        Action::Update,
        "{plan}"
    );
    app(false).deploy(&options).await?;
    assert_eq!(retention().await?, Some(7));

    client
        .delete_log_group()
        .log_group_name(&group)
        .send()
        .await?;
    let report = app(false).drift(&options).await?;
    assert_eq!(report.resources["ApiLogs"], spelter::Drift::Missing);
    let plan = app(false).plan(&options).await?;
    assert_eq!(
        plan.change("ApiLogs").unwrap().action,
        Action::Create,
        "{plan}"
    );
    app(false).deploy(&options).await?;
    assert_eq!(retention().await?, Some(7));
    assert!(app(false).plan(&options).await?.is_noop());

    client
        .create_log_group()
        .log_group_name(&audit)
        .send()
        .await?;
    let refused = app(true).deploy(&options).await.unwrap_err();
    assert!(refused.to_string().contains("--adopt"), "{refused}");
    app(true)
        .deploy(&Options {
            adopt: true,
            ..Options::stage("test")
        })
        .await?;
    let found = async |name: &str| -> Result<Option<Option<i32>>> {
        let groups = client
            .describe_log_groups()
            .log_group_name_prefix(name)
            .send()
            .await?;
        Ok(groups
            .log_groups()
            .iter()
            .find(|g| g.log_group_name() == Some(name))
            .map(|g| g.retention_in_days()))
    };
    assert_eq!(found(&audit).await?, Some(Some(30)));
    app(true).destroy(&options).await?;
    assert_eq!(found(&group).await?, None);
    assert_eq!(found(&audit).await?, None);
    Ok(())
}

fn logged(
    stack: &str,
    state: &MemoryState,
    config: aws_config::SdkConfig,
    with_function: bool,
) -> spelter::App {
    Stack::new(stack)
        .state(state.clone())
        .provide(spelter_aws::Aws::from_config(config))
        .program(move |cx| async move {
            if !with_function {
                return Ok(outputs! {});
            }
            let api = cx.add(
                Function::new("Api")
                    .handler(ignore::<()>)
                    .log_retention(7u32),
            );
            Ok(outputs! { function: api.name })
        })
}

async fn groups_named(logs: &aws_sdk_cloudwatchlogs::Client, prefix: &str) -> Result<Vec<String>> {
    let found = logs
        .describe_log_groups()
        .log_group_name_prefix(prefix)
        .send()
        .await?;
    Ok(found
        .log_groups()
        .iter()
        .filter_map(|g| g.log_group_name().map(str::to_owned))
        .collect())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_group_made_before_its_function_goes_when_the_program_drops_the_function() -> Result<()> {
    with_local_bootstrap(group_made_early()).await?
}

async fn group_made_early() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let logs = aws_sdk_cloudwatchlogs::Client::new(&config);
    let lambda = aws_sdk_lambda::Client::new(&config);
    let options = Options::stage("test");
    for removal in ["leaving the program", "destroying the stage"] {
        let stack = unique("notes-early-group");
        let state = MemoryState::new();
        let prefix = format!("/aws/lambda/{stack}-ApiLogs-");
        let kill = kill::after_operation("CreateLogGroup", &config);
        let app = logged(&stack, &state, kill.config.clone(), true);
        tokio::select! {
            result = app.deploy(&options) => panic!("the deploy was not killed: {:?}", result.map(drop)),
            () = kill.hung.notified() => {}
        }
        let made = groups_named(&logs, &prefix).await?;
        assert_eq!(made.len(), 1, "{made:?}");
        assert!(
            kill::function_named(&lambda, &format!("{stack}-Api-"))
                .await?
                .is_none(),
            "the function was made before its log group"
        );
        match removal {
            "leaving the program" => {
                logged(&stack, &state, config.clone(), false)
                    .deploy(&options)
                    .await?;
            }
            _ => {
                logged(&stack, &state, config.clone(), true)
                    .destroy(&options)
                    .await?;
            }
        }
        assert!(
            kill::function_named(&lambda, &format!("{stack}-Api-"))
                .await?
                .is_none()
        );
        let left = groups_named(&logs, &prefix).await?;
        assert!(left.is_empty(), "after {removal}, {left:?} is left");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_function_log_group_tagged_by_another_instance_is_not_touched() -> Result<()> {
    with_local_bootstrap(group_of_another_instance()).await?
}

async fn group_of_another_instance() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let logs = aws_sdk_cloudwatchlogs::Client::new(&config);
    let lambda = aws_sdk_lambda::Client::new(&config);
    let options = Options::stage("test");
    for way_out in ["given back", "forgotten"] {
        let stack = unique("notes-other-group");
        let state = MemoryState::new();
        let app = || logged(&stack, &state, config.clone(), true);
        let deployed = app().deploy(&options).await?;
        let function: String = deployed.output("function")?;
        let attrs = &deployed.resources["ApiLogs"];
        let group = attrs["name"].as_str().unwrap().to_owned();
        let arn = attrs["arn"].as_str().unwrap().to_owned();
        logs.tag_resource()
            .resource_arn(&arn)
            .tags("spelter:instance", "someone-else")
            .send()
            .await?;

        let report = app().drift(&options).await?;
        assert_eq!(report.resources["ApiLogs"], spelter::Drift::Unowned);
        let refused = app().deploy(&options).await.unwrap_err().to_string();
        assert!(
            refused.contains("ApiLogs: something else holds its object now")
                && refused.contains("Give it back to ApiLogs")
                && refused.contains("cargo spelter state delete ApiLogs"),
            "{refused}"
        );
        let refused = app().destroy(&options).await.unwrap_err().to_string();
        assert!(
            refused.contains("ApiLogs no longer owns")
                && refused.contains("Give it back to ApiLogs")
                && refused.contains("cargo spelter state delete ApiLogs"),
            "{refused}"
        );
        assert_eq!(
            groups_named(&logs, &group).await?,
            std::slice::from_ref(&group)
        );

        if way_out == "given back" {
            logs.untag_resource()
                .resource_arn(&arn)
                .tag_keys("spelter:instance")
                .send()
                .await?;
            assert!(app().plan(&options).await?.is_noop());
            app().destroy(&options).await?;
            assert!(groups_named(&logs, &group).await?.is_empty());
        } else {
            app().forget_state(&options, "ApiLogs").await?;
            app().destroy(&options).await?;
            assert!(
                kill::function_named(&lambda, &function).await?.is_none(),
                "the function is still there"
            );
            assert_eq!(
                groups_named(&logs, &group).await?,
                std::slice::from_ref(&group),
                "the function's delete took a group tagged by another instance"
            );
            logs.delete_log_group()
                .log_group_name(&group)
                .send()
                .await?;
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn an_untagged_group_is_taken_only_with_adopt() -> Result<()> {
    with_local_bootstrap(untagged_group()).await?
}

async fn untagged_group() -> Result<()> {
    use spelter_aws::logs;
    let config = spelter_aws::emulator::config().await?;
    let client = aws_sdk_cloudwatchlogs::Client::new(&config);
    let options = Options::stage("test");

    let refuse = async |stack: String, id: &'static str, group: String| {
        let refused = Stack::new(stack.as_str())
            .state(MemoryState::new())
            .provide(spelter_aws::Aws::from_config(config.clone()))
            .program(move |cx| {
                let group = group.clone();
                async move {
                    cx.add(logs::Group::new(id).name(group).retention(1u32));
                    Ok(outputs! {})
                }
            })
            .deploy(&options)
            .await
            .map(drop)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("already exists") && refused.contains("--adopt"),
            "{refused}"
        );
    };

    let stack = unique("notes-untagged");
    let group = format!("/aws/lambda/{stack}-nobody");
    client
        .create_log_group()
        .log_group_name(&group)
        .send()
        .await?;
    refuse(stack, "Taken", group.clone()).await;
    client
        .delete_log_group()
        .log_group_name(&group)
        .send()
        .await?;

    let tags_of = async |group: &str| -> Result<Vec<String>> {
        let found = client
            .describe_log_groups()
            .log_group_name_prefix(group)
            .send()
            .await?;
        let arn = found.log_groups()[0].log_group_arn().unwrap().to_owned();
        let tags = client
            .list_tags_for_resource()
            .resource_arn(&arn)
            .send()
            .await?;
        let mut keys: Vec<String> = tags
            .tags()
            .into_iter()
            .flatten()
            .map(|t| t.0.clone())
            .collect();
        keys.sort();
        keys.push(arn);
        Ok(keys)
    };
    let strip = async |group: &str| -> Result<String> {
        let mut keys = tags_of(group).await?;
        let arn = keys.pop().unwrap();
        client
            .untag_resource()
            .resource_arn(&arn)
            .set_tag_keys(Some(keys))
            .send()
            .await?;
        Ok(arn)
    };

    let stack = unique("notes-untagged-own");
    let state = MemoryState::new();
    let app = || logged(&stack, &state, config.clone(), true);
    let deployed = app().deploy(&options).await?;
    let group = deployed.resources["ApiLogs"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let arn = strip(&group).await?;
    if let Err(error) = app().plan(&options).await {
        panic!("a group applied before stopped being this stack's: {error}");
    }
    refuse(unique("notes-untagged-other"), "ApiLogs", group.clone()).await;
    assert_eq!(tags_of(&group).await?, std::slice::from_ref(&arn));
    assert_eq!(kill::log_group(&client, &group).await?, Some(Some(7)));
    let refused = app()
        .forget_state(&options, "ApiLogs")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("Api still depends on ApiLogs"),
        "{refused}"
    );
    app().destroy(&options).await?;
    assert!(
        groups_named(&client, &group).await?.is_empty(),
        "the destroy left the function's untagged group"
    );

    let stack = unique("notes-untagged-fixed");
    let name = format!("/spelter-tests/{stack}/audit");
    let state = MemoryState::new();
    let app = || {
        let name = name.clone();
        Stack::new(stack.as_str())
            .state(state.clone())
            .provide(spelter_aws::Aws::from_config(config.clone()))
            .program(move |cx| {
                let name = name.clone();
                async move {
                    cx.add(logs::Group::new("Audit").name(name));
                    Ok(outputs! {})
                }
            })
    };
    app().deploy(&options).await?;
    strip(&name).await?;
    if let Err(error) = app().plan(&options).await {
        panic!("a group applied before stopped being this stack's: {error}");
    }
    app().forget_state(&options, "Audit").await?;
    let refused = app().deploy(&options).await.map(drop).unwrap_err();
    assert!(refused.to_string().contains("--adopt"), "{refused}");
    app()
        .deploy(&Options {
            adopt: true,
            ..Options::stage("test")
        })
        .await?;
    let mut keys = tags_of(&name).await?;
    keys.pop();
    assert!(
        keys.iter().any(|key| key == "spelter:instance"),
        "the group was not tagged as this stack's: {keys:?}"
    );
    app().destroy(&options).await?;
    assert!(groups_named(&client, &name).await?.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_function_writes_to_the_group_its_plan_names() -> Result<()> {
    with_local_bootstrap(writes_to_its_group()).await?
}

async fn writes_to_its_group() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let lambda = aws_sdk_lambda::Client::new(&config);
    let iam = aws_sdk_iam::Client::new(&config);
    let options = Options::stage("test");
    let stack = unique("notes-logging");
    let app = logged(&stack, &MemoryState::new(), config.clone(), true);
    let (plan, review) = app.save_plan(&options).await?;
    let planned = plan.change("ApiLogs").unwrap().target.clone().unwrap();
    let (deployed, _) = app.apply_saved(&review, review.digest(), false).await?;
    let group = &deployed.resources["ApiLogs"];
    assert_eq!(group["name"], planned);
    assert_eq!(deployed.resources["Api"]["log_group"], planned);
    let function: String = deployed.output("function")?;
    let live = kill::behind_alias(&lambda, &function).await?.unwrap();
    assert_eq!(logs_to(&live), planned);
    let streams = format!("{}:*", group["arn"].as_str().unwrap());
    assert_eq!(
        granted(&iam, &function).await,
        [
            ("logs:CreateLogStream".to_owned(), streams.clone()),
            ("logs:PutLogEvents".to_owned(), streams)
        ]
    );
    assert!(app.plan(&options).await?.is_noop());
    app.destroy(&options).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_replaced_function_takes_its_log_history_with_it() -> Result<()> {
    with_local_bootstrap(replaced_with_its_history()).await?
}

async fn replaced_with_its_history() -> Result<()> {
    use spelter::ResourceExt;
    let config = spelter_aws::emulator::config().await?;
    let client = aws_sdk_cloudwatchlogs::Client::new(&config);
    let lambda = aws_sdk_lambda::Client::new(&config);
    let options = Options::stage("test");
    let stack = unique("notes-replaced");
    let state = MemoryState::new();
    let app = |west: bool| {
        Stack::new(stack.as_str())
            .state(state.clone())
            .provide(spelter_aws::Aws::from_config(config.clone()))
            .provide_as("west", spelter_aws::Aws::from_config(config.clone()))
            .program(move |cx| async move {
                let mut api = Function::new("Api")
                    .handler(ignore::<()>)
                    .log_retention(7u32);
                if west {
                    api = api.provider("west");
                }
                let api = cx.add(api);
                Ok(outputs! { function: api.name })
            })
    };
    let first = app(false).deploy(&options).await?;
    let before = first.resources["ApiLogs"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let plan = app(true).plan(&options).await?;
    for id in ["Api", "ApiLogs"] {
        assert_eq!(plan.change(id).unwrap().action, Action::Replace, "{plan}");
    }
    let logs = plan.change("ApiLogs").unwrap();
    let lines: Vec<String> = logs.lines.iter().map(|l| l.text(logs.action)).collect();
    assert!(
        lines.iter().any(|line| line
            == "this also deletes the log history in it; none of it is copied to the replacement"),
        "{lines:?}"
    );
    let second = app(true).deploy(&options).await?;
    let after = second.resources["ApiLogs"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(after, before);
    assert!(
        groups_named(&client, &before).await?.is_empty(),
        "the replaced function's log history outlived it"
    );
    assert_eq!(kill::log_group(&client, &after).await?, Some(Some(7)));
    let function: String = second.output("function")?;
    let live = kill::behind_alias(&lambda, &function).await?.unwrap();
    assert_eq!(logs_to(&live), after);
    app(true).destroy(&options).await?;
    assert!(
        groups_named(&client, &format!("/aws/lambda/{stack}-"))
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_stage_written_with_a_separate_log_group_row_deploys_and_destroys() -> Result<()> {
    with_local_bootstrap(stage_with_a_group_row()).await?
}

async fn as_1084a95_left_it(
    app: &spelter::App,
    config: &aws_config::SdkConfig,
    function: &str,
) -> Result<spelter::StateArchive> {
    let options = Options::stage("test");
    let client = aws_sdk_cloudwatchlogs::Client::new(config);
    let lambda = aws_sdk_lambda::Client::new(config);
    let iam = aws_sdk_iam::Client::new(config);
    let mut archive = spelter::serde_json::to_value(app.export_state(&options).await?)?;
    let made = archive["rows"]["ApiLogs"]["current"]["attrs"]["arn"]
        .as_str()
        .unwrap()
        .to_owned();
    let group = format!("/aws/lambda/{function}");
    let tags = client
        .list_tags_for_resource()
        .resource_arn(&made)
        .send()
        .await?;
    client
        .create_log_group()
        .log_group_name(&group)
        .set_tags(tags.tags().cloned())
        .send()
        .await?;
    client
        .put_retention_policy()
        .log_group_name(&group)
        .retention_in_days(7)
        .send()
        .await?;
    let made_name = archive["rows"]["ApiLogs"]["current"]["attrs"]["name"].clone();
    client
        .delete_log_group()
        .log_group_name(made_name.as_str().unwrap())
        .send()
        .await?;
    let arn = made.replace(made_name.as_str().unwrap(), &group);
    lambda
        .update_function_configuration()
        .function_name(function)
        .logging_config(
            aws_sdk_lambda::types::LoggingConfig::builder()
                .log_group(&group)
                .build(),
        )
        .send()
        .await?;
    let statement = json!({
        "Effect": "Allow",
        "Action": ["logs:CreateLogStream", "logs:PutLogEvents"],
        "Resource": [format!("{arn}:*")],
    });
    iam.put_role_policy()
        .role_name(function)
        .policy_name("spelter-bindings")
        .policy_document(json!({"Version": "2012-10-17", "Statement": [statement]}).to_string())
        .send()
        .await?;
    let logs = &mut archive["rows"]["ApiLogs"];
    logs["links"] = json!([
        {"pointer": "/props/name", "source": {"resource": "Api", "path": ["name"]}, "computed": true},
        {"pointer": "/props/function", "source": {"resource": "Api", "path": ["name"]}, "computed": false},
    ]);
    let current = &mut logs["current"];
    current["inputs"]["props"] = json!({"name": group, "retention": 7, "function": function});
    current["attrs"] = json!({"name": group, "arn": arn, "retention": 7});
    current["upstream"] = json!(["Api"]);
    let api = &mut archive["rows"]["Api"];
    if let Some(links) = api["links"].as_array_mut() {
        links.retain(|link| link["source"]["resource"] != "ApiLogs");
    }
    let current = &mut api["current"];
    current["upstream"] = json!([]);
    current["attrs"]
        .as_object_mut()
        .unwrap()
        .remove("log_group");
    current["inputs"]["given"]
        .as_object_mut()
        .unwrap()
        .remove("@logs");
    current["access"]["logs"] = json!({
        "effect": "Allow",
        "actions": ["logs:CreateLogStream", "logs:PutLogEvents"],
        "resources": [format!("{arn}:*")],
    });
    Ok(spelter::serde_json::from_value(archive)?)
}

async fn stage_with_a_group_row() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let client = aws_sdk_cloudwatchlogs::Client::new(&config);
    let lambda = aws_sdk_lambda::Client::new(&config);
    let options = Options::stage("test");
    let stack = unique("notes-legacy");
    let built = logged(&stack, &MemoryState::new(), config.clone(), true);
    let function: String = built.deploy(&options).await?.output("function")?;
    let archive = as_1084a95_left_it(&built, &config, &function).await?;
    let old = format!("/aws/lambda/{function}");
    let state = MemoryState::new();
    let app = || logged(&stack, &state, config.clone(), true);
    app().import_state(&options, &archive).await?;
    let ours = format!("/aws/lambda/{stack}-");
    assert_eq!(
        groups_named(&client, &ours).await?,
        std::slice::from_ref(&old)
    );

    let plan = app().plan(&options).await?;
    let logs = plan.change("ApiLogs").unwrap();
    assert_eq!(logs.action, Action::Replace, "{plan}");
    let lines: Vec<String> = logs.lines.iter().map(|l| l.text(logs.action)).collect();
    assert!(
        lines.iter().any(|line| line
            == "this also deletes the log history in it; none of it is copied to the replacement"),
        "{lines:?}"
    );
    assert_eq!(plan.change("Api").unwrap().action, Action::Update, "{plan}");

    let deployed = app().deploy(&options).await?;
    let group = deployed.resources["ApiLogs"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(group, old);
    assert_eq!(
        groups_named(&client, &ours).await?,
        std::slice::from_ref(&group)
    );
    let live = kill::behind_alias(&lambda, &function).await?.unwrap();
    assert_eq!(logs_to(&live), group);
    assert!(app().plan(&options).await?.is_noop());

    app().destroy(&options).await?;
    assert!(groups_named(&client, &ours).await?.is_empty());
    assert!(app().resources(&options).await?.is_empty());
    Ok(())
}

#[derive(Clone, Copy)]
struct Shape {
    url: bool,
    timeout: u32,
    memory: u32,
    finish: bool,
}

impl Default for Shape {
    fn default() -> Self {
        Shape {
            url: true,
            timeout: 10,
            memory: 256,
            finish: false,
        }
    }
}

fn shaped(
    stack: &str,
    state: &MemoryState,
    config: &aws_config::SdkConfig,
    shape: Shape,
) -> spelter::App {
    Stack::new(stack)
        .state(state.clone())
        .provide(spelter_aws::Aws::from_config(config.clone()))
        .program(move |cx| async move {
            let mut api = Function::new("Api")
                .handler(page::<()>)
                .url(shape.url)
                .timeout(shape.timeout)
                .memory(shape.memory);
            if shape.finish {
                api = api.let_old_invocations_finish();
            }
            let api = cx.add(api);
            Ok(outputs! { function: api.name })
        })
}

async fn notes_under(app: &spelter::App) -> Result<Vec<String>> {
    let plan = app.plan(&Options::stage("test")).await?;
    Ok(plan
        .change("Api")
        .map(|change| {
            change
                .lines
                .iter()
                .map(|line| line.text(change.action))
                .collect()
        })
        .unwrap_or_default())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_plan_says_a_removed_url_is_removed_and_the_deploy_removes_it() -> Result<()> {
    with_local_bootstrap(url_removed()).await?
}

async fn url_removed() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let lambda = aws_sdk_lambda::Client::new(&config);
    let stack = unique("notes-url");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let with = Shape::default();
    let without = Shape { url: false, ..with };
    let deployed = shaped(&stack, &state, &config, with)
        .deploy(&options)
        .await?;
    let function: String = deployed.output("function")?;

    assert_eq!(
        notes_under(&shaped(&stack, &state, &config, without)).await?,
        ["its public URL is removed, and the one it has now stops working"]
    );
    shaped(&stack, &state, &config, without)
        .deploy(&options)
        .await?;
    let url = lambda
        .get_function_url_config()
        .function_name(&function)
        .qualifier("live")
        .send()
        .await;
    assert!(url.is_err(), "the alias still has a URL: {url:?}");
    let policy = lambda
        .get_policy()
        .function_name(&function)
        .qualifier("live")
        .send()
        .await;
    assert!(
        policy.as_ref().map_or(true, |p| !p
            .policy()
            .unwrap_or_default()
            .contains("FunctionURL")),
        "the alias is still public: {policy:?}"
    );
    assert!(
        notes_under(&shaped(&stack, &state, &config, with))
            .await?
            .is_empty()
    );
    shaped(&stack, &state, &config, without)
        .destroy(&options)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn a_plan_says_when_a_capped_wait_can_cut_old_invocations_short() -> Result<()> {
    with_local_bootstrap(capped_wait_noted()).await?
}

async fn capped_wait_noted() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let stack = unique("notes-capped");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let long = Shape {
        timeout: 120,
        ..Shape::default()
    };
    shaped(&stack, &state, &config, long)
        .deploy(&options)
        .await?;
    let plan = |shape| {
        let app = shaped(&stack, &state, &config, shape);
        async move { notes_under(&app).await }
    };
    let cut = "an invocation still running on the version callers leave may lose that version and what it needs after 60 of its 120 seconds; .let_old_invocations_finish() waits the whole timeout";

    let more = Shape {
        memory: 512,
        ..long
    };
    assert_eq!(plan(more).await?, [cut]);
    assert!(
        plan(Shape {
            finish: true,
            ..more
        })
        .await?
        .is_empty()
    );
    assert_eq!(
        plan(Shape { url: false, ..long }).await?,
        ["its public URL is removed, and the one it has now stops working"]
    );

    let short = Shape {
        timeout: 60,
        ..long
    };
    assert_eq!(plan(short).await?, [cut]);
    shaped(&stack, &state, &config, short)
        .deploy(&options)
        .await?;
    assert!(
        plan(Shape {
            memory: 512,
            ..short
        })
        .await?
        .is_empty()
    );
    shaped(&stack, &state, &config, short)
        .destroy(&options)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "scripts/aws-local --test"]
async fn what_somebody_did_to_a_functions_role_by_hand_is_named_and_left_alone() -> Result<()> {
    with_local_bootstrap(role_changed_by_hand()).await?
}

async fn role_changed_by_hand() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let iam = aws_sdk_iam::Client::new(&config);
    let lambda = aws_sdk_lambda::Client::new(&config);
    let stack = unique("notes-by-hand");
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = keyed(stack.as_str())
        .state(state.clone())
        .program(|cx| async move {
            let api = cx.add(notes::api());
            Ok(outputs! { name: api.name })
        });
    let role: String = app.deploy(&options).await?.output("name")?;
    assert!(app.plan(&options).await?.by_hand.is_empty());
    assert_eq!(app.drift(&options).await?.exit_code(), 0);
    let was = iam.get_role().role_name(&role).send().await.unwrap();
    let was = was.role.unwrap().assume_role_policy_document.unwrap();
    let was = kill::percent_decode(&was);

    let anything = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": "s3:*", "Resource": "*"}]}).to_string();
    iam.put_role_policy()
        .role_name(&role)
        .policy_name("mine")
        .policy_document(&anything)
        .send()
        .await
        .unwrap();
    let audit = iam
        .create_policy()
        .policy_name(unique("audit"))
        .policy_document(&anything)
        .send()
        .await
        .unwrap();
    let audit = audit.policy.unwrap().arn.unwrap();
    iam.attach_role_policy()
        .role_name(&role)
        .policy_arn(&audit)
        .send()
        .await
        .unwrap();
    let trust = |document: String| {
        iam.update_assume_role_policy()
            .role_name(&role)
            .policy_document(document)
            .send()
    };
    trust(was.replace("lambda.amazonaws.com", "ec2.amazonaws.com"))
        .await
        .unwrap();

    let plan = app.plan(&options).await?;
    assert!(plan.is_noop(), "{plan}");
    let said = plan.to_string();
    for wanted in [
        format!(
            "! Api: The inline policy mine is on role {role}, and Spelter did not write it. Spelter leaves it as it is. To undo it: `aws iam delete-role-policy --role-name {role} --policy-name mine`"
        ),
        format!(
            "! Api: The managed policy {audit} is attached to role {role}, and Spelter did not attach it. Spelter leaves it as it is. To undo it: `aws iam detach-role-policy --role-name {role} --policy-arn {audit}`"
        ),
        format!(
            "! Api: Somebody changed whom role {role} trusts. Spelter leaves it as it is. To undo it: `aws iam update-assume-role-policy --role-name {role} --policy-document '{{"
        ),
    ] {
        assert!(said.contains(&wanted), "{said}");
    }
    let report = app.drift(&options).await?;
    assert_eq!((report.exit_code(), report.repairs()), (2, false));
    assert_eq!(report.by_hand["Api"], plan.by_hand["Api"]);

    let destroyed = app.destroy(&options).await.map(drop).unwrap_err();
    let destroyed = destroyed.to_string();
    assert!(
        destroyed.contains("aws iam detach-role-policy"),
        "{destroyed}"
    );
    assert!(!destroyed.contains("trusts"), "{destroyed}");
    let there = lambda.get_function().function_name(&role).send().await;
    assert!(there.is_ok(), "destroy deleted the function first");
    assert!(!granted(&iam, &role).await.is_empty());

    iam.delete_role_policy()
        .role_name(&role)
        .policy_name("mine")
        .send()
        .await
        .unwrap();
    iam.detach_role_policy()
        .role_name(&role)
        .policy_arn(&audit)
        .send()
        .await
        .unwrap();
    trust(was).await.unwrap();
    assert!(app.plan(&options).await?.by_hand.is_empty());
    app.destroy(&options).await?;
    assert!(iam.get_role().role_name(&role).send().await.is_err());
    iam.delete_policy().policy_arn(&audit).send().await.unwrap();
    Ok(())
}
