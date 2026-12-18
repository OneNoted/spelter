//! Jobs deployed before callers reached functions through an alias, by the
//! program as it was then, moved behind the aliases by today's Jobs, with
//! the deploy killed after each call that changes a function or its queue
//! mapping.
//!
//! The queue's mapping started the consumer at `$LATEST`, which a deploy
//! changes in two calls: code, then configuration. The first deploy pins
//! what callers reach before it changes `$LATEST`, and points the mapping
//! at the alias, so after every kill the mapping starts code and a
//! configuration that belong together.
//!
//! Run by `scripts/verify-aws --emulator`, which builds the earlier
//! program and says where with `SPELTER_PRE_ALIAS`.

use std::path::PathBuf;
use std::process::Command;

use spelter::prelude::*;
use spelter::{Options, Stack};
use spelter_aws::lambda;

#[path = "../../notes/tests/kill/mod.rs"]
mod kill;

fn deploy_earlier(stage: &str) {
    let tree = PathBuf::from(std::env::var_os("SPELTER_PRE_ALIAS").expect(
        "SPELTER_PRE_ALIAS names a source tree of the program before aliases, built; scripts/verify-aws --emulator sets it",
    ));
    let status = Command::new(tree.join("target/debug/jobs"))
        .args(["deploy", "--yes"])
        .env("SPELTER_STAGE", stage)
        .env("CARGO_MANIFEST_DIR", tree.join("examples/jobs"))
        .status()
        .expect("the earlier jobs runs");
    assert!(
        status.success(),
        "the earlier program could not deploy {stage}"
    );
}

spelter::vars! {
    /// What the consumer is given now and was not before.
    pub Retries: u32 = 2;
}

/// The consumer as today's program has it: given a variable the earlier
/// consumer was not, so that its code cannot start with the earlier
/// configuration.
#[derive(Bindings)]
#[allow(dead_code)]
pub struct ConsumeDeps {
    archive: spelter_aws::s3::PutObject<jobs::Archive>,
    retries: Var<Retries>,
}

async fn consume(_: &ConsumeDeps, batch: spelter_aws::sqs::Batch<jobs::Jobs>) -> Result<()> {
    batch.process(|_| async { Ok(()) }).await
}

/// Today's Jobs, its consumer given one variable more, deploying with
/// `config`. Submit, which nothing here needs, goes.
fn now(config: aws_config::SdkConfig) -> spelter::App {
    Stack::new("jobs")
        .provide(spelter_aws::Aws::from_config(config))
        .program(|cx| async move {
            cx.add(jobs::Jobs);
            cx.add(jobs::Publish);
            cx.add(lambda::Function::new("Consume").handler(consume));
            Ok(spelter::Outputs::default())
        })
}

/// What a function runs: its code and its environment.
type Serving = (
    Option<String>,
    Option<std::collections::HashMap<String, String>>,
);

async fn serving(
    lambda_client: &aws_sdk_lambda::Client,
    function: &str,
    qualifier: Option<&str>,
) -> Result<Serving> {
    let configuration = lambda_client
        .get_function_configuration()
        .function_name(function)
        .set_qualifier(qualifier.map(str::to_owned))
        .send()
        .await?;
    Ok((
        configuration.code_sha256().map(str::to_owned),
        configuration
            .environment()
            .and_then(|e| e.variables())
            .cloned(),
    ))
}

/// The calls after which the upgrade is killed: each that changes a
/// function's code, configuration, versions or alias, or a mapping.
const KILLED_AFTER: [&str; 4] = [
    "UpdateFunctionCode",
    "UpdateFunctionConfiguration",
    "PublishVersion",
    "CreateAlias",
];

#[tokio::test]
#[ignore = "scripts/verify-aws --emulator"]
async fn the_queue_mapping_never_starts_a_half_changed_consumer() -> Result<()> {
    lambda::testing::with_local_bootstrap(upgrade()).await?
}

