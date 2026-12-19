//! Workers AI and AI Search.
//!
//! [`Run`] runs models on the account. [`Search`] queries an AI Search
//! instance. Both bind by reference: nothing is created for them.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{ai, worker::{Request, Response}};
//!
//! #[derive(Bindings)]
//! pub struct InboxDeps {
//!     ai: ai::Run,
//! }
//!
//! async fn route(deps: &InboxDeps, request: Request) -> Result<Response> {
//!     let message = request.text().await?;
//!     let route = deps
//!         .ai
//!         .model("@cf/cloudflare/clef-flash")
//!         .choose(&message, "Where should this go?", &[("billing", "Payments"), ("bug", "Something broke")])
//!         .await?;
//!     Ok(Response::ok(route.choice))
//! }
//! ```
//!
//! In local development, and in a native test with [`Run::fixtures`],
//! models answer from recorded calls: no account, no charge.

use std::collections::BTreeMap;
#[cfg(not(spelter_function))]
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use spelter::{Bindings, Grant, Scope};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::binding::Allow;
use crate::worker::{self, Env, Worker};

#[cfg(not(spelter_function))]
mod fixtures;
mod search;

#[cfg(not(spelter_function))]
pub use fixtures::Fixtures;
pub use search::{
    Search, SearchAnswer, SearchChunk, SearchInfo, SearchInstance, SearchInstanceAttrs, SearchItem,
    SearchResults, SearchStats,
};

/// Cloudflare allows [one Workers AI binding](https://developers.cloudflare.com/workers/wrangler/configuration/#workers-ai) per Worker.
const BINDING: &str = "AI";

/// The capability to run Workers AI models.
///
/// The binding is account-wide. The Worker chooses the [model](https://developers.cloudflare.com/workers-ai/configuration/bindings/#methods) and [gateway](https://developers.cloudflare.com/ai-gateway/usage/providers/workersai/#workers-binding) at run time.
/// [Inference usage](https://developers.cloudflare.com/workers-ai/platform/pricing/) counts against the account. The plan shows one `ai` binding.
pub struct Run(Backend);

enum Backend {
    Cloudflare(::worker::Ai),
    #[cfg(not(spelter_function))]
    Fixtures(Arc<Fixtures>),
}

/// A release of a `Website` carries the Workers AI binding.
impl spelter::Keeps<crate::CarriedByARelease> for Run {}

impl Bindings<Worker> for Run {
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        Ok(
            Grant::new("Cloudflare.Ai.Run", BINDING.to_owned()).allow(Allow::binding(
                BINDING,
                "ai",
                [],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        Ok(Run(Backend::Cloudflare(env.ai(&name).map_err(
            |error| spelter::Error::invalid(format!("the binding {name} is missing: {error}")),
        )?)))
    }
}

impl Run {
    /// Answer from recorded calls instead of Workers AI, in the format of
    /// `ai.fixtures.json`: for a handler's unit test. A call that is not
    /// recorded fails.
    #[cfg(not(spelter_function))]
    pub fn fixtures(json: &str) -> spelter::Result<Self> {
        Ok(Run(Backend::Fixtures(Arc::new(Fixtures::parse(
            json.as_bytes(),
        )?))))
    }

    /// Query the [catalog](https://github.com/cloudflare/workerd/blob/12d79f4236ce9115700f348e7fb9dbd31246c6fc/src/cloudflare/internal/ai-api.ts#L409-L419). Pass a serializable object with [filters](https://github.com/cloudflare/workerd/blob/12d79f4236ce9115700f348e7fb9dbd31246c6fc/src/cloudflare/internal/ai-api.ts#L78-L86) such as
    /// `task`, `search`, `page`, and `per_page`.
    pub async fn models(&self, filter: impl Serialize) -> spelter::Result<Vec<ModelInfo>> {
        match &self.0 {
            Backend::Cloudflare(ai) => {
                let native: &NativeAi = ai.as_ref().unchecked_ref();
                let promise = crate::js(native.models(encode(filter)?))?;
                let result = crate::js(::worker::js_sys::futures::JsFuture::from(promise).await)?;
                Ok(serde_wasm_bindgen::from_value(result)?)
            }
            #[cfg(not(spelter_function))]
            Backend::Fixtures(fixtures) => Ok(serde_json::from_value(
                fixtures.models(&serde_json::to_value(filter)?)?,
            )?),
        }
    }

    /// Select a model for one or more requests.
    pub fn model<'a>(&'a self, name: &'a str) -> Model<'a> {
        Model {
            client: self,
            name,
            gateway: None,
        }
    }
}

// workers-rs takes two arguments. workerd accepts a third for gateway options.
// https://github.com/cloudflare/workers-rs/blob/fcc2fae203cf6d3f9f1e074713772cfafc9793e5/worker/src/ai.rs#L21-L31
// https://github.com/cloudflare/workerd/blob/12d79f4236ce9115700f348e7fb9dbd31246c6fc/src/cloudflare/internal/ai-api.ts#L309-L313
#[wasm_bindgen]
extern "C" {
    type NativeAi;
    #[wasm_bindgen(structural, method, catch, js_name = run)]
    fn run_with_options(
        this: &NativeAi,
        model: &str,
        input: JsValue,
        options: JsValue,
    ) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch)]
    fn models(
        this: &NativeAi,
        filter: JsValue,
    ) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
}

