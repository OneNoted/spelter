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
async fn checkout(_: &(), order: Order) -> spelter::Result<Receipt> {
    let Some(context) = lambda::context() else {
        spelter::bail!("a handler runs within an invocation");
    };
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

async fn echo(_: &(), text: String) -> spelter::Result<String> {
    Ok(format!("echo {text}"))
}

spelter::declare! {
    Echo: Function<(), String, String> = Function::new("Echo").handler(echo);
}

#[derive(spelter::Bindings)]
struct Caller {
    echo: lambda::Invoke<Echo>,
}

async fn call(caller: &Caller, text: String) -> spelter::Result<String> {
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
    // Each function brings its log group.
    assert_eq!(ids, ["Echo", "Call", "CallLogs", "EchoLogs"]);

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

async fn refuse(_: &(), order: String) -> spelter::Result<String> {
    spelter::bail!("{order} is out of stock")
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

impl lambda::Answer<Tick> for spelter::Result<String> {
    async fn answer(self) -> Result<String, lambda::Diagnostic> {
        self.map_err(lambda::diagnose)
    }
}

async fn tock(_: &(), tick: Tick) -> spelter::Result<String> {
    let Some(context) = lambda::context() else {
        spelter::bail!("a handler runs within an invocation");
    };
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

/// An HTTP answer as a client reads it off the wire.
struct Wire {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Wire {
    fn all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn json(&self) -> spelter::serde_json::Value {
        spelter::serde_json::from_slice(&self.body).unwrap()
    }
}

/// Send one HTTP/1.1 request and read the whole answer.
async fn send(url: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Wire {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let address = url.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("content-length: {}\r\n\r\n", body.len()));
    stream.write_all(head.as_bytes()).await.unwrap();
    // A refused request may close the connection before all is sent.
    let _ = stream.write_all(body).await;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw).await;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut plain = Vec::new();
        let mut rest = &body[..];
        while let Some(end) = rest.windows(2).position(|w| w == b"\r\n") {
            let size = usize::from_str_radix(std::str::from_utf8(&rest[..end]).unwrap().trim(), 16)
                .unwrap();
            if size == 0 {
                break;
            }
            plain.extend_from_slice(&rest[end + 2..end + 2 + size]);
            rest = &rest[end + 4 + size..];
        }
        body = plain;
    }
    Wire {
        status,
        headers,
        body,
    }
}

/// Reports what it was handed, or answers as the path asks.
async fn inspect(
    _: &(),
    request: lambda::Request,
) -> spelter::Result<lambda::Response<lambda::Body>> {
    use lambda::{Body, Response};
    let response = Response::builder();
    Ok(match request.uri().path() {
        "/cookies" => response
            .header("set-cookie", "a=1; Path=/")
            .header("set-cookie", "b=2")
            .body("ok".into())?,
        "/large" => response
            .header("content-type", "text/plain")
            .body(Body::Text("x".repeat(7 * 1024 * 1024)))?,
        "/self" => {
            let url = std::env::var("SPELTER_TEST_SELF_URL")?;
            let inner = send(&url, "GET", "/echo", &[], b"").await;
            response.body(Body::from(inner.body))?
        }
        _ => {
            let mut headers = spelter::serde_json::Map::new();
            for name in request.headers().keys() {
                let values: Vec<_> = request
                    .headers()
                    .get_all(name)
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .collect();
                headers.insert(name.to_string(), json!(values));
            }
            let body = json!({
                "query": request.uri().query(),
                "headers": headers,
                "text": matches!(request.body(), Body::Text(_)),
                "length": request.body().len(),
            });
            response
                .header("content-type", "application/json")
                .body(body.to_string().into())?
        }
    })
}

/// Each difference that was found between the local URL and a function
/// URL: what Lambda does, checked against the local one, with a function
/// process behind it as Lambda would run it.
#[tokio::test]
async fn a_local_function_url_answers_as_lambdas_does() {
    if std::env::var_os("SPELTER_TEST_URL").is_some() {
        let app = Stack::new("web").program(|cx| async move {
            cx.add(Function::new("Inspect").handler(inspect).url(true));
            Ok(())
        });
        app.serve("Inspect").await.unwrap();
        return;
    }
    let local = std::sync::Arc::new(LocalLambda::start().await.unwrap());
    let served = local.serve_url(0).await.unwrap();
    let mut environment = local.env("Inspect", "test");
    environment.extend(local.wiring(&json!({})));
    environment.push(("SPELTER_TEST_URL".into(), "1".into()));
    environment.push(("SPELTER_TEST_SELF_URL".into(), served.url.clone()));
    environment.push(("AWS_REGION".into(), "us-east-1".into()));
    environment.push(("AWS_EC2_METADATA_DISABLED".into(), "true".into()));
    let start = move || {
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_local_function_url_answers_as_lambdas_does",
                "--nocapture",
            ])
            .envs(environment.clone())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let mut first = start();
    // More execution environments, as Lambda starts them.
    let mut wanted = local.more_environments().unwrap();
    let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let grown = started.clone();
    let spawn = start.clone();
    let grower = tokio::spawn(async move {
        while wanted.recv().await.is_some() {
            grown.lock().unwrap().push(spawn());
        }
    });
    local.ready().await.unwrap();

    /// What differs, what Lambda does, the path, headers and body sent,
    /// and the check of the answer.
    type Case = (
        &'static str,
        &'static str,
        &'static str,
        Vec<(&'static str, &'static str)>,
        Vec<u8>,
        fn(&Wire),
    );
    let mb = 1024 * 1024;
    let cases: Vec<Case> = vec![
        (
            "Set-Cookie",
            "each cookie in the response's cookies is a Set-Cookie header",
            "/cookies",
            vec![],
            vec![],
            |wire| assert_eq!(wire.all("set-cookie"), ["a=1; Path=/", "b=2"]),
        ),
        (
            "repeated request header",
            "one header, its values joined by commas",
            "/echo",
            vec![("x-many", "one"), ("x-many", "two")],
            vec![],
            |wire| assert_eq!(wire.json()["headers"]["x-many"], json!(["one,two"])),
        ),
        (
            "cookies sent",
            "a list of their own, which lambda_http joins back into Cookie",
            "/echo",
            vec![("cookie", "a=1; b=2")],
            vec![],
            |wire| assert_eq!(wire.json()["headers"]["cookie"], json!(["a=1; b=2"])),
        ),
        (
            "no content type",
            "none is added",
            "/echo",
            vec![],
            b"milk".to_vec(),
            |wire| assert!(wire.json()["headers"].get("content-type").is_none()),
        ),
        (
            "text by content type",
            "a text type arrives as text",
            "/echo",
            vec![("content-type", "text/plain")],
            b"milk".to_vec(),
            |wire| assert_eq!(wire.json()["text"], json!(true)),
        ),
        (
            "binary by content type",
            "any other type is base64, even if the bytes are UTF-8",
            "/echo",
            vec![("content-type", "application/x-www-form-urlencoded")],
            b"a=1".to_vec(),
            |wire| assert_eq!(wire.json()["text"], json!(false)),
        ),
        (
            "body over 2 MB",
            "accepted up to 6 MB of event",
            "/echo",
            vec![("content-type", "text/plain")],
            vec![b'x'; 3 * mb],
            |wire| assert_eq!(wire.json()["length"], json!(3 * 1024 * 1024)),
        ),
        (
            "request over 6 MB",
            "refused with 413 before the function runs",
            "/echo",
            vec![("content-type", "text/plain")],
            vec![b'x'; 7 * mb],
            |wire| assert_eq!(wire.status, 413),
        ),
        (
            "reply over 6 MB",
            "the invocation fails, the URL answers 502, the function lives on",
            "/large",
            vec![],
            vec![],
            |wire| assert_eq!(wire.status, 502),
        ),
        (
            "a handler that calls its own URL",
            "another execution environment answers the inner call",
            "/self",
            vec![],
            vec![],
            |wire| assert_eq!(wire.json()["length"], json!(0)),
        ),
    ];
    for (what, lambda, path, headers, body, check) in cases {
        let method = if body.is_empty() { "GET" } else { "POST" };
        let exchange = send(&served.url, method, path, &headers, &body);
        let wire = tokio::select! {
            wire = exchange => wire,
            stopped = first.wait() => panic!("the function stopped at {what}: {stopped:?}"),
            () = tokio::time::sleep(std::time::Duration::from_secs(20)) => panic!("{what}: no answer; Lambda: {lambda}"),
        };
        println!("{what}: {lambda}: {}", wire.status);
        check(&wire);
    }
    // The oversized reply left the function serving.
    assert_eq!(
        send(&served.url, "GET", "/echo", &[], b"").await.status,
        200
    );
    assert!(!started.lock().unwrap().is_empty(), "no second environment");
    grower.abort();
    first.kill().await.unwrap();
}
