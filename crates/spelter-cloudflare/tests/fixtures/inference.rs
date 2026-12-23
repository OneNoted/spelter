use spelter::prelude::*;
use spelter_cloudflare::ai::{self, Message::System, Message::User};
use spelter_cloudflare::vectorize::{self, Vector};
use spelter_cloudflare::worker::{Request, Response, Worker};

spelter::declare! {
    pub Docs: vectorize::Index =
        vectorize::Index::new("Docs", 2u32, vectorize::Metric::Cosine).name("support");
    pub Help: ai::SearchInstance = ai::SearchInstance::new("Help").name("help-center");
}

#[derive(Bindings)]
pub struct InboxDeps {
    pub ai: ai::Run,
    pub docs: vectorize::Vectors<Docs>,
    pub help: ai::Search<Help>,
    pub files: ai::Files<Help>,
}

pub async fn route(deps: &InboxDeps, request: Request) -> Result<Response> {
    let text = request.text().await?;
    assert_eq!(text, "test");
    let models = deps
        .ai
        .models(std::collections::BTreeMap::from([("search", "embed")]))
        .await?;
    assert_eq!(models[0].name, "embed");
    let model = deps.ai.model("embed");
    assert!(model.embed("hi").await.is_err());
    assert_eq!(
        model.embed_many(&["hi", "bye"]).await?,
        [[1., 0.], [0., 1.]]
    );
    assert!(model.embed_many(&["bad", "batch"]).await.is_err());
    assert_eq!(deps.ai.model("other").prompt("Hello").await?, "world");
    let messages = &[System("Answer briefly."), User("Hi")];
    let info = deps.help.info().await?;
    assert_eq!(info.id, "help-center");
    assert_eq!(info.source_type.as_deref(), Some("r2"));
    assert_eq!(info.paused, Some(false));
    let stats = deps.help.stats().await?;
    assert_eq!(stats.completed, Some(21));
    assert_eq!(stats.failed, Some(2));
    assert_eq!(stats.queued, Some(0));
    assert_eq!(stats.running, None);
    let hits = deps.help.search("returns", 2).await?;
    assert_eq!(hits.search_query, "return policy");
    assert_eq!(hits.chunks[0].item.key, "returns.md");
    assert_eq!(hits.chunks[0].text, "You have 30 days.");
    assert!(deps.help.search("returns", 0).await.is_err());
    assert!(deps.help.search("returns", 51).await.is_err());
    assert!(deps.help.search("unknown", 2).await.is_err());
    assert!(deps.help.search("invalid score", 2).await.is_err());
    let answer = deps.help.chat(messages).await?;
    assert_eq!(answer.content, "30 days.");
    assert_eq!(answer.chunks[0].id, "entry");
    let events = deps.help.stream(messages).await?.bytes().await?;
    assert_eq!(&events[..], b"data: 30 days.\n\n");
    assert!(deps.files.list().await?.is_empty());
    let team = &[("team", "desk")];
    deps.files.upload_with("seats.md", "A seat.", team).await?;
    deps.files.upload("seats.md", "Another.").await?;
    let files = deps.files.list().await?;
    assert_eq!((files.len(), files[0].key.as_str()), (1, "seats.md"));
    assert_eq!(files[0].status, "completed");
    assert!(deps.files.delete("seats.md").await?);
    assert!(!deps.files.delete("seats.md").await?);
    assert!(deps.files.upload(&"a".repeat(129), "").await.is_err());
    let chat = deps.ai.model("chat");
    assert_eq!(chat.chat(messages).await?, "hello");
    let events = chat.gateway("demo").stream(messages).await?.bytes().await?;
    assert_eq!(&events[..], b"data: hello\n\ndata: [DONE]\n\n");
    let values = model.gateway("demo").embed("hi").await?;
    assert_eq!(values, vec![1.0, 0.25]);
    let nearest = deps.docs.query(&values, 1).await?;
    assert_eq!(nearest[0].id, "billing");
    assert!(nearest[0].metadata.is_none());
    type Tags = std::collections::BTreeMap<String, String>;
    let info = deps.docs.describe().await?;
    assert_eq!((info.dimensions, info.vector_count), (2, 2));
    let records = deps.docs.get::<Tags>(&["missing", "billing"]).await?;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, "billing");
    assert_eq!(records[0].values, [1.0, 0.1]);
    assert_eq!(records[0].metadata.as_ref().unwrap()["slug"], "receipt");
    assert_eq!(deps.docs.query_by_id("billing", 1).await?[0].id, "billing");
    assert!(deps.docs.get::<Tags>(&[]).await.is_err());
    assert!(deps.docs.query_by_id("", 1).await.is_err());
    assert!(deps.docs.delete(&[&"a".repeat(65)]).await.is_err());
    assert!(deps.docs.query(&[f32::NAN], 1).await.is_err());
    let found = deps.docs.query_with_metadata::<Tags>(&values, 2).await?;
    assert_eq!(found[0].metadata.as_ref().unwrap()["slug"], "receipt");
    assert!(found[0].score > found[1].score);
    assert!(deps.docs.query(&[1.0], 1).await.is_err());
    assert!(deps.docs.query(&values, 0).await.is_err());
    assert!(
        deps.docs
            .query_with_metadata::<Tags>(&values, 51)
            .await
            .is_err()
    );
    let invalid = [
        Vector::new("partial", &values),
        Vector::new("wrong", &[0.2]),
    ];
    assert!(deps.docs.insert(&invalid).await.is_err());
    assert_eq!(deps.docs.describe().await?.vector_count, 2);
    let added = [
        Vector::new("exact", &[0.1, 1.0]),
        Vector::new("billing", &[0.4, 0.4]),
    ];
    assert!(!deps.docs.insert(&added).await?.is_empty());
    assert_eq!(deps.docs.describe().await?.vector_count, 3);
    assert_eq!(
        deps.docs.get::<Tags>(&["billing"]).await?[0].values,
        [1.0, 0.1]
    );
    let new = Vector::new("exact", &values).metadata(Tags::new());
    assert!(!deps.docs.upsert(&[new]).await?.is_empty());
    assert_eq!(deps.docs.query(&values, 1).await?[0].id, "exact");
    assert!(!deps.docs.delete(&["exact"]).await?.is_empty());
    assert!(deps.docs.get::<Tags>(&["exact"]).await?.is_empty());
    assert_eq!(deps.docs.query(&values, 1).await?[0].id, "billing");
    let bytes = deps
        .ai
        .model("binary")
        .run_bytes("hi")
        .await?
        .bytes()
        .await?;
    assert_eq!(&bytes[..], [0, 128, 255]);
    assert!(deps.ai.model("denied").run::<String>("hi").await.is_err());
    Ok(Response::ok("ok"))
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    cx.lookup(Help);
    let inbox = cx.add(Worker::new("Inbox").handler(route));
    Ok(outputs! { worker: inbox.name })
}
