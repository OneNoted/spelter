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
}

/// The handler is given nothing: `()` is the empty set of bindings.
async fn checkout(_: &(), event: lambda::Event<Order>) -> Result<Receipt, lambda::Error> {
    Ok(Receipt {
        total: event.payload.quantity * event.payload.price,
    })
}

#[tokio::test]
async fn checkout_survives_bad_input() {
    if std::env::var_os("SPELTER_TEST_CHECKOUT").is_some() {
        let app = Stack::new("shop").program(|cx| async move {
            cx.add(Function::new("Checkout").events(checkout));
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
        assert_eq!(receipt, json!({ "total": 12 }));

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
        assert_eq!(receipt, json!({ "total": 9 }));
    };
    tokio::select! {
        () = invocations => handler.kill().await.unwrap(),
        stopped = handler.wait() => panic!("the function stopped serving: {stopped:?}"),
        () = tokio::time::sleep(std::time::Duration::from_secs(30)) => panic!("no answer within 30 seconds"),
    }
}
