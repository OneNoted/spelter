//! The handler, called natively: no Worker, no account. The model answers
//! from the same recorded calls local development uses.

use spelter_cloudflare::ai;
use spelter_cloudflare::worker::{Request, StatusCode};
use triage::{InboxDeps, route};

fn deps() -> InboxDeps {
    InboxDeps {
        ai: ai::Run::fixtures(include_str!("../ai.fixtures.json")).unwrap(),
    }
}

async fn routed(message: &'static str) -> String {
    let response = route(&deps(), Request::post("/", message)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.text_body().await.unwrap()
}

#[tokio::test]
async fn messages_go_where_the_model_says() {
    assert_eq!(routed("I need a receipt").await, "billing");
    assert_eq!(routed("The app crashed").await, "bug");
    assert_eq!(routed("How do I get started?").await, "question");
}

#[tokio::test]
async fn an_empty_message_is_refused_before_any_model_call() {
    let response = route(&deps(), Request::post("/", "")).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_message_nobody_recorded_is_an_error_not_a_guess() {
    assert!(
        route(&deps(), Request::post("/", "unknown input"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_get_explains_the_api() {
    let response = route(&deps(), Request::get("/")).await.unwrap();
    assert!(
        response
            .text_body()
            .await
            .unwrap()
            .starts_with("POST a message")
    );
}
