//! A function deployed before callers reached it through an alias, by the
//! program as it was then, moved behind its alias by Spelter as it is now,
//! with the deploy killed after each call that changes something.
//!
//! What moves is the program as it was: the Notes API with the bindings it
//! had then. Until the function is behind its alias, callers reach
//! `$LATEST`, and Lambda changes its code and its configuration in two
//! calls, so a program that changes its bindings in the same deploy cannot
//! be started from every point between them. That is the one deploy in
//! which callers reach a function while it changes, as `docs/aws.md` says.
//!
//! Run by `scripts/verify-aws --emulator`, which builds the earlier
//! program and says where with `SPELTER_PRE_ALIAS`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;

use spelter::prelude::*;
use spelter::serde_json::Value;
use spelter::{Action, Options};
use spelter_aws::{lambda, s3};

mod kill;

/// The earlier source tree, with its `notes` built in `target/debug`.
fn earlier() -> PathBuf {
    PathBuf::from(std::env::var_os("SPELTER_PRE_ALIAS").expect(
        "SPELTER_PRE_ALIAS names a source tree of the program before aliases, built; scripts/verify-aws --emulator sets it",
    ))
}

/// Deploy `stage` with the earlier program.
fn deploy_earlier(stage: &str) {
    let tree = earlier();
    let status = Command::new(tree.join("target/debug/notes"))
        .args(["deploy", "--yes"])
        .env("SPELTER_STAGE", stage)
        .env("CARGO_MANIFEST_DIR", tree.join("examples/notes"))
        .status()
        .expect("the earlier notes runs");
    assert!(
        status.success(),
        "the earlier program could not deploy {stage}"
    );
}

/// What the Notes API was given before aliases.
#[derive(Bindings)]
pub struct ApiDeps {
    read: s3::GetObject<notes::Notes>,
    write: s3::PutObject<notes::Notes>,
    token: SecretValue<notes::WriteToken>,
}

async fn serve(deps: &ApiDeps, _: lambda::Request) -> Result<String> {
    let _ = (&deps.read, &deps.write, deps.token.expose());
    Ok(String::new())
}

/// The program as it was, declared with Spelter as it is now, deploying
/// with `config`.
fn now(config: aws_config::SdkConfig) -> spelter::App {
    Stack::new("notes")
        .provide(spelter_aws::Aws::from_config(config))
        .program(|cx| async move {
            let api = cx.add(lambda::Function::new("Api").handler(serve).url(true));
            let bucket = cx.add(notes::Notes);
            Ok(outputs! { url: api.url, bucket: bucket.name })
        })
}

/// What the notes API needs from its role.
fn needs(account: &str, function: &str, bucket: &str) -> BTreeSet<(String, String)> {
    let objects = format!("arn:aws:s3:::{bucket}/*");
    kill::needs(
        account,
        function,
        [
            ("s3:GetObject", objects.clone()),
            ("s3:ListBucket", format!("arn:aws:s3:::{bucket}")),
            ("s3:PutObject", objects),
            (
                "ssm:GetParameter",
                format!("arn:aws:ssm:us-east-1:{account}:parameter/spelter/{function}/secrets"),
            ),
        ],
    )
}

/// Whatever the upgrading deploy left, what each caller reaches can start
/// and has what it needs: through the alias, once there is one, and
/// through `$LATEST` while the URL from before aliases is still there or
/// no alias is. Returns whether the old URL is still there.
async fn callers_can_start(config: &aws_config::SdkConfig, function: &str) -> Result<bool> {
    let lambda_client = aws_sdk_lambda::Client::new(config);
    let iam = aws_sdk_iam::Client::new(config);
    let logs = aws_sdk_cloudwatchlogs::Client::new(config);
    let behind = kill::behind_alias(&lambda_client, function).await?;
    let old_url = lambda_client
        .get_function_url_config()
        .function_name(function)
        .send()
        .await
        .is_ok();
    let latest = lambda_client
        .get_function_configuration()
        .function_name(function)
        .send()
        .await?;
    let mut reached = Vec::new();
    if let Some(live) = &behind {
        reached.push((
            "the alias",
            live.environment().cloned(),
            live.function_arn(),
        ));
    }
    if behind.is_none() || old_url {
        reached.push((
            "$LATEST",
            latest.environment().cloned(),
            latest.function_arn(),
        ));
    }
    let granted = kill::granted(&iam, function).await;
    let managed = kill::managed_logging(&iam, function).await?;
    for (caller, environment, arn) in reached {
        let environment = environment
            .and_then(|e| e.variables().cloned())
            .unwrap_or_default();
        lambda::testing::cold_start::<ApiDeps>(config, &environment)
            .await
            .map_err(|error| error.context(format!("a cold start of what {caller} reaches")))?;
        let account = arn.unwrap().split(':').nth(4).unwrap();
        let wiring: Value = spelter::serde_json::from_str(&environment["SPELTER_WIRING"])?;
        let mut missing: Vec<_> = needs(account, function, wiring["read"].as_str().unwrap())
            .into_iter()
            .filter(|need| !granted.contains(need))
            .collect();
        // The managed policy allows logging to any group, and Lambda
        // makes the group on the first invocation.
        if managed {
            missing.retain(|(action, _)| !action.starts_with("logs:"));
        } else {
            assert!(
                kill::log_group(&logs, function).await?.is_some(),
                "what {caller} reaches has no log group and may not make one"
            );
        }
        assert!(
            missing.is_empty(),
            "what {caller} reaches may not {missing:?}"
        );
    }
    Ok(old_url)
}

#[tokio::test]
#[ignore = "scripts/verify-aws --emulator"]
async fn a_function_deployed_before_aliases_moves_behind_its_alias_even_when_the_deploy_is_killed()
-> Result<()> {
    // The program now deploys the dev service's placeholder as its code,
    // so the code changes too, without building it for Lambda in a test.
    lambda::testing::with_local_bootstrap(upgrade()).await?
}

