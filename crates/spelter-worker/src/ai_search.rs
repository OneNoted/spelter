use crate::{Field, sealed};

/// Bind an existing Cloudflare AI Search instance in the default namespace.
/// The grant includes the instance's management operations, even when the
/// handler only looks up text.
///
/// ```
/// use spelter_worker::{AiSearch, Worker};
/// #[derive(Worker)]
/// struct Help { articles: AiSearch }
/// let help = Help { articles: AiSearch::new("knowledge-base") };
/// ```
#[cfg(not(target_arch = "wasm32"))]
pub struct AiSearch(String);

#[cfg(not(target_arch = "wasm32"))]
impl AiSearch {
    pub fn new(instance_name: impl Into<String>) -> Self {
        Self(instance_name.into())
    }
}

/// The Cloudflare AI Search instance bound to this field.
#[cfg(target_arch = "wasm32")]
pub struct AiSearch(client::Instance);

impl sealed::Field for AiSearch {}
impl Field for AiSearch {
    const KIND: &'static str = "AiSearch";

    #[cfg(not(target_arch = "wasm32"))]
    fn bind(self) -> crate::Binding {
        crate::Binding::AiSearch {
            instance_name: self.0,
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn read(env: &worker::Env, name: &str) -> worker::Result<Self> {
        use worker::js_sys::Reflect;
        use worker::wasm_bindgen::JsCast;
        let binding = Reflect::get(env, &name.into())?;
        if !binding.is_object() || !Reflect::get(&binding, &"search".into())?.is_function() {
            return Err(format!("expected an AI Search instance for {name}").into());
        }
        Ok(Self(binding.unchecked_into()))
    }
}

#[cfg(target_arch = "wasm32")]
pub use client::{SearchAnswer, SearchChunk, SearchInfo, SearchItem, SearchResults, SearchStats};

#[cfg(target_arch = "wasm32")]
mod client {
    use super::AiSearch;
    use crate::{
        AiMessage,
        ai::{Chat, encode},
    };
    use serde::{Deserialize, Serialize};
    use worker::wasm_bindgen::{self, JsCast, JsValue, prelude::wasm_bindgen};
    use worker::{
        ByteStream, Result,
        js_sys::{Promise, futures::JsFuture},
        web_sys::ReadableStream,
    };

    #[wasm_bindgen]
    extern "C" {
        pub(super) type Instance;
        #[wasm_bindgen(structural, method, catch)]
        fn info(this: &Instance) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch)]
        fn stats(this: &Instance) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch)]
        fn search(this: &Instance, input: JsValue) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch, js_name = chatCompletions)]
        fn chat(this: &Instance, input: JsValue) -> std::result::Result<Promise, JsValue>;
    }

    /// Configuration reported by the bound instance. Status names can change
    /// as Cloudflare adds indexing phases.
    #[derive(Debug, Deserialize)]
    pub struct SearchInfo {
        pub id: String,
        pub namespace: Option<String>,
        #[serde(rename = "type")]
        pub source_type: Option<String>,
        pub source: Option<String>,
        pub status: Option<String>,
        pub paused: Option<bool>,
        pub embedding_model: Option<String>,
        pub ai_search_model: Option<String>,
    }

    /// Snapshot of indexing progress. Missing counters are unknown, not zero.
    #[derive(Debug, Deserialize)]
    pub struct SearchStats {
        pub queued: Option<u64>,
        pub running: Option<u64>,
        pub completed: Option<u64>,
        #[serde(rename = "error")]
        pub failed: Option<u64>,
        pub skipped: Option<u64>,
        pub outdated: Option<u64>,
        pub last_activity: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    pub struct SearchItem {
        /// Identifies the source document in the index.
        pub key: String,
    }

    #[derive(Debug, Deserialize)]
    pub struct SearchChunk {
        pub id: String,
        pub text: String,
        pub score: f64,
        pub item: SearchItem,
    }

    #[derive(Debug, Deserialize)]
    pub struct SearchResults {
        /// The query actually used by the instance after optional rewriting.
        pub search_query: String,
        pub chunks: Vec<SearchChunk>,
    }

    #[derive(Debug)]
    pub struct SearchAnswer {
        pub content: String,
        /// Context retrieved by the instance. It may include unused passages.
        pub chunks: Vec<SearchChunk>,
    }

    fn check(chunks: &[SearchChunk]) -> Result<()> {
        if chunks.iter().any(|c| !(0.0..=1.0).contains(&c.score)) {
            return Err("invalid score from AI Search".into());
        }
        Ok(())
    }

    impl AiSearch {
        /// Read the source, models and lifecycle state without starting a job.
        pub async fn info(&self) -> Result<SearchInfo> {
            let info = JsFuture::from(self.0.info()?).await?;
            Ok(serde_wasm_bindgen::from_value(info)?)
        }

        /// Read indexing progress without running a query or generating text.
        pub async fn stats(&self) -> Result<SearchStats> {
            let stats = JsFuture::from(self.0.stats()?).await?;
            Ok(serde_wasm_bindgen::from_value(stats)?)
        }

        /// Retrieve up to 50 passages with their scores and source keys.
        pub async fn search(&self, query: &str, limit: u8) -> Result<SearchResults> {
            #[derive(Serialize)]
            struct Request<'a> {
                query: &'a str,
                ai_search_options: Options,
            }
            #[derive(Serialize)]
            struct Options {
                retrieval: Retrieval,
            }
            #[derive(Serialize)]
            struct Retrieval {
                max_num_results: u8,
            }
            if query.trim().is_empty() || !(1..=50).contains(&limit) {
                return Err("provide a query and a result limit of 1–50".into());
            }
            let input = encode(Request {
                query,
                ai_search_options: Options {
                    retrieval: Retrieval {
                        max_num_results: limit,
                    },
                },
            })?;
            let result = JsFuture::from(self.0.search(input)?).await?;
            let hits: SearchResults = serde_wasm_bindgen::from_value(result)?;
            check(&hits.chunks)?;
            Ok(hits)
        }

        async fn completion(&self, messages: &[AiMessage<'_>], stream: bool) -> Result<JsValue> {
            if !messages
                .iter()
                .any(|msg| matches!(msg, AiMessage::User(s) if !s.trim().is_empty()))
            {
                return Err("AI Search needs a nonempty user message".into());
            }
            Ok(JsFuture::from(self.0.chat(encode(Chat { messages, stream })?)?).await?)
        }

        /// Ask the instance's configured chat model to answer using indexed data.
        pub async fn chat(&self, messages: &[AiMessage<'_>]) -> Result<SearchAnswer> {
            #[derive(Deserialize)]
            struct Message {
                content: String,
            }
            #[derive(Deserialize)]
            struct Choice {
                message: Message,
            }
            #[derive(Deserialize)]
            struct Reply {
                choices: Vec<Choice>,
                chunks: Vec<SearchChunk>,
            }
            let response = self.completion(messages, false).await?;
            let reply: Reply = serde_wasm_bindgen::from_value(response)?;
            check(&reply.chunks)?;
            let answer = reply
                .choices
                .into_iter()
                .next()
                .ok_or("AI Search returned no answer")?;
            Ok(SearchAnswer {
                content: answer.message.content,
                chunks: reply.chunks,
            })
        }

        /// Stream the raw server-sent events.
        pub async fn stream(&self, messages: &[AiMessage<'_>]) -> Result<ByteStream> {
            let stream = self
                .completion(messages, true)
                .await?
                .dyn_into::<ReadableStream>()
                .map_err(|_| worker::Error::from("expected a stream from AI Search"))?;
            Ok(stream.into())
        }
    }
}
