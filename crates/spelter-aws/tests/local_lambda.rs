//! A function served in this process, invoked through the local stand-in
//! for the Lambda runtime API. No AWS account and no emulator involved.

use serde::{Deserialize, Serialize};
use spelter::Stack;
use spelter::serde_json::json;
use spelter_aws::Aws;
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

/// This file holds a single test because it sets process-wide environment
/// variables, as Lambda does for a function's process.
#[tokio::test]
async fn an_event_handler_gets_the_payload_returns_json_and_reports_bad_input() {
    let local = LocalLambda::start().await.unwrap();
    for (name, value) in local.env("Checkout", "test") {
        // SAFETY: nothing else in this process reads or writes the
        // environment yet; the test is the only one in its binary.
        unsafe { std::env::set_var(name, value) };
    }
    // SAFETY: as above.
    unsafe {
        std::env::set_var("AWS_REGION", "us-east-1");
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
    }

    let app = Stack::new("shop")
        .providers(Aws::from_env())
        .program(|cx| async move {
            cx.add(Function::new("Checkout").events(checkout));
            Ok(())
        });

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
        () = invocations => {}
        stopped = app.serve("Checkout") => panic!("the function stopped serving: {stopped:?}"),
        () = tokio::time::sleep(std::time::Duration::from_secs(30)) => panic!("no answer within 30 seconds"),
    }
}
