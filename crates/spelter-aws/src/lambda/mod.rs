//! AWS Lambda functions written in Rust.
//!
//! A [`Function`] carries its code. What it may touch is a type, and its
//! handler is an async function of that type:
//!
//! ```ignore
//! use spelter::prelude::*;
//! use spelter_aws::{lambda, s3};
//!
//! spelter::declare! {
//!     /// Where photos are stored.
//!     pub Photos: s3::Bucket = s3::Bucket::new("Photos");
//! }
//!
//! /// Everything the API is given. Nothing else is in its role's policy.
//! #[derive(Bindings)]
//! struct Api {
//!     photos: s3::GetObject<Photos>,
//! }
//!
//! async fn serve(api: &Api, request: lambda::Request) -> Result<lambda::Response<lambda::Body>, lambda::Error> {
//!     let key = request.uri().path().trim_start_matches('/');
//!     Ok(match api.photos.get(key).await? {
//!         Some(bytes) => lambda::Response::new(bytes.into()),
//!         None => lambda::Response::builder().status(404).body("not found".into())?,
//!     })
//! }
//!
//! pub fn api() -> lambda::Function<Api> {
//!     lambda::Function::new("Api").url(true).http(serve)
//! }
//! ```
//!
//! Deploying builds this same program for Lambda's Linux, uploads it,
//! creates the function's role with one statement per field of `Api`, and
//! passes the bucket's name in the environment. Inside Lambda the program
//! builds an `Api`, with a client per field, and serves requests with it.
//!
//! The types rule out three mistakes. `api.photos.put(...)` does not
//! compile, because reading was all that was granted. A function without a
//! handler cannot be declared. And no client exists while the stack is
//! planned, so nothing can call AWS through one from your machine.

mod build;
mod function;
pub mod testing;

pub use build::{Build, CodeArtifact, Tool};
pub use function::{
    Architecture, Event, Function, FunctionAttrs, FunctionAttrsOutputs, FunctionBinding,
    FunctionEnv, FunctionResource, Handler, NoHandler, SecretValue,
};
pub use lambda_http::{self, Body, Request, RequestExt, Response};
pub use lambda_runtime::{self, Context};

/// The error type handlers return: any boxed error. spelter errors and AWS
/// SDK errors both convert into it with `?`.
pub type Error = lambda_runtime::Error;