async fn upgrade() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let lambda_client = aws_sdk_lambda::Client::new(&config);
    let iam = aws_sdk_iam::Client::new(&config);
    let logs = aws_sdk_cloudwatchlogs::Client::new(&config);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos()
        % 1_000_000;
    let mut kills = 0;
    for calls in 0.. {
        let stage = format!("up_{calls}_{nanos}");
        let options = Options::stage(&stage);
        deploy_earlier(&stage);
        let prefix = format!("notes-Api-{}-", stage.replace('_', "-"));
        let function = kill::function_named(&lambda_client, &prefix)
            .await?
            .expect("the earlier program deployed the function");
        // As the earlier program left it: callers on `$LATEST`, through a
        // URL of its own, and the managed logging policy.
        assert!(
            kill::behind_alias(&lambda_client, &function)
                .await?
                .is_none()
        );
        assert!(callers_can_start(&config, &function).await?);
        assert!(kill::managed_logging(&iam, &function).await?);
        // Lambda makes a function's group, untagged, the first time it
        // logs. The emulator runs no Rust function, so every other upgrade
        // starts with the group made here as Lambda would have.
        let lambda_made = calls % 2 == 1;
        if lambda_made {
            logs.create_log_group()
                .log_group_name(format!("/aws/lambda/{function}"))
                .send()
                .await?;
        }

        if calls <= 1 {
            let plan = now(config.clone()).plan(&options).await?;
            println!("The plan of the first deploy after upgrading:\n{plan}");
            assert_eq!(plan.change("Api").map(|c| c.action), Some(Action::Update));
            assert_eq!(
                plan.change("ApiLogs").map(|c| c.kind.as_str()),
                Some("AWS.Logs.LogGroup")
            );
            // Its URL moves to the alias: a new one.
            let api = plan.change("Api").unwrap();
            let said: Vec<String> = api
                .lines
                .iter()
                .filter_map(|l| l.text(api.action))
                .collect();
            assert!(
                said.iter()
                    .any(|line| line
                        == "its public URL changes, and the one it has now stops working"),
                "{said:?}"
            );
        }

        let kill = kill::after(calls, &config);
        let upgrading = now(kill.config.clone());
        let finished = tokio::select! {
            result = upgrading.deploy(&options) => { result?; true }
            () = kill.hung.notified() => false,
        };
        let when = format!("after a kill at call {calls} of the upgrade");
        callers_can_start(&config, &function)
            .await
            .map_err(|error| error.context(when.clone()))?;
        // Until the removals after the wait, the alias says that `$LATEST`,
        // which callers reached before, drains.
        let seen = kill.seen.lock().unwrap().clone();
        if seen.iter().any(|op| op == "CreateAlias") && !seen.iter().any(|op| op == "UpdateAlias") {
            let alias = lambda_client
                .get_alias()
                .function_name(&function)
                .name("live")
                .send()
                .await?;
            let description = alias.description().unwrap_or_default();
            assert!(
                description.contains("Version $LATEST may run until"),
                "{when}: {description:?}"
            );
        }
        if !finished {
            kills += 1;
            now(config.clone()).deploy(&options).await?;
        }

        // Behind its alias, with its own URL, logging statement and group,
        // and nothing of before left.
        assert!(!callers_can_start(&config, &function).await?, "{when}");
        let plan = now(config.clone()).plan(&options).await?;
        assert!(plan.is_noop(), "{when}: {plan}");
        assert!(!kill::managed_logging(&iam, &function).await?, "{when}");
        let live = kill::behind_alias(&lambda_client, &function)
            .await?
            .unwrap();
        let account = live.function_arn().unwrap().split(':').nth(4).unwrap();
        let wiring: Value = spelter::serde_json::from_str(
            &live.environment().unwrap().variables().unwrap()["SPELTER_WIRING"],
        )?;
        assert_eq!(
            kill::granted(&iam, &function).await,
            needs(account, &function, wiring["read"].as_str().unwrap()),
            "{when}"
        );
        assert!(kill::log_group(&logs, &function).await?.is_some(), "{when}");
        // The group, Lambda's or the deploy's, is this stack's now.
        let groups = logs
            .describe_log_groups()
            .log_group_name_prefix(format!("/aws/lambda/{function}"))
            .send()
            .await?;
        let arn = groups.log_groups()[0].log_group_arn().unwrap().to_owned();
        let tags = logs
            .list_tags_for_resource()
            .resource_arn(&arn)
            .send()
            .await?;
        assert!(
            tags.tags()
                .is_some_and(|t| t.contains_key("spelter:instance")),
            "{when}, lambda made the group: {lambda_made}: {tags:?}"
        );
        assert!(
            lambda_client
                .get_function_url_config()
                .function_name(&function)
                .qualifier("live")
                .send()
                .await
                .is_ok(),
            "{when}"
        );
        let versions = kill::published(&lambda_client, &function).await?;
        assert!(versions.len() <= 3, "{when}: {versions:?}");

        now(config.clone()).destroy(&options).await?;
        assert!(
            kill::function_named(&lambda_client, &prefix)
                .await?
                .is_none()
        );
        assert!(kill::log_group(&logs, &function).await?.is_none(), "{when}");
        if finished {
            let seen = kill.seen.lock().unwrap().clone();
            println!("the upgrade's calls that change something: {seen:?}");
            assert!(seen.iter().any(|op| op == "CreateAlias"), "{seen:?}");
            break;
        }
    }
    println!("killed {kills} upgrading deploys, at every call that changes something");
    assert!(kills >= 10, "the upgrade was killed at {kills} points only");
    Ok(())
}
