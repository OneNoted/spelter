//! AWS for [spelter].
//!
//! [`Aws`] is the provider of everything here. A stack builds one from the
//! standard AWS configuration the first time an AWS resource is declared.
//!
//! Resources:
//!
//! - [`s3::Bucket`]
//! - `sqs::Queue`, which carries one message type, and
//!   `sqs::Subscription`, with the `sqs` feature
//! - [`lambda::Function`], a Lambda function whose code is your Rust
//!   program. The event its handler takes chooses what starts it
//! - [`logs::Group`], a CloudWatch Logs log group. Every function declares
//!   its own
//! - [`bedrock::Model`], a model on Amazon Bedrock, which a stack looks up
//!
//! Bindings, which give a function one capability on one resource:
//!
//! - [`s3::GetObject`], [`s3::PutObject`], [`s3::DeleteObject`],
//!   [`s3::ListObjects`]
//! - `sqs::Send`, with the `sqs` feature. A handler that takes an
//!   `sqs::Batch` consumes its queue
//! - `lambda::Invoke`, with the `invoke` feature, which calls a declared
//!   function with its own event and reply types
//! - [`bedrock::Converse`], which asks a model
//! - [`spelter::Var`], a variable declared with `spelter::vars!`, which a
//!   function gets as an environment variable named after it
//! - [`spelter::SecretValue`], a secret declared with `spelter::secret!`,
//!   read at cold start from a pinned version of an encrypted parameter
//!
//! With the `cloudflare` feature, a Worker of `spelter-cloudflare` can hold the
//! S3, SQS, Lambda and Bedrock bindings too, and calls AWS without a key.
//!
//! A handler returns [`spelter::Result`]. With the `testing` feature every
//! capability has a form in memory, so a handler can be called in a native
//! test: `s3::GetObject::memory(&bucket)` on an [`s3::Memory`] bucket,
//! `sqs::Send::memory()`, `lambda::Invoke::answering(f)`,
//! `bedrock::Converse::answering(f)`, and
//! `Var::new(value)` and `SecretValue::new(value)` from the SDK.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_aws::{lambda, s3};
//!
//! declare! {
//!     pub Notes: s3::Bucket = s3::Bucket::new("Notes");
//! }
//!
//! #[derive(Bindings)]
//! struct ApiDeps {
//!     notes: s3::GetObject<Notes>,
//! }
//!
//! async fn serve(deps: &ApiDeps, request: lambda::Request) -> Result<String> {
//!     let key = request.uri().path().trim_start_matches('/');
//!     Ok(deps.notes.get_string(key).await?.unwrap_or_else(|| "no such note".to_string()))
//! }
//!
//! fn main() -> App {
//!     Stack::new("notes").program(|cx| async move {
//!         let api = cx.add(lambda::Function::new("Api").handler(serve).url(true));
//!         Ok(outputs! { url: api.url })
//!     })
//! }
//! ```
//!
//! Credentials and region come from the standard AWS configuration:
//! `AWS_PROFILE`, `AWS_REGION`, SSO, and so on.

#![cfg_attr(
    target_arch = "wasm32",
    allow(dead_code, unreachable_code, unused_variables)
)]

#[cfg(any(feature = "cloudflare", not(target_arch = "wasm32")))]
mod again;
#[cfg(not(target_arch = "wasm32"))]
mod aws;
#[cfg(target_arch = "wasm32")]
#[path = "aws/wasm.rs"]
mod aws;
pub mod bedrock;
#[cfg(not(spelter_function))]
pub mod emulator;
pub mod iam;
mod kms;
pub use kms::Kms;
pub mod lambda;
pub mod logs;
#[cfg(not(spelter_function))]
mod ownership;
#[cfg(any(feature = "cloudflare", not(target_arch = "wasm32")))]
mod refusal;
#[cfg(not(spelter_function))]
mod role;
pub mod s3;
#[cfg(feature = "sqs")]
pub mod sqs;
#[cfg(feature = "cloudflare")]
mod worker;

pub use aws::Aws;
#[cfg(not(spelter_function))]
pub use aws::DeploymentClient;

#[cfg(all(feature = "sqs", not(feature = "cloudflare")))]
spelter::manages!(Aws: bedrock::Model, s3::Bucket, lambda::Function<(), (), ()>, logs::Group, sqs::Queue<()>, sqs::Subscription);
#[cfg(not(any(feature = "sqs", feature = "cloudflare")))]
spelter::manages!(Aws: bedrock::Model, s3::Bucket, lambda::Function<(), (), ()>, logs::Group);
#[cfg(all(feature = "sqs", feature = "cloudflare"))]
spelter::manages!(Aws: bedrock::Model, s3::Bucket, lambda::Function<(), (), ()>, logs::Group, sqs::Queue<()>, sqs::Subscription, worker::Issuer, worker::Role, worker::Policy);
#[cfg(all(feature = "cloudflare", not(feature = "sqs")))]
spelter::manages!(Aws: bedrock::Model, s3::Bucket, lambda::Function<(), (), ()>, logs::Group, worker::Issuer, worker::Role, worker::Policy);
