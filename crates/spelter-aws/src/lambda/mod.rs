//! AWS Lambda functions written in Rust.
//!
//! A [`Function`] carries its code. What it may touch is a type, and its
//! handler is an async function of that type:
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_aws::{lambda, s3};
//!
//! declare! {
//!     pub Photos: s3::Bucket = s3::Bucket::new("Photos");
//! }
//!
//! /// Application dependencies. The execution role also permits logging.
//! #[derive(Bindings)]
//! struct ApiDeps {
//!     photos: s3::GetObject<Photos>,
//! }
//!
//! async fn serve(deps: &ApiDeps, request: lambda::Request) -> Result<lambda::Response<lambda::Body>> {
//!     let key = request.uri().path().trim_start_matches('/');
//!     Ok(match deps.photos.get(key).await? {
//!         Some(bytes) => lambda::Response::new(bytes.into()),
//!         None => lambda::Response::builder().status(404).body("not found".into())?,
//!     })
//! }
//!
//! fn api() -> lambda::Function<ApiDeps, lambda::Request> {
//!     lambda::Function::new("Api").handler(serve).url(true)
//! }
//! ```
//!
//! Deploying builds this same program for Lambda's Linux, uploads it,
//! creates the function's role with what each field of `Api` asks it to
//! allow, and wires the bucket's name to the field that reads it. Inside
//! Lambda the program builds an `Api`, with a client per field, and serves
//! requests with it.
//!
//! The handler's event chooses what starts the function: a
//! [`Request`] gets a URL, an [`sqs::Batch`](crate::sqs::Batch) gets the
//! queue's event source mapping, and any other JSON type makes the
//! function callable with `Invoke` (with the `invoke` feature). See
//! [`Trigger`].
//!
//! The types rule out these mistakes. `deps.photos.put(...)` does not
//! compile, because reading was all that was granted. A function without a
//! handler cannot be declared, and only an HTTP function has a URL.
//! Invoking a function with the wrong event, or reading the wrong reply,
//! does not compile. Planning a function records its grants without
//! connecting its clients. After deployment, [`crate::Aws::client`]
//! connects a separate client using the caller's credentials.

mod build;
#[cfg(not(spelter_function))]
mod compile;
#[cfg(not(spelter_function))]
mod deploy;
#[cfg(all(feature = "sqs", not(spelter_function)))]
pub(crate) use deploy::ALIAS;
#[cfg(not(spelter_function))]
pub(crate) use deploy::log_group_name;
#[cfg(any(feature = "sqs", not(spelter_function)))]
pub(crate) const QUEUE_EVENT_SOURCE: &str = "AWS.SQS.QueueEventSource";
mod function;
#[cfg(feature = "invoke")]
mod invoke;
mod ssm;
#[cfg(feature = "invoke")]
pub use invoke::{Invoke, InvokeError};
#[cfg(not(spelter_function))]
pub mod testing;
mod trigger;

pub use build::{Build, CodeArtifact, Tool};
pub use function::{
    Allow, Architecture, Env, EnvValue, Function, FunctionAttrs, FunctionAttrsOutputs,
    FunctionProps, Handler, NoHandler, NoReply,
};
pub use lambda_http::{self, Body, Request, RequestExt, Response};
pub use lambda_runtime::{self, Context, Diagnostic};
pub use trigger::{Answer, HANDLER_ERROR, Respond, Trigger, context, diagnose, serve_events};

/// The name a declaration type was given: `Publish` for
/// `declare! { pub Publish: ... }`, or the last segment of its Rust path.
#[cfg(feature = "invoke")]
pub(crate) fn declared_name<D: spelter::Declare>() -> &'static str {
    if D::NAME.is_empty() {
        let full = std::any::type_name::<D>();
        let base = full.split('<').next().unwrap_or(full);
        base.rsplit("::").next().unwrap_or(base)
    } else {
        D::NAME
    }
}
