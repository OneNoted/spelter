//! AWS for [spelter].
//!
//! [`Aws`] is the provider of everything here. A stack builds one from the
//! standard AWS configuration the first time an AWS resource is declared.
//!
//! Resources:
//!
//! - [`s3::Bucket`]
//! - [`sqs::Queue`] and [`sqs::Subscription`]
//! - [`lambda::Function`], a Lambda function whose code is your Rust
//!   program
//!
//! Bindings, which give a function one capability on one resource:
//!
//! - [`s3::GetObject`], [`s3::PutObject`], [`s3::DeleteObject`],
//!   [`s3::ListObjects`]
//! - [`sqs::SendMessage`] and [`sqs::QueueEventSource`]
//! - `lambda::InvokeFunction` and `lambda::rpc!` with the `invoke` feature
//! - [`lambda::SecretValue`], a secret read at start from an encrypted
//!   parameter only that function may read
//!
//! ```ignore
//! use std::process::ExitCode;
//! use spelter::prelude::*;
//! use spelter_aws::{lambda, s3};
//!
//! /// Where notes are stored.
//! #[derive(Default)]
//! pub struct Notes;
//!
//! impl Declare for Notes {
//!     type Resource = s3::Bucket;
//!
//!     fn declare(self, _: &StackInfo) -> s3::Bucket {
//!         s3::Bucket::new("Notes")
//!     }
//! }
//!
//! #[derive(Bindings)]
//! struct Api {
//!     notes: s3::GetObject<Notes>,
//! }
//!
//! async fn serve(api: &Api, request: lambda::Request) -> Result<String, lambda::Error> {
//!     let key = request.uri().path().trim_start_matches('/');
//!     Ok(api.notes.get_string(key).await?.unwrap_or_else(|| "no such note".to_string()))
//! }
//!
//! fn main() -> ExitCode {
//!     Stack::new("notes")
//!         .program(|cx| async move {
//!             let api = cx.add(lambda::Function::new("Api").url(true).http(serve));
//!             Ok(outputs! { url: api.url })
//!         })
//!         .main()
//! }
//! ```
//!
//! Credentials and region come from the standard AWS configuration:
//! `AWS_PROFILE`, `AWS_REGION`, SSO, and so on.

mod aws;
#[cfg(not(spelter_function))]
pub mod emulator;
pub mod iam;
pub mod lambda;
pub mod s3;
pub mod sqs;

pub use aws::Aws;
#[cfg(not(spelter_function))]
pub use aws::DeploymentClient;

spelter::manages!(Aws: s3::Bucket, lambda::Function<()>, sqs::Queue, sqs::Subscription);