async fn upgrade() -> Result<()> {
    let config = spelter_aws::emulator::config().await?;
    let lambda_client = aws_sdk_lambda::Client::new(&config);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos()
        % 1_000_000;
    // One whole upgrade first, to learn the calls it makes.
    let mut points = Vec::new();
    for round in 0.. {
        let stage = format!("upj_{round}_{nanos}");
        let options = Options::stage(&stage);
        deploy_earlier(&stage);
        let prefix = format!("jobs-Consume-{}-", stage.replace('_', "-"));
        let consumer = kill::function_named(&lambda_client, &prefix)
            .await?
            .expect("the earlier program deployed the consumer");
        let earlier = serving(&lambda_client, &consumer, None).await?;
        let mappings = lambda_client
            .list_event_source_mappings()
            .function_name(&consumer)
            .send()
            .await?;
        let uuid = mappings.event_source_mappings()[0]
            .uuid()
            .unwrap()
            .to_owned();

        let calls = match round {
            // More calls than the upgrade makes: it is not killed.
            0 => 1_000_000,
            _ => match points.get(round - 1) {
                Some(&calls) => calls,
                None => {
                    now(config.clone()).destroy(&options).await?;
                    break;
                }
            },
        };
        let kill = kill::after(calls, &config);
        let upgrading = now(kill.config.clone());
        let finished = tokio::select! {
            result = upgrading.deploy(&options) => { result?; true }
            () = kill.hung.notified() => false,
        };
        let seen = kill.seen.lock().unwrap().clone();
        if round == 0 {
            assert!(finished);
            points = seen
                .iter()
                .enumerate()
                .filter(|(_, op)| {
                    // The harness names an operation without a name of its
                    // own by its request, as the mapping's update.
                    KILLED_AFTER.contains(&op.as_str()) || op.contains("/event-source-mappings/")
                })
                .map(|(index, _)| index + 1)
                .collect();
            println!("the upgrade's calls: {seen:?}");
        }
        let when = format!("after {:?}, call {calls} of the upgrade", seen.last());

        // What the mapping starts: `$LATEST` while it names the function
        // unqualified, or the version the alias points at.
        let mapping = lambda_client
            .get_event_source_mapping()
            .uuid(&uuid)
            .send()
            .await?;
        let target = mapping.function_arn().unwrap().to_owned();
        let reached = match target.rsplit_once(':') {
            Some((_, "live")) => {
                let alias = lambda_client
                    .get_alias()
                    .function_name(&consumer)
                    .name("live")
                    .send()
                    .await?;
                serving(&lambda_client, &consumer, alias.function_version()).await?
            }
            _ => serving(&lambda_client, &consumer, None).await?,
        };
        // The earlier code with the configuration it was deployed with, or
        // today's code with a configuration it starts with: never today's
        // code with the earlier configuration.
        if reached.0 == earlier.0 {
            assert_eq!(
                reached.1, earlier.1,
                "{when}: the mapping starts {target}, the earlier code with another configuration"
            );
        } else {
            let environment = reached.1.clone().unwrap_or_default();
            lambda::testing::cold_start::<ConsumeDeps>(&config, &environment)
                .await
                .map_err(|error| {
                    error.context(format!(
                        "{when}: the mapping starts {target}, today's code, which cannot start"
                    ))
                })?;
        }

        if !finished {
            now(config.clone()).deploy(&options).await?;
        }
        let mapping = lambda_client
            .get_event_source_mapping()
            .uuid(&uuid)
            .send()
            .await?;
        assert!(
            mapping.function_arn().unwrap().ends_with(":live"),
            "{when}: the mapping was not moved to the alias: {:?}",
            mapping.function_arn()
        );
        let plan = now(config.clone()).plan(&options).await?;
        assert!(plan.is_noop(), "{when}: {plan}");
        now(config.clone()).destroy(&options).await?;
    }
    assert!(
        points.len() >= 6,
        "the upgrade was killed at {points:?} only"
    );
    Ok(())
}
