//! Models on [Amazon Bedrock](https://docs.aws.amazon.com/bedrock/latest/userguide/what-is-bedrock.html), for a Lambda function or a Worker, without a key.
//!
//! ```
//! use spelter::prelude::*;
//! use spelter_aws::bedrock::{self, Message};
//!
//! declare! {
//!     pub Claude: bedrock::Model = bedrock::Model::new("Claude", "anthropic.claude-sonnet-5-5");
//! }
//!
//! #[derive(Bindings)]
//! pub struct Deps {
//!     claude: bedrock::Converse<Claude>,
//! }
//!
//! async fn shorten(deps: &Deps, text: &str) -> Result<String> {
//!     let messages = [
//!         Message::System("Answer with one sentence."),
//!         Message::User(text),
//!     ];
//!     Ok(deps.claude.chat(&messages).await?.text())
//! }
//! ```
//!
//! The stack looks the model up with `cx.lookup(Claude)`.

use std::marker::PhantomData;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spelter::futures::stream::{BoxStream, Stream, StreamExt};
use spelter::{Error, Grant, prelude::*};
#[cfg(feature = "cloudflare")]
use spelter_cloudflare::worker::Worker;

use crate::Aws;
use crate::iam::{Needs, Reaches};
use crate::lambda::{Env, Function};

#[cfg(not(spelter_function))]
mod deploy;
#[cfg(any(feature = "cloudflare", not(target_arch = "wasm32")))]
mod wire;
#[cfg(feature = "cloudflare")]
pub(crate) use wire::opened;

#[spelter::attrs]
pub struct ModelAttrs {
    /// What a call names: the model, or the inference profile that leads to it.
    pub id: String,
    /// Everything a call needs a right on: the profile, and the model in each
    /// region the profile may send the call to.
    pub arns: Vec<String>,
}

/// A model that Bedrock serves in the stack's region. Spelter creates nothing:
/// declare it with `cx.lookup`.
///
/// The second argument is the [model's ID](https://docs.aws.amazon.com/bedrock/latest/userguide/model-cards.html),
/// without `eu.` or `global.` before it. A call is answered in the region
/// itself where the model runs there, and otherwise in the regions of the one
/// [profile](https://docs.aws.amazon.com/bedrock/latest/userguide/cross-region-inference.html)
/// for that part of the world, which the plan lists. Where there is no such
/// profile, or more than one, choose with [`through`](Model::through).
///
/// Somebody has to accept a provider's terms once for the account, and the
/// plan says when nobody has. Spelter never accepts them.
///
/// The deployer needs `bedrock:GetFoundationModel`,
/// `bedrock:ListInferenceProfiles` and `bedrock:GetFoundationModelAvailability`.
#[spelter::resource("AWS.Bedrock.Model", attrs = ModelAttrs, provider = Aws)]
pub struct Model {
    #[prop(required, immutable)]
    pub model: String,
    /// The profile that calls go through, by what stands before the model's ID,
    /// such as `eu`. With `global`, any commercial region may answer.
    #[prop(immutable)]
    pub through: Option<String>,
}

/// The capability to ask the model `M`, with Bedrock's
/// [`Converse`](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html),
/// which is the same for every model that takes messages.
///
/// It gives `bedrock:InvokeModel` and `bedrock:InvokeModelWithResponseStream`
/// on the model and its profile. A model that also runs in one of the profile's
/// regions by itself can be called there directly.
///
/// With the `testing` feature, [`Converse::answering`] stands in for the model
/// in a native test.
pub struct Converse<M> {
    target: Target,
    declared: PhantomData<fn() -> M>,
}

enum Target {
    #[cfg(not(target_arch = "wasm32"))]
    Direct {
        client: Box<crate::aws::direct::Direct>,
        model: String,
    },
    #[cfg(feature = "cloudflare")]
    Signed {
        client: crate::worker::Client,
        model: String,
    },
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(Say),
}

