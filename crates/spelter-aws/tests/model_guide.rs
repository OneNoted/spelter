use spelter::prelude::*;
use spelter_aws::bedrock::{self, Message};
use spelter_cloudflare::worker::{Body, Request, Response, StatusCode, Worker};

declare! {
    pub Claude: bedrock::Model = bedrock::Model::new("Claude", "anthropic.claude-sonnet-5-5");
    pub Chat: Worker<ChatDeps> = Worker::new("Chat").handler(chat);
}

#[derive(Bindings)]
pub struct ChatDeps {
    claude: bedrock::Converse<Claude>,
}

async fn chat(deps: &ChatDeps, request: Request) -> Result<Response> {
    let question = request.text().await?;
    let answer = deps.claude.stream(&[Message::User(&question)]).await?;
    Ok(Response::new(
        StatusCode::OK,
        Body::from_stream(answer.text()),
    ))
}

#[tokio::test]
async fn a_chat_runs_in_a_native_test() {
    let deps = ChatDeps {
        claude: bedrock::Converse::answering(|asked| {
            assert_eq!(asked["messages"][0]["content"][0]["text"], "Hi");
            Ok(bedrock::Reply::pieces(["Hel", "lo"]))
        }),
    };
    let answer = chat(&deps, Request::post("/", "Hi")).await.unwrap();
    assert_eq!(answer.text_body().await.unwrap(), "Hello");
}

#[tokio::test]
async fn an_answer_that_breaks_off_breaks_the_response_off() {
    let deps = ChatDeps {
        claude: bedrock::Converse::answering(|_| {
            Ok(bedrock::Reply::pieces(["Hel"]).breaking(spelter::Error::not_ready("lost")))
        }),
    };
    let answer = chat(&deps, Request::post("/", "Hi")).await.unwrap();
    assert_eq!(answer.text_body().await.unwrap_err().to_string(), "lost");
}
