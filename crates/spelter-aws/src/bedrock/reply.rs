use serde_json::{Value, json};
use spelter::futures::stream::{self, BoxStream, StreamExt};
use spelter::{Error, Result};

use super::{Converse, Piece, Target};

/// What a model says in a native test. See [`Converse::answering`].
#[derive(Debug)]
pub struct Reply {
    pieces: Vec<Piece>,
    json: Value,
    broken: Option<Error>,
}

impl<M> Converse<M> {
    /// For a native test: `answer` is given the JSON that would have been sent.
    /// Its error is what a refused call returns.
    ///
    /// ```
    /// use spelter_aws::bedrock::{Converse, Message, Model, Reply};
    /// # spelter::declare! { pub Claude: Model = Model::new("Claude", "anthropic.claude-sonnet-5-5"); }
    ///
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> spelter::Result<()> {
    /// let claude = Converse::<Claude>::answering(|asked| {
    ///     assert_eq!(asked["messages"][0]["content"][0]["text"], "Hi");
    ///     Ok(Reply::pieces(["Hel", "lo"]))
    /// });
    /// assert_eq!(claude.chat(&[Message::User("Hi")]).await?.text(), "Hello");
    ///
    /// let mut pieces = claude.stream(&[Message::User("Hi")]).await?;
    /// let mut texts = Vec::new();
    /// while let Some(piece) = pieces.next().await {
    ///     texts.extend(piece?.text().map(str::to_owned));
    /// }
    /// assert_eq!(texts, ["Hel", "lo"]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn answering(answer: impl Fn(&Value) -> Result<Reply> + Send + Sync + 'static) -> Self {
        Target::Answering(std::sync::Arc::new(answer)).into()
    }
}

fn piece(event: &str, json: Value) -> Piece {
    let event = event.to_owned();
    Piece { event, json }
}

impl Reply {
    /// Text, streamed in these pieces.
    pub fn pieces<T: Into<String>>(texts: impl IntoIterator<Item = T>) -> Self {
        let texts: Vec<String> = texts.into_iter().map(Into::into).collect();
        let delta = |text| json!({ "contentBlockIndex": 0, "delta": { "text": text } });
        let pieces = texts
            .iter()
            .map(|text| piece("contentBlockDelta", delta(text)));
        Reply::made(pieces.collect(), json!([{ "text": texts.concat() }]))
    }

    /// Content blocks as [Bedrock writes them](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ContentBlock.html),
    /// such as a `toolUse`. A stream gives each whole, as a `contentBlockStart`.
    pub fn blocks(content: Vec<Value>) -> Self {
        let start = |(index, block)| json!({ "contentBlockIndex": index, "start": block });
        let blocks = content.iter().enumerate();
        let pieces = blocks.map(|block| piece("contentBlockStart", start(block)));
        Reply::made(pieces.collect(), json!(content)).stopping("tool_use")
    }

    fn made(pieces: Vec<Piece>, content: Value) -> Self {
        let json = json!({
            "output": { "message": { "role": "assistant", "content": content } },
            "stopReason": "end_turn",
            "usage": { "inputTokens": 1, "outputTokens": 1, "totalTokens": 2 },
        });
        Reply {
            pieces,
            json,
            broken: None,
        }
    }

    /// Why the model stopped, instead of `end_turn`.
    pub fn stopping(mut self, reason: &str) -> Self {
        self.json["stopReason"] = json!(reason);
        self
    }

    /// The answer breaks off with `error` after what it holds.
    pub fn breaking(mut self, error: Error) -> Self {
        self.broken = Some(error);
        self
    }

    pub(super) fn whole(self) -> Result<Value> {
        self.broken.map_or(Ok(self.json), Err)
    }

    pub(super) fn told(self) -> BoxStream<'static, Result<Piece>> {
        let stop = json!({ "stopReason": self.json["stopReason"] });
        let ends = match self.broken {
            Some(error) => vec![Err(error)],
            None => vec![
                Ok(piece("messageStop", stop)),
                Ok(piece("metadata", json!({ "usage": self.json["usage"] }))),
            ],
        };
        stream::iter(self.pieces.into_iter().map(Ok).chain(ends)).boxed()
    }
}
