//! A function deployed before callers reached it through an alias, by the
//! program as it was then, moved behind its alias by today's Notes, with
//! the deploy killed after each call that changes something.
//!
//! Until the function is behind its alias, callers reach `$LATEST`, and
//! Lambda changes its code and its configuration in two calls. Today's
//! Notes is given a variable the earlier program was not, so its code
//! cannot start with the earlier configuration. The first deploy pins
//! what callers reach before it changes anything: it publishes `$LATEST`
//! as it is and points the new alias at it. Only a caller of the URL from
//! before aliases still reaches `$LATEST`, and only a deploy killed between
//! the two calls leaves it running today's code with the earlier
//! configuration. That is the window `docs/aws.md` describes; each kill
//! point is checked against the code actually deployed there, and nothing
//! else may fail to start.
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

/// What the Notes API was given before aliases, which the earlier code
/// starts with.
#[derive(Bindings)]
#[allow(dead_code)]
pub struct EarlierDeps {
    read: s3::GetObject<notes::Notes>,
    write: s3::PutObject<notes::Notes>,
    token: SecretValue<notes::WriteToken>,
}

/// Today's Notes, deploying with `config`.
fn now(config: aws_config::SdkConfig) -> spelter::App {
    Stack::new("notes")
        .state_passphrase_env("STATE_PASSPHRASE")
        .provide(spelter_aws::Aws::from_config(config))
        .program(notes::stack)
}