#[cfg(all(feature = "testing", not(spelter_function)))]
type Say = std::sync::Arc<dyn Fn(&Value) -> Result<Reply> + Send + Sync>;

fn converse<H, M>(cx: &Scope) -> Result<Grant<H, String>>
where
    H: Reaches,
    M: Declare<Resource = Model> + Default + 'static,
{
    let model = cx.resolve::<M>();
    let capability = "AWS.Bedrock.Converse";
    let actions = [
        "bedrock:InvokeModel",
        "bedrock:InvokeModelWithResponseStream",
    ];
    let needs = [Needs::on_all(&actions, &model.arns)];
    let grant = H::wired::<M>(capability, "MODEL", &model.id).may("ask", &model);
    H::reach::<M, _>(cx, capability, &needs, grant)
}

impl<M> Bindings<Function> for Converse<M>
where
    M: Declare<Resource = Model> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
        converse::<_, M>(cx)
    }

    #[cfg(target_arch = "wasm32")]
    async fn connect(_: String, _: &Env) -> Result<Self> {
        Err(crate::lambda::elsewhere())
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn connect(model: String, env: &Env) -> Result<Self> {
        let client = Box::new(crate::aws::direct::Direct::new(env.config())?);
        Ok(Target::Direct { client, model }.into())
    }
}

#[cfg(feature = "cloudflare")]
impl<M> Bindings<Worker> for Converse<M>
where
    M: Declare<Resource = Model> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Worker, String>> {
        converse::<_, M>(cx)
    }

    async fn connect(wired: String, env: &spelter_cloudflare::worker::Env) -> Result<Self> {
        let (client, model) = crate::worker::Client::connect(env, &wired)?;
        Ok(Target::Signed { client, model }.into())
    }
}

impl<M> From<Target> for Converse<M> {
    fn from(target: Target) -> Self {
        Converse {
            target,
            declared: PhantomData,
        }
    }
}