pub(crate) fn encode(input: impl Serialize) -> spelter::Result<JsValue> {
    Ok(input.serialize(&serde_wasm_bindgen::Serializer::json_compatible())?)
}

/// One model returned by the Workers AI catalog.
#[derive(Debug, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// One turn of a conversation for models with a messages interface.
#[derive(Serialize, Debug, Copy, Clone)]
#[serde(tag = "role", content = "content", rename_all = "lowercase")]
pub enum Message<'a> {
    System(&'a str),
    User(&'a str),
    Assistant(&'a str),
}

/// A Clef choice drawn from the supplied alternatives. The scores
/// describe the model's prediction, not the correctness of its answer.
#[derive(Debug, Deserialize)]
pub struct Choice {
    pub choice: String,
    pub confidence: f64,
    pub probabilities: BTreeMap<String, f64>,
}

#[derive(Serialize)]
pub(crate) struct Chat<'a> {
    pub messages: &'a [Message<'a>],
    pub stream: bool,
}

#[derive(Deserialize)]
struct Text {
    response: String,
}

/// A model selection. No request is made until a method is awaited.
pub struct Model<'a> {
    client: &'a Run,
    name: &'a str,
    gateway: Option<&'a str>,
}

impl<'a> Model<'a> {
    /// Route these calls through an existing [Cloudflare AI Gateway](https://developers.cloudflare.com/ai-gateway/usage/providers/workersai/#workers-binding).
    pub fn gateway(mut self, id: &'a str) -> Self {
        self.gateway = Some(id);
        self
    }

