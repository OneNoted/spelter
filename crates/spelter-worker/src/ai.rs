use crate::{Field, sealed};

/// Access to Workers AI. This grants inference on the account. Choosing a
/// particular model or gateway in application code does not limit that grant.
///
/// ```
/// use spelter_worker::{Ai, Worker};
/// #[derive(Worker)]
/// struct Assistant { ai: Ai }
/// let assistant = Assistant { ai: Ai };
/// ```
#[cfg(not(target_arch = "wasm32"))]
pub struct Ai;

/// A Workers AI client. Use `model` for text and embeddings, or the native
/// client's `run` and `run_bytes` for model-specific inputs and streaming.
#[cfg(target_arch = "wasm32")]
pub struct Ai(worker::Ai);

impl sealed::Field for Ai {}
impl Field for Ai {
    const KIND: &'static str = "Ai";

    #[cfg(not(target_arch = "wasm32"))]
    fn bind(self) -> crate::Binding {
        crate::Binding::Ai {}
    }

    #[cfg(target_arch = "wasm32")]
    fn read(env: &worker::Env, name: &str) -> worker::Result<Self> {
        env.ai(name).map(Self)
    }
}

#[cfg(target_arch = "wasm32")]
pub use client::*;

#[cfg(target_arch = "wasm32")]
mod client {
    use std::collections::BTreeMap;

    use super::Ai;
    use serde::{Deserialize, Serialize, de::DeserializeOwned};
    use worker::wasm_bindgen::{self, JsCast, JsValue, prelude::wasm_bindgen};
    use worker::{
        ByteStream, Result,
        js_sys::{Promise, futures::JsFuture},
        web_sys::ReadableStream,
    };