/// One turn of a conversation.
#[derive(Clone, Copy, Debug)]
pub enum Message<'a> {
    System(&'a str),
    User(&'a str),
    Assistant(&'a str),
}

fn said(messages: &[Message<'_>]) -> Value {
    let (mut system, mut turns) = (Vec::new(), Vec::new());
    for message in messages {
        let (role, text) = match message {
            Message::System(text) => {
                system.push(json!({ "text": text }));
                continue;
            }
            Message::User(text) => ("user", text),
            Message::Assistant(text) => ("assistant", text),
        };
        turns.push(json!({ "role": role, "content": [{ "text": text }] }));
    }
    match system.is_empty() {
        true => json!({ "messages": turns }),
        false => json!({ "system": system, "messages": turns }),
    }
}

/// Tokens, which is what a call costs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_write_input_tokens: u64,
}

/// What a model answered.
#[derive(Clone, Debug)]
pub struct Answer {
    /// As [Bedrock sent it](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html#API_runtime_Converse_ResponseSyntax).
    pub json: Value,
}

impl Answer {
    /// The text in it, without tool calls and reasoning.
    pub fn text(&self) -> String {
        let blocks = self.message()["content"].as_array();
        let texts = blocks.into_iter().flatten();
        texts.filter_map(|block| block["text"].as_str()).collect()
    }

    /// To send back as a turn in the next call.
    pub fn message(&self) -> &Value {
        &self.json["output"]["message"]
    }

    /// Why the model stopped, such as `end_turn`, `max_tokens`, `tool_use` or
    /// `content_filtered`.
    pub fn stop_reason(&self) -> &str {
        self.json["stopReason"].as_str().unwrap_or_default()
    }

    pub fn usage(&self) -> Usage {
        Usage::deserialize(&self.json["usage"]).unwrap_or_default()
    }
}

/// One [event](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ConverseStreamOutput.html)
/// of an answer that is being written.
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    /// Such as `contentBlockDelta`.
    pub event: String,
    pub json: Value,
}

impl Piece {
    /// The next bit of text, if this is one.
    pub fn text(&self) -> Option<&str> {
        self.json["delta"]["text"].as_str()
    }

    /// Why the model stopped, in the event that says so.
    pub fn stop_reason(&self) -> Option<&str> {
        self.json["stopReason"].as_str()
    }

    /// In the last event.
    pub fn usage(&self) -> Option<Usage> {
        Usage::deserialize(self.json.get("usage")?).ok()
    }
}

/// An answer that is being written. It is complete once the model has said why
/// it stopped, and one that breaks off before ends with an error.
pub struct Pieces(BoxStream<'static, Result<Piece>>);

impl Pieces {
    pub async fn next(&mut self) -> Option<Result<Piece>> {
        self.0.next().await
    }

    /// Only the text, such as for a Worker's `Response::streaming`.
    pub fn text(self) -> impl Stream<Item = Result<String>> + Send + 'static {
        self.0.filter_map(|piece| {
            let text = piece.map(|piece| piece.text().map(str::to_owned));
            std::future::ready(text.transpose())
        })
    }
}

impl<M> Converse<M> {
    pub async fn chat(&self, messages: &[Message<'_>]) -> Result<Answer> {
        self.converse(said(messages)).await
    }

    pub async fn stream(&self, messages: &[Message<'_>]) -> Result<Pieces> {
        self.converse_stream(said(messages)).await
    }

    /// Send [`Converse`'s own JSON](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html#API_runtime_Converse_RequestBody),
    /// with tools, images or what else the model takes.
    pub async fn converse(&self, input: impl Serialize) -> Result<Answer> {
        self.target.answer(serde_json::to_value(input)?).await
    }

    /// [`converse`](Converse::converse), while the answer is being written.
    pub async fn converse_stream(&self, input: impl Serialize) -> Result<Pieces> {
        self.target.pieces(serde_json::to_value(input)?).await
    }
}

impl Target {
    async fn answer(&self, input: Value) -> Result<Answer> {
        let json = match *self {
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Target::Answering(ref answer) => answer(&input)?.whole()?,
            #[cfg(any(feature = "cloudflare", not(target_arch = "wasm32")))]
            _ => {
                let unread = self.asked("converse", &input).await?;
                serde_json::from_slice(&crate::again::read(unread).await?)?
            }
        };
        let answer = Answer { json };
        match answer.message().is_object() {
            true => Ok(answer),
            false => Err(Error::msg("Bedrock sent an answer without a message")),
        }
    }

    async fn pieces(&self, input: Value) -> Result<Pieces> {
        Ok(Pieces(match *self {
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Target::Answering(ref answer) => answer(&input)?.told(),
            #[cfg(any(feature = "cloudflare", not(target_arch = "wasm32")))]
            _ => wire::pieces(self.asked("converse-stream", &input).await?),
        }))
    }

    #[cfg(any(feature = "cloudflare", not(target_arch = "wasm32")))]
    async fn asked(&self, operation: &str, input: &Value) -> Result<crate::again::Unread> {
        match *self {
            #[cfg(not(target_arch = "wasm32"))]
            Target::Direct {
                ref client,
                ref model,
            } => {
                let request = wire::request(&client.region, model, operation, input)?;
                wire::opened(&**client, request).await
            }
            #[cfg(feature = "cloudflare")]
            Target::Signed {
                ref client,
                ref model,
            } => {
                let request = wire::request(&client.region, model, operation, input)?;
                client.open(request).await
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Target::Answering(_) => Err(Error::invalid("a model in a test is not called")),
        }
    }
}

#[cfg(all(feature = "testing", not(spelter_function)))]
mod reply;
#[cfg(all(feature = "testing", not(spelter_function)))]
pub use reply::Reply;

#[cfg(test)]
mod tests;