/// What the earlier program deployed: its code and its configuration.
struct Earlier {
    code_sha256: String,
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

/// What a caller reached after a kill.
#[derive(Debug, PartialEq)]
enum Reached {
    /// Every caller reaches code and configuration that belong together.
    Startable,
    /// A caller of the URL from before aliases reaches `$LATEST` with
    /// today's code and the earlier configuration: the documented window.
    Window,
}

/// Whatever the upgrading deploy left, what each caller reaches can start
/// and has what it needs: through the alias, once there is one, and
/// through `$LATEST` while the URL from before aliases is still there or
/// no alias is. Each is started as the code deployed there would start:
/// the earlier code with what it was given, today's with today's. The one
/// exception is the window: `$LATEST`, through the old URL, with today's
/// code and the earlier configuration. Returns whether the old URL is
/// still there, and whether the window was open.
async fn callers_can_start(
    config: &aws_config::SdkConfig,
    function: &str,
    earlier: &Earlier,
) -> Result<(bool, Reached)> {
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
            live.code_sha256(),
        ));
    }
    if behind.is_none() || old_url {
        reached.push((
            "$LATEST",
            latest.environment().cloned(),
            latest.function_arn(),
            latest.code_sha256(),
        ));
    }
    let granted = kill::granted(&iam, function).await;
    let managed = kill::managed_logging(&iam, function).await?;
    let mut window = Reached::Startable;
    for (caller, environment, arn, code) in reached {
        let environment = environment
            .and_then(|e| e.variables().cloned())
            .unwrap_or_default();
        let earlier_code = code == Some(earlier.code_sha256.as_str());
        let started = if earlier_code {
            lambda::testing::cold_start::<EarlierDeps>(config, &environment)
                .await
                .map(drop)
        } else {
            lambda::testing::cold_start::<notes::ApiDeps>(config, &environment)
                .await
                .map(drop)
        };
        let code = if earlier_code {
            "the earlier"
        } else {
            "today's"
        };
        match started {
            Ok(()) => {}
            // Today's code with a configuration that does not wire what it
            // is given: the earlier one, through the URL from before
            // aliases, after a deploy killed between Lambda's two calls.
            Err(error)
                if caller == "$LATEST"
                    && !earlier_code
                    && old_url
                    && !environment.contains_key("MAX_NOTE_BYTES") =>
            {
                println!(
                    "the window: $LATEST runs today's code with the earlier configuration: {error}"
                );
                window = Reached::Window;
                continue;
            }
            Err(error) => {
                return Err(error.context(format!(
                    "a cold start of {code} code, which {caller} reaches"
                )));
            }
        }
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
    Ok((old_url, window))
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
    let mut windows = 0;
    for calls in 0.. {
        let stage = format!("up_{calls}_{nanos}");
        let options = Options::stage(&stage);
        deploy_earlier(&stage);
        let app = now(config.clone());
        let error = app.export_state(&options).await.unwrap_err();
        assert!(error.to_string().contains("earlier build"), "{error}");
        let path = PathBuf::from(std::env::var_os("SPELTER_DIR").unwrap())
            .join("state/notes")
            .join(&stage)
            .join("resources/Api.json");
        let mut row: Value = spelter::serde_json::from_slice(&std::fs::read(&path)?)?;
        let instance = row["current"]["instance"].as_str().unwrap().to_owned();
        let token = &mut row["current"]["inputs"]["given"]["token"]["wiring"];
        assert!(token.take()["$sealed"].is_string());
        std::fs::write(path, spelter::serde_json::to_vec(&row)?)?;
        app.protect_state(&options).await?;
        let prefix = format!("notes-Api-{}-", stage.replace('_', "-"));
        let function = kill::function_named(&lambda_client, &prefix)
            .await?
            .expect("the earlier program deployed the function");
        let earlier = Earlier {
            code_sha256: lambda_client
                .get_function_configuration()
                .function_name(&function)
                .send()
                .await?
                .code_sha256()
                .unwrap_or_default()
                .to_owned(),
        };
        // As the earlier program left it: callers on `$LATEST`, through a
        // URL of its own, and the managed logging policy.
        assert!(
            kill::behind_alias(&lambda_client, &function)
                .await?
                .is_none()
        );
        assert_eq!(
            callers_can_start(&config, &function, &earlier).await?,
            (true, Reached::Startable)
        );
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
            assert!(!api.adopting);
            let said: Vec<String> = api.lines.iter().map(|l| l.text(api.action)).collect();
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
        let (_, reached) = callers_can_start(&config, &function, &earlier)
            .await
            .map_err(|error| error.context(when.clone()))?;
        let seen = kill.seen.lock().unwrap().clone();
        if reached == Reached::Window {
            // Only between Lambda's two calls, and only through the old
            // URL: the alias already reaches the version pinned before.
            assert_eq!(
                seen.last().map(String::as_str),
                Some("UpdateFunctionCode"),
                "{when}: {seen:?}"
            );
            assert!(
                seen.iter().any(|op| op == "CreateAlias"),
                "{when}: {seen:?}"
            );
            windows += 1;
        }
        // Once the alias moved on from the version pinned first, it says
        // that version drains until the removals after the wait.
        let moves = seen.iter().filter(|op| *op == "UpdateAlias").count();
        if seen.iter().any(|op| op == "CreateAlias") && moves == 1 {
            let alias = lambda_client
                .get_alias()
                .function_name(&function)
                .name("live")
                .send()
                .await?;
            let description = alias.description().unwrap_or_default();
            assert!(
                description.contains("may run until"),
                "{when}: {description:?}"
            );
        }
        if !finished {
            kills += 1;
            now(config.clone()).deploy(&options).await?;
        }

        // Behind its alias, with its own URL, logging statement and group,
        // and nothing of before left.
        assert_eq!(
            callers_can_start(&config, &function, &earlier).await?,
            (false, Reached::Startable),
            "{when}"
        );
        let plan = now(config.clone()).plan(&options).await?;
        assert!(plan.is_noop(), "{when}: {plan}");
        assert_eq!(
            app.export_state(&options).await?.rows["Api"]
                .current()
                .instance(),
            instance,
            "{when}"
        );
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
    // The kill after Lambda took today's code and before it took today's
    // configuration is the one that opens the window.
    assert_eq!(windows, 1, "the window opened after {windows} kills");
    Ok(())
}