    // workers-rs exposes the two-argument call. Cloudflare also accepts
    // gateway options as the third argument and exposes a model catalog.
    #[wasm_bindgen]
    extern "C" {
        type NativeAi;
        #[wasm_bindgen(structural, method, catch, js_name = run)]
        fn run_with_options(
            this: &NativeAi,
            model: &str,
            input: JsValue,
            options: JsValue,
        ) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch)]
        fn models(this: &NativeAi, filter: JsValue) -> std::result::Result<Promise, JsValue>;
    }

    impl std::ops::Deref for Ai {
        type Target = worker::Ai;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    pub(crate) fn encode(input: impl Serialize) -> Result<JsValue> {
        Ok(input.serialize(&serde_wasm_bindgen::Serializer::json_compatible())?)
    }

    /// One model returned by the Workers AI catalog.
    #[derive(Debug, Deserialize)]
    pub struct AiModelInfo {
        pub id: String,
        pub name: String,
        pub description: String,
    }

    /// One turn of a conversation for models with a messages interface.
    #[derive(Serialize, Debug, Copy, Clone)]
    #[serde(tag = "role", content = "content", rename_all = "lowercase")]
    pub enum AiMessage<'a> {
        System(&'a str),
        User(&'a str),
        Assistant(&'a str),
    }

    /// A Clef choice drawn from the supplied alternatives. The scores
    /// describe the model's prediction, not the correctness of its answer.
    #[derive(Debug, Deserialize)]
    pub struct AiChoice {
        pub choice: String,
        pub confidence: f64,
        pub probabilities: BTreeMap<String, f64>,
    }

    #[derive(Serialize)]
    pub(crate) struct Chat<'a> {
        pub messages: &'a [AiMessage<'a>],
        pub stream: bool,
    }

    #[derive(Deserialize)]
    struct Text {
        response: String,
    }

    impl Ai {
        fn native(&self) -> &NativeAi {
            self.0.as_ref().unchecked_ref()
        }

        /// Query the catalog. Pass a serializable object with fields such as
        /// `task`, `search`, `page`, and `per_page`.
        pub async fn models(&self, filter: impl Serialize) -> Result<Vec<AiModelInfo>> {
            let result = JsFuture::from(self.native().models(encode(filter)?)?).await?;
            Ok(serde_wasm_bindgen::from_value(result)?)
        }

        /// Select a model for one or more requests.
        pub fn model<'a>(&'a self, name: &'a str) -> AiModel<'a> {
            AiModel {
                client: self,
                name,
                gateway: None,
            }
        }
    }

    /// A model selection. No request is made until a method is awaited.
    pub struct AiModel<'a> {
        client: &'a Ai,
        name: &'a str,
        gateway: Option<&'a str>,
    }

    impl<'a> AiModel<'a> {
        /// Route these calls through an existing Cloudflare AI Gateway.
        pub fn gateway(mut self, id: &'a str) -> Self {
            self.gateway = Some(id);
            self
        }

        async fn invoke(&self, input: impl Serialize) -> Result<JsValue> {
            #[derive(Serialize)]
            struct Gateway<'a> {
                id: &'a str,
            }
            #[derive(Serialize)]
            struct Options<'a> {
                gateway: Gateway<'a>,
            }
            let options = match self.gateway {
                Some(id) => encode(Options {
                    gateway: Gateway { id },
                })?,
                None => JsValue::UNDEFINED,
            };
            let promise =
                self.client
                    .native()
                    .run_with_options(self.name, encode(input)?, options)?;
            Ok(JsFuture::from(promise).await?)
        }

        /// Use a model-specific input and deserialize its response.
        pub async fn run<T: DeserializeOwned>(&self, input: impl Serialize) -> Result<T> {
            Ok(serde_wasm_bindgen::from_value(self.invoke(input).await?)?)
        }

        /// Read binary output or a streaming response without buffering it.
        pub async fn run_bytes(&self, input: impl Serialize) -> Result<ByteStream> {
            let stream = self
                .invoke(input)
                .await?
                .dyn_into::<ReadableStream>()
                .map_err(|_| worker::Error::from("expected a stream from Workers AI"))?;
            Ok(stream.into())
        }

        /// For instruction models that accept a prompt and return a response.
        pub async fn prompt(&self, prompt: &str) -> Result<String> {
            #[derive(Serialize)]
            struct Input<'a> {
                prompt: &'a str,
            }
            Ok(self.run::<Text>(Input { prompt }).await?.response)
        }

        /// Send a conversation to a model that returns a `response` string.
        pub async fn chat(&self, messages: &[AiMessage<'_>]) -> Result<String> {
            Ok(self
                .run::<Text>(Chat {
                    messages,
                    stream: false,
                })
                .await?
                .response)
        }

        /// Stream the model's raw server-sent events. Forward them with
        /// `worker::Response::from_stream` and Content-Type text/event-stream.
        pub async fn stream(&self, messages: &[AiMessage<'_>]) -> Result<ByteStream> {
            self.run_bytes(Chat {
                messages,
                stream: true,
            })
            .await
        }

        /// Ask Clef or Clef Flash to choose one of 2–255 named options.
        /// The state and instructions travel in separate fields.
        pub async fn choose(
            &self,
            state: impl Serialize,
            instructions: &str,
            options: &[(&str, &str)],
        ) -> Result<AiChoice> {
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
                answers: ResultField<AiChoice>,
            }
            let model = match self.name {
                "@cf/cloudflare/clef" => "clef",
                "@cf/cloudflare/clef-flash" => "clef-flash",
                _ => return Err("choose requires a Clef or Clef Flash model".into()),
            };
            let criteria: BTreeMap<_, _> = options.iter().copied().collect();
            if instructions.trim().is_empty()
                || !(2..=255).contains(&options.len())
                || options.len() != criteria.len()
                || criteria.keys().any(|key| key.trim().is_empty())
            {
                return Err("provide instructions and 2–255 distinct named choices".into());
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
                return Err("unexpected choice or probabilities from Workers AI".into());
            }
            Ok(answer)
        }

        /// For embedding models that return one vector per text.
        pub async fn embed(&self, text: &str) -> Result<Vec<f32>> {
            Ok(self.embed_many(&[text]).await?.remove(0))
        }

        /// Embed a batch in one request. Preserve the order of the input.
        pub async fn embed_many(&self, text: &[&str]) -> Result<Vec<Vec<f32>>> {
            #[derive(Serialize)]
            struct Input<'a> {
                text: &'a [&'a str],
            }
            #[derive(Deserialize)]
            struct Output {
                data: Vec<Vec<f32>>,
            }
            if text.is_empty() {
                return Err("provide at least one text to embed".into());
            }
            let Output { data } = self.run(Input { text }).await?;
            if data.len() != text.len()
                || data.iter().any(|v| {
                    v.is_empty() || v.len() != data[0].len() || !v.iter().all(|n| n.is_finite())
                })
            {
                return Err("expected one finite embedding of the same size per text".into());
            }
            Ok(data)
        }
    }
}
