//! Exercise the runtime API in a separate handler process without an AWS account.

use serde::{Deserialize, Serialize};
use spelter::Stack;
use spelter::serde_json::json;
use spelter_aws::lambda::testing::LocalLambda;
use spelter_aws::lambda::{self, Function};

#[derive(Deserialize)]
struct Order {
    quantity: u32,
    price: u32,
}

#[derive(Serialize)]
struct Receipt {
    total: u32,
    /// The invocation's request ID, from its context.
    request: String,
}

/// The handler is given nothing: `()` is the empty set of bindings. It is
/// invoked with an `Order` and answers with a `Receipt`.
async fn checkout(_: &(), order: Order) -> Result<Receipt, lambda::Error> {
    let context = lambda::context().ok_or("a handler runs within an invocation")?;
    Ok(Receipt {
        total: order.quantity * order.price,
        request: context.request_id,
    })
}

#[tokio::test]
async fn checkout_survives_bad_input() {
    if std::env::var_os("SPELTER_TEST_CHECKOUT").is_some() {
        let app = Stack::new("shop").program(|cx| async move {
            cx.add(Function::new("Checkout").handler(checkout));
            Ok(())
        });
        app.serve("Checkout").await.unwrap();
        return;
    }
    let local = LocalLambda::start().await.unwrap();
    let mut handler = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "checkout_survives_bad_input", "--nocapture"])
        .env("SPELTER_TEST_CHECKOUT", "1")
        .envs(local.env("Checkout", "test"))
        .envs(local.wiring(&json!({})))
        .env("AWS_REGION", "us-east-1")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let invocations = async {
        let receipt = local
            .invoke(&json!({ "quantity": 3, "price": 4 }))
            .await
            .unwrap();
        assert_eq!(receipt["total"], json!(12));
        let first = receipt["request"].as_str().unwrap().to_owned();
        assert!(!first.is_empty());

        let error = local
            .invoke(&json!({ "quantity": "three" }))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("the function failed"), "{error}");

        // The function survives a bad invocation and serves the next one.
        let receipt = local
            .invoke(&json!({ "quantity": 1, "price": 9 }))
            .await
            .unwrap();
        assert_eq!(receipt["total"], json!(9));
        assert_ne!(receipt["request"].as_str().unwrap(), first);
    };
    tokio::select! {
        () = invocations => handler.kill().await.unwrap(),
        stopped = handler.wait() => panic!("the function stopped serving: {stopped:?}"),
        () = tokio::time::sleep(std::time::Duration::from_secs(30)) => panic!("no answer within 30 seconds"),
    }
}

async fn echo(_: &(), text: String) -> Result<String, lambda::Error> {
    Ok(format!("echo {text}"))
}

spelter::declare! {
    Echo: Function<(), String, String> = Function::new("Echo").handler(echo);
}

#[derive(spelter::Bindings)]
struct Caller {
    echo: lambda::Invoke<Echo>,
}

async fn call(caller: &Caller, text: String) -> Result<String, lambda::Error> {
    Ok(caller.echo.invoke(&text).await?)
}

/// The program adds only `Call`. `Echo` is declared because `Call` may
/// invoke it, and the process Lambda starts as `Echo` finds its handler.
#[tokio::test]
async fn a_function_the_program_only_names_answers() {
    let app = Stack::new("named").program(|cx| async move {
        cx.add(Function::new("Call").handler(call));
        Ok(())
    });
    if std::env::var_os("SPELTER_TEST_NAMED").is_some() {
        app.serve("Echo").await.unwrap();
        return;
    }
    let doc = app
        .document(&spelter::Options::stage("test"))
        .await
        .unwrap();
    let ids: Vec<_> = doc.resources.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["Echo", "Call"]);

    let local = LocalLambda::start().await.unwrap();
    let mut handler = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_function_the_program_only_names_answers",
            "--nocapture",
        ])
        .env("SPELTER_TEST_NAMED", "1")
        .envs(local.env("Echo", "test"))
        .envs(local.wiring(&json!({})))
        .env("AWS_REGION", "us-east-1")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let hello = json!("hello");
    tokio::select! {
        reply = local.invoke(&hello) => assert_eq!(reply.unwrap(), json!("echo hello")),
        stopped = handler.wait() => panic!("the function did not start: {stopped:?}"),
        () = tokio::time::sleep(std::time::Duration::from_secs(30)) => panic!("no answer within 30 seconds"),
    }
    handler.kill().await.unwrap();
}

async fn refuse(_: &(), order: String) -> Result<String, lambda::Error> {
    Err(format!("{order} is out of stock").into())
}

/// A handler's error reaches its caller with a type the caller can match
/// on and the message the handler gave.
#[tokio::test]
async fn a_handler_error_reaches_the_caller_by_name() {
    if std::env::var_os("SPELTER_TEST_REFUSE").is_some() {
        let app = Stack::new("shop").program(|cx| async move {
            cx.add(Function::new("Refuse").handler(refuse));
            Ok(())
        });
        app.serve("Refuse").await.unwrap();
        return;
    }
    let local = LocalLambda::start().await.unwrap();
    let mut handler = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_handler_error_reaches_the_caller_by_name",
            "--nocapture",
        ])
        .env("SPELTER_TEST_REFUSE", "1")
        .envs(local.env("Refuse", "test"))
        .envs(local.wiring(&json!({})))
        .env("AWS_REGION", "us-east-1")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let order = json!("tea");
    tokio::select! {
        reply = local.invoke(&order) => {
            let error = reply.unwrap_err().to_string();
            assert!(
                error.contains(r#"{"errorType":"HandlerError","errorMessage":"tea is out of stock"}"#),
                "{error}"
            );
        }
        stopped = handler.wait() => panic!("the function stopped: {stopped:?}"),
        () = tokio::time::sleep(std::time::Duration::from_secs(30)) => panic!("no answer within 30 seconds"),
    }
    handler.kill().await.unwrap();
}