    async fn invoke(&self, input: impl Serialize) -> spelter::Result<JsValue> {
        #[derive(Serialize)]
        struct Gateway<'a> {
            id: &'a str,
        }
        #[derive(Serialize)]
        struct Options<'a> {
            gateway: Gateway<'a>,
        }
        #[cfg_attr(spelter_function, allow(irrefutable_let_patterns))]
        let Backend::Cloudflare(ai) = &self.client.0 else {
            return Err(spelter::Error::invalid(
                "a stream is not available from recorded calls",
            ));
        };
        let options = match self.gateway {
            Some(id) => encode(Options {
                gateway: Gateway { id },
            })?,
            None => JsValue::UNDEFINED,
        };
        let native: &NativeAi = ai.as_ref().unchecked_ref();
        let promise = crate::js(native.run_with_options(self.name, encode(input)?, options))?;
        crate::js(::worker::js_sys::futures::JsFuture::from(promise).await)
    }

    /// Use a model-specific input and deserialize its response.
    pub async fn run<T: DeserializeOwned>(&self, input: impl Serialize) -> spelter::Result<T> {
        match &self.client.0 {
            Backend::Cloudflare(_) => {
                Ok(serde_wasm_bindgen::from_value(self.invoke(input).await?)?)
            }
            #[cfg(not(spelter_function))]
            Backend::Fixtures(fixtures) => {
                let reply =
                    fixtures.call(self.name, self.gateway, &serde_json::to_value(input)?)?;
                Ok(serde_json::from_value(reply)?)
            }
        }
    }

    /// Read binary output or a streaming response without buffering it.
    /// Return it as the body of a response, or read it with
    /// [`Body::bytes`](crate::worker::Body::bytes).
    pub async fn run_bytes(&self, input: impl Serialize) -> spelter::Result<worker::Body> {
        let stream = self
            .invoke(input)
            .await?
            .dyn_into::<::worker::web_sys::ReadableStream>()
            .map_err(|_| spelter::Error::msg("expected a stream from Workers AI"))?;
        Ok(worker::Body::stream(::worker::Body::new(stream)))
    }

    /// For instruction models that accept a prompt and return a response.
    pub async fn prompt(&self, prompt: &str) -> spelter::Result<String> {
        #[derive(Serialize)]
        struct Input<'a> {
            prompt: &'a str,
        }
        Ok(self.run::<Text>(Input { prompt }).await?.response)
    }

    /// Send a conversation to a model that returns a `response` string.
    pub async fn chat(&self, messages: &[Message<'_>]) -> spelter::Result<String> {
        Ok(self
            .run::<Text>(Chat {
                messages,
                stream: false,
            })
            .await?
            .response)
    }

    /// Stream the model's raw server-sent events. Forward them as the body
    /// of a response with Content-Type `text/event-stream`.
    pub async fn stream(&self, messages: &[Message<'_>]) -> spelter::Result<worker::Body> {
        self.run_bytes(Chat {
            messages,
            stream: true,
        })
        .await
    }

    /// Ask [Clef or Clef Flash](https://developers.cloudflare.com/workers-ai/concepts/decision-models/#how-decision-models-work) to choose one of 2–255 named options.
    /// The state and instructions travel in separate fields.
    pub async fn choose(
        &self,
        state: impl Serialize,
        instructions: &str,
        options: &[(&str, &str)],
    ) -> spelter::Result<Choice> {
        #[derive(Serialize)]
        struct Question<'a> {
            r#type: &'static str,
            instructions: &'a str,
            criteria: &'a BTreeMap<&'a str, &'a str>,
        }
        #[derive(Serialize)]
        struct Input<'a, S> {
            model: &'a str,
            state: S,
            questions: ResultField<Question<'a>>,
        }
        #[derive(Serialize, Deserialize)]
        struct ResultField<T> {
            result: T,
        }
        #[derive(Deserialize)]
        struct Output {
            answers: ResultField<Choice>,
        }
        let model = match self.name {
            "@cf/cloudflare/clef" => "clef",
            "@cf/cloudflare/clef-flash" => "clef-flash",
            _ => {
                return Err(spelter::Error::invalid(
                    "choose requires a Clef or Clef Flash model",
                ));
            }
        };
        let criteria: BTreeMap<_, _> = options.iter().copied().collect();
        if instructions.trim().is_empty()
            || !(2..=255).contains(&options.len())
            || options.len() != criteria.len()
            || criteria.keys().any(|key| key.trim().is_empty())
        {
            return Err(spelter::Error::invalid(
                "provide instructions and 2–255 distinct named choices",
            ));
        }
        let question = Question {
            r#type: "choice",
            instructions,
            criteria: &criteria,
        };
        let input = Input {
            model,
            state,
            questions: ResultField { result: question },
        };
        let answer = self.run::<Output>(&input).await?.answers.result;
        if !criteria.contains_key(answer.choice.as_str())
            || !(0.0..=1.0).contains(&answer.confidence)
            || !answer
                .probabilities
                .keys()
                .map(String::as_str)
                .eq(criteria.keys().copied())
            || !answer
                .probabilities
                .values()
                .all(|p| (0.0..=1.0).contains(p))
        {
            return Err(spelter::Error::invalid(
                "unexpected choice or probabilities from Workers AI",
            ));
        }
        Ok(answer)
    }

    /// For embedding models that return one vector per text.
    pub async fn embed(&self, text: &str) -> spelter::Result<Vec<f32>> {
        Ok(self.embed_many(&[text]).await?.remove(0))
    }

    /// Embed a batch in one request. Preserve the order of the input.
    pub async fn embed_many(&self, text: &[&str]) -> spelter::Result<Vec<Vec<f32>>> {
        #[derive(Serialize)]
        struct Input<'a> {
            text: &'a [&'a str],
        }
        #[derive(Deserialize)]
        struct Output {
            data: Vec<Vec<f32>>,
        }
        if text.is_empty() {
            return Err(spelter::Error::invalid(
                "provide at least one text to embed",
            ));
        }
        let Output { data } = self.run(Input { text }).await?;
        if data.len() != text.len()
            || data.iter().any(|v| {
                v.is_empty() || v.len() != data[0].len() || !v.iter().all(|n| n.is_finite())
            })
        {
            return Err(spelter::Error::invalid(
                "expected one finite embedding of the same size per text",
            ));
        }
        Ok(data)
    }
}
