use std::marker::PhantomData;

use serde::{Deserialize, Serialize};
use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use super::{Chat, Message, encode};
use crate::binding::{Allow, binding_name_of};
use crate::worker::{self, Env, Worker};

/// What a looked-up instance reports.
#[spelter::attrs]
pub struct SearchInstanceAttrs {
    /// The instance's name, which a binding names.
    pub name: String,
}

/// An AI Search instance in the account's [default namespace](https://developers.cloudflare.com/ai-search/api/search/workers-binding/#instance-binding). Spelter
/// does not create or change it: declare it with `cx.lookup`.
#[spelter::resource("Cloudflare.AiSearch.Instance", attrs = SearchInstanceAttrs, provider = crate::Cloudflare)]
pub struct SearchInstance {
    /// The instance's name.
    #[prop(required, immutable)]
    pub name: String,
}

/// The capability to query the AI Search instance `S`.
///
/// The binding is the whole instance: it also allows the instance's
/// [management operations](https://developers.cloudflare.com/ai-search/api/instances/workers-binding/#instance-methods), even when the handler only searches.
pub struct Search<S> {
    instance: Instance,
    declared: PhantomData<fn() -> S>,
}

impl<S> Bindings<Worker> for Search<S>
where
    S: Declare<Resource = SearchInstance> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<S>();
        let instance = cx.resolve::<S>();
        Ok(Grant::new("Cloudflare.AiSearch.Search", name.clone())
            .may("search", &instance)
            .allow(Allow::binding(
                &name,
                "ai_search",
                [("instance_name", Input::from(&instance.name).erase())],
            )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        use ::worker::js_sys::Reflect;
        let missing =
            || spelter::Error::invalid(format!("expected an AI Search instance for {name}"));
        let binding = Reflect::get(env, &name.as_str().into()).map_err(|_| missing())?;
        if !binding.is_object()
            || !Reflect::get(&binding, &"search".into())
                .map_err(|_| missing())?
                .is_function()
        {
            return Err(missing());
        }
        Ok(Search {
            instance: binding.unchecked_into(),
            declared: PhantomData,
        })
    }
}

#[wasm_bindgen]
extern "C" {
    type Instance;
    #[wasm_bindgen(structural, method, catch)]
    fn info(this: &Instance) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch)]
    fn stats(this: &Instance) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch)]
    fn search(
        this: &Instance,
        input: JsValue,
    ) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch, js_name = chatCompletions)]
    fn chat(
        this: &Instance,
        input: JsValue,
    ) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
}

/// Configuration reported by the bound instance. [Status](https://developers.cloudflare.com/ai-search/api/instances/workers-binding/#info) tracks the indexing phase.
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

fn check(chunks: &[SearchChunk]) -> spelter::Result<()> {
    if chunks.iter().any(|c| !(0.0..=1.0).contains(&c.score)) {
        return Err(spelter::Error::invalid("invalid score from AI Search"));
    }
    Ok(())
}

async fn resolve(promise: ::worker::js_sys::Promise) -> spelter::Result<JsValue> {
    crate::js(::worker::js_sys::futures::JsFuture::from(promise).await)
}

impl<S> Search<S> {
    /// Read the source, models and lifecycle state without starting a job.
    pub async fn info(&self) -> spelter::Result<SearchInfo> {
        Ok(serde_wasm_bindgen::from_value(
            resolve(crate::js(self.instance.info())?).await?,
        )?)
    }

    /// Read indexing progress without running a query or generating text.
    pub async fn stats(&self) -> spelter::Result<SearchStats> {
        Ok(serde_wasm_bindgen::from_value(
            resolve(crate::js(self.instance.stats())?).await?,
        )?)
    }

    /// Retrieve [up to 50 passages](https://developers.cloudflare.com/ai-search/api/search/workers-binding/#parameters) with their scores and source keys.
    pub async fn search(&self, query: &str, limit: u8) -> spelter::Result<SearchResults> {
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
            return Err(spelter::Error::invalid(
                "provide a query and a result limit of 1–50",
            ));
        }
        let input = encode(Request {
            query,
            ai_search_options: Options {
                retrieval: Retrieval {
                    max_num_results: limit,
                },
            },
        })?;
        let hits: SearchResults = serde_wasm_bindgen::from_value(
            resolve(crate::js(self.instance.search(input))?).await?,
        )?;
        check(&hits.chunks)?;
        Ok(hits)
    }

    async fn completion(&self, messages: &[Message<'_>], stream: bool) -> spelter::Result<JsValue> {
        if !messages
            .iter()
            .any(|msg| matches!(msg, Message::User(s) if !s.trim().is_empty()))
        {
            return Err(spelter::Error::invalid(
                "AI Search needs a nonempty user message",
            ));
        }
        resolve(crate::js(
            self.instance.chat(encode(Chat { messages, stream })?),
        )?)
        .await
    }

    /// Ask the instance's configured chat model to answer using indexed data.
    pub async fn chat(&self, messages: &[Message<'_>]) -> spelter::Result<SearchAnswer> {
        #[derive(Deserialize)]
        struct Said {
            content: String,
        }
        #[derive(Deserialize)]
        struct Choice {
            message: Said,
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
            .ok_or_else(|| spelter::Error::msg("AI Search returned no answer"))?;
        Ok(SearchAnswer {
            content: answer.message.content,
            chunks: reply.chunks,
        })
    }

    /// Stream the raw server-sent events.
    pub async fn stream(&self, messages: &[Message<'_>]) -> spelter::Result<worker::Body> {
        let stream = self
            .completion(messages, true)
            .await?
            .dyn_into::<::worker::web_sys::ReadableStream>()
            .map_err(|_| spelter::Error::msg("expected a stream from AI Search"))?;
        Ok(worker::Body::stream(::worker::Body::new(stream)))
    }
}