/// An event of this crate's own: the time a schedule fired. A trigger
/// written outside `spelter-aws`, the way its documentation says.
struct Tick {
    time: String,
}

#[derive(Deserialize)]
struct Scheduled {
    time: String,
}

impl lambda::Trigger for Tick {
    type Out = String;
    type Options = ();

    fn serve<B: Send + Sync + 'static>(
        given: B,
        respond: lambda::Respond<B, Self, String>,
    ) -> spelter::futures::future::LocalBoxFuture<'static, spelter::Result<()>> {
        lambda::serve_events(given, |event: Scheduled| Tick { time: event.time }, respond)
    }
}

impl lambda::Answer<Tick> for Result<String, lambda::Error> {
    async fn answer(self) -> Result<String, lambda::Diagnostic> {
        self.map_err(lambda::diagnose)
    }
}

async fn tock(_: &(), tick: Tick) -> Result<String, lambda::Error> {
    let context = lambda::context().ok_or("a handler runs within an invocation")?;
    Ok(format!("{} {}", tick.time, context.request_id))
}

/// A trigger defined outside the crate serves its event, and its handler
/// sees the invocation it answers.
#[tokio::test]
async fn a_trigger_of_another_crate_serves_and_sees_its_invocation() {
    if std::env::var_os("SPELTER_TEST_TICK").is_some() {
        let app = Stack::new("clock").program(|cx| async move {
            cx.add(Function::new("Clock").handler(tock));
            Ok(())
        });
        app.serve("Clock").await.unwrap();
        return;
    }
    let local = LocalLambda::start().await.unwrap();
    let mut handler = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_trigger_of_another_crate_serves_and_sees_its_invocation",
            "--nocapture",
        ])
        .env("SPELTER_TEST_TICK", "1")
        .envs(local.env("Clock", "test"))
        .envs(local.wiring(&json!({})))
        .env("AWS_REGION", "us-east-1")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let event = json!({ "time": "noon" });
    tokio::select! {
        reply = local.invoke(&event) => assert_eq!(reply.unwrap(), json!("noon local-1")),
        stopped = handler.wait() => panic!("the function stopped: {stopped:?}"),
        () = tokio::time::sleep(std::time::Duration::from_secs(30)) => panic!("no answer within 30 seconds"),
    }
    handler.kill().await.unwrap();
}

/// A long-lived host can review the same stack twice after a source edit.
/// Compile a real executable in an isolated workspace with no AWS calls.
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[tokio::test]
async fn lambda_builds_are_shared_only_within_the_current_declaration() -> spelter::Result<()> {
    use lambda::{Build, Tool};
    use spelter::Options;
    use std::{fs, process::Command};

    if std::env::var_os("SPELTER_TEST_LAMBDA_BUILDS").is_none() {
        let home = tempfile::tempdir()?;
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "lambda_builds_are_shared_only_within_the_current_declaration",
                "--nocapture",
            ])
            .current_dir(home.path())
            .env("SPELTER_DIR", home.path().join(".spelter"))
            .env("SPELTER_TEST_LAMBDA_BUILDS", "1")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .status()?;
        assert!(status.success());
        return Ok(());
    }

    fs::create_dir("src")?;
    fs::write(
        "Cargo.toml",
        "[workspace]\n[package]\nname=\"shop\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
    )?;
    fs::write("src/main.rs", r#"fn main() { println!("first"); }"#)?;
    assert!(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .status()?
            .success()
    );
    let build = Build::new()
        .manifest_dir(std::env::current_dir()?)
        .bin("shop")
        .tool(Tool::Cargo);
    let app = Stack::new("shop").program(move |cx| {
        let build = build.clone();
        async move {
            for id in ["Sale", "Receipt"] {
                cx.add(Function::new(id).build(build.clone()).handler(checkout));
            }
            Ok(())
        }
    });
    let opts = Options::stage("test");
    let codes = |doc: &spelter::Document| {
        ["Sale", "Receipt"].map(|id| doc.resource(id).unwrap().inputs.props.write()["code"].clone())
    };
    let first = codes(&app.closed_document(&opts).await?);
    assert_eq!(first[0], first[1]);
    assert!(first[0]["sha256"].is_string());
    fs::write("src/main.rs", r#"fn main() { println!("changed code"); }"#)?;
    let next = codes(&app.closed_document(&opts).await?);
    assert_ne!(first[0]["sha256"], next[0]["sha256"]);
    assert_eq!(next[0], next[1]);
    let calls = codes(&app.document(&opts).await?);
    assert_eq!(calls[0], calls[1], "the two functions must share one build");
    Ok(())
}
