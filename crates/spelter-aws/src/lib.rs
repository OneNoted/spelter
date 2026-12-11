//! AWS for [spelter].
//!
//! [`Aws`] is the provider of everything here. Pass one to
//! `Stack::providers`; without it, declaring an AWS resource does not
//! compile.
//!
//! Resources:
//!
//! - [`s3::Bucket`]
//! - [`lambda::Function`], a Lambda function whose code is your Rust
//!   program
//!
//! Bindings, which give a function one capability on one resource:
//!
//! - [`s3::GetObject`], [`s3::PutObject`], [`s3::DeleteObject`],
//!   [`s3::ListObjects`]
//! - [`lambda::SecretValue`], a secret read at start from an encrypted
//!   parameter only that function may read
//!
//! ```ignore
//! use std::process::ExitCode;
//! use spelter::prelude::*;
//! use spelter_aws::{Aws, lambda, s3};
//!
//! spelter::declare! {
//!     /// Where notes are stored.
//!     pub Notes: s3::Bucket = s3::Bucket::new("Notes");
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
//!         .providers(Aws::from_env())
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
pub mod iam;
pub mod lambda;
pub mod s3;

pub use aws::Aws;

spelter::provider_set!(Aws: s3::Bucket, lambda::FunctionResource);
