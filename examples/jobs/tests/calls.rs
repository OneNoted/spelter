use spelter::{Options, Stack};
use spelter_aws::lambda::Build;

#[tokio::test]
async fn the_http_entry_can_only_invoke_the_publisher() {
    let app = Stack::new("jobs").program(|cx| async move { jobs::declare(&cx, Build::default()) });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    let submit = doc
        .resource("Submit")
        .expect("the queue needs an HTTP entry point");
    assert_eq!(
        submit.upstream().into_iter().collect::<Vec<_>>(),
        ["Publish"]
    );
    let grant = &submit.inputs.given[""];
    assert_eq!(grant.capability, "AWS.Lambda.InvokeFunction");
    assert_eq!(grant.on, ["Publish"]);
    let serialized = spelter::serde_json::to_value(&grant.allow).unwrap();
    assert_eq!(
        serialized[0]["actions"],
        spelter::serde_json::json!(["lambda:InvokeFunction"])
    );
    assert_eq!(
        serialized[0]["resources"],
        spelter::serde_json::json!([{"$ref":["Publish","arn"]}])
    );
}
