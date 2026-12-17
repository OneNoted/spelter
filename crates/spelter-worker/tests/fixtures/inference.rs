#[derive(spelter_worker::Worker)]
pub struct Inbox {
    #[binding(name = "INFERENCE")]
    pub ai: spelter_worker::Ai,
    pub docs: spelter_worker::Vectorize,
    pub help: spelter_worker::AiSearch,
}

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Fetch for Inbox {
    async fn fetch(
        &self,
        mut request: worker::Request,
        _: worker::Context,
    ) -> worker::Result<worker::Response> {
        let text = request.text().await?;
        assert_eq!(text, "test");
        let models = self
            .ai
            .models(std::collections::BTreeMap::from([("search", "embed")]))
            .await?;
        assert_eq!(models[0].name, "embed");
        let model = self.ai.model("embed");
        assert!(model.embed("hi").await.is_err());
        assert_eq!(
            model.embed_many(&["hi", "bye"]).await?,
            [[1., 0.], [0., 1.]]
        );
        assert!(model.embed_many(&["bad", "batch"]).await.is_err());
        assert_eq!(self.ai.model("other").prompt("Hello").await?, "world");
        use spelter_worker::AiMessage::{System, User};
        let messages = &[System("Answer briefly."), User("Hi")];
        let info = self.help.info().await?;
        assert_eq!(info.id, "help-center");
        assert_eq!(info.source_type.as_deref(), Some("r2"));
        assert_eq!(info.paused, Some(false));
        let stats = self.help.stats().await?;
        assert_eq!(stats.completed, Some(21));
        assert_eq!(stats.failed, Some(2));
        assert_eq!(stats.queued, Some(0));
        assert_eq!(stats.running, None);
        let hits = self.help.search("returns", 2).await?;
        assert_eq!(hits.search_query, "return policy");
        assert_eq!(hits.chunks[0].item.key, "returns.md");
        assert_eq!(hits.chunks[0].text, "You have 30 days.");
        assert!(self.help.search("returns", 0).await.is_err());
        assert!(self.help.search("returns", 51).await.is_err());
        assert!(self.help.search("unknown", 2).await.is_err());
        assert!(self.help.search("invalid score", 2).await.is_err());
        let answer = self.help.chat(messages).await?;
        assert_eq!(answer.content, "30 days.");
        assert_eq!(answer.chunks[0].id, "entry");
        let events = self.help.stream(messages).await?;
        assert_eq!(
            worker::Response::from_stream(events)?.bytes().await?,
            b"data: 30 days.\n\n"
        );
        let chat = self.ai.model("chat");
        assert_eq!(chat.chat(messages).await?, "hello");
        let stream = chat.gateway("demo").stream(messages).await?;
        let events = worker::Response::from_stream(stream)?.bytes().await?;
        assert_eq!(events, b"data: hello\n\ndata: [DONE]\n\n");
        let values = model.gateway("demo").embed("hi").await?;
        assert_eq!(values, vec![1.0, 0.25]);
        let nearest = self.docs.query(&values, 1).await?;
        assert_eq!(nearest[0].id, "billing");
        assert!(nearest[0].metadata.is_none());
        type Tags = std::collections::BTreeMap<String, String>;
        let info = self.docs.describe().await?;
        assert_eq!((info.dimensions, info.vector_count), (2, 2));
        let records = self.docs.get::<Tags>(&["missing", "billing"]).await?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "billing");
        assert_eq!(records[0].values, [1.0, 0.1]);
        assert_eq!(records[0].metadata.as_ref().unwrap()["slug"], "receipt");
        assert_eq!(self.docs.query_by_id("billing", 1).await?[0].id, "billing");
        assert!(self.docs.get::<Tags>(&[]).await.is_err());
        assert!(self.docs.query_by_id("", 1).await.is_err());
        assert!(self.docs.delete(&[&"a".repeat(65)]).await.is_err());
        assert!(self.docs.query(&[f32::NAN], 1).await.is_err());
        let found = self.docs.query_with_metadata::<Tags>(&values, 2).await?;
        assert_eq!(found[0].metadata.as_ref().unwrap()["slug"], "receipt");
        assert!(found[0].score > found[1].score);
        assert!(self.docs.query(&[1.0], 1).await.is_err());
        assert!(self.docs.query(&values, 0).await.is_err());
        assert!(
            self.docs
                .query_with_metadata::<Tags>(&values, 51)
                .await
                .is_err()
        );
        use spelter_worker::Vector;
        let invalid = [
            Vector::new("partial", &values),
            Vector::new("wrong", &[0.2]),
        ];
        assert!(self.docs.insert(&invalid).await.is_err());
        assert_eq!(self.docs.describe().await?.vector_count, 2);
        let added = [
            Vector::new("exact", &[0.1, 1.0]),
            Vector::new("billing", &[0.4, 0.4]),
        ];
        assert!(!self.docs.insert(&added).await?.is_empty());
        assert_eq!(self.docs.describe().await?.vector_count, 3);
        assert_eq!(
            self.docs.get::<Tags>(&["billing"]).await?[0].values,
            [1.0, 0.1]
        );
        let new = Vector::new("exact", &values).metadata(Tags::new());
        assert!(!self.docs.upsert(&[new]).await?.is_empty());
        assert_eq!(self.docs.query(&values, 1).await?[0].id, "exact");
        assert!(!self.docs.delete(&["exact"]).await?.is_empty());
        assert!(self.docs.get::<Tags>(&["exact"]).await?.is_empty());
        assert_eq!(self.docs.query(&values, 1).await?[0].id, "billing");
        let stream = self.ai.run_bytes("binary", "hi").await?;
        let bytes = worker::Response::from_stream(stream)?.bytes().await?;
        assert_eq!(bytes, vec![0, 128, 255]);
        assert!(self.ai.run::<_, String>("denied", "hi").await.is_err());
        worker::Response::ok("ok")
    }
}
