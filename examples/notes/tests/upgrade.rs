use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;

use spelter::prelude::*;
use spelter::serde_json::Value;
use spelter::{Action, Options};
use spelter_aws::{lambda, s3};

mod kill;

fn earlier() -> PathBuf {
    PathBuf::from(std::env::var_os("SPELTER_PRE_ALIAS").expect(
        "SPELTER_PRE_ALIAS names a source tree of the program before aliases, built; scripts/verify-aws --emulator sets it",
    ))
}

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

#[derive(Bindings)]
#[allow(dead_code)]
pub struct EarlierDeps {
    read: s3::GetObject<notes::Notes>,
    write: s3::PutObject<notes::Notes>,
    token: SecretValue<notes::WriteToken>,
}

fn now(config: aws_config::SdkConfig) -> spelter::App {
    Stack::new("notes")
        .state_passphrase_env("STATE_PASSPHRASE")
        .provide(spelter_aws::Aws::from_config(config))
        .program(notes::stack)
}

struct Earlier {
    code_sha256: String,
}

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

#[derive(Debug, PartialEq)]
enum Reached {
    Startable,
    Window,
}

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
        let before = app.export_state(&options).await?;
        assert!(before.key.is_none());
        let instance = before.rows["Api"].current().instance().to_owned();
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
        // CloudWatch creates the default log group on the first invocation, which the emulator skips.
        // https://docs.aws.amazon.com/lambda/latest/dg/monitoring-cloudwatchlogs-loggroups.html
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
    assert_eq!(windows, 1, "the window opened after {windows} kills");
    Ok(())
}
