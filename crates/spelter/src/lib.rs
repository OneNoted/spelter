//! Infrastructure as Rust.
//!
//! spelter is a framework for building cloud applications in Rust. The
//! infrastructure and the code that runs on it are written in one program,
//! type-checked together and deployed together.
//!
//! A program declares resources on a [`Stack`]. Declaring touches nothing;
//! `deploy` compares what was declared with the last deploy, shows a plan,
//! and applies the difference:
//!
//! ```ignore
//! use std::process::ExitCode;
//! use spelter::prelude::*;
//! use spelter_aws::{Aws, s3};
//!
//! fn main() -> ExitCode {
//!     Stack::new("my-app")
//!         .providers(Aws::from_env())
//!         .program(|cx| async move {
//!             let photos = cx.add(s3::Bucket::new("Photos"));
//!             Ok(outputs! { bucket: photos.name })
//!         })
//!         .main()
//! }
//! ```
//!
//! ```sh
//! cargo run -- deploy              # stage dev_$USER
//! cargo run -- deploy --stage prod
//! ```
//!
//! The pieces:
//!
//! - A [`Resource`] is anything a cloud manages: a bucket, a queue, a
//!   function. Its attributes are [`Output`]s, typed values that exist once
//!   it is deployed. Passing one to another resource orders the two.
//! - A [`Provider`] implements the lifecycle of one resource type. Anything
//!   with an API can have one. A stack is given its providers, and
//!   declaring a resource whose provider is missing does not compile.
//! - [`Bindings`] are what a function is given: one capability on one
//!   resource per field. The same type grants the permission, passes the
//!   configuration and is the client.
//! - A [`Secret`] is never printed and never written to state.
//! - State ([`StateStore`]) records what was deployed, per stack and stage.

extern crate self as spelter;

mod binding;
mod cli;
mod engine;
mod error;
mod naming;
mod output;
mod plan;
mod provider;
mod resource;
pub mod retry;
mod scope;
mod secret;
mod stack;
mod state;

pub use binding::{Attach, Bindings, Connect, Host, connect_bindings, plan_bindings};
pub use engine::{Event, Reporter, Silent};
pub use error::{Error, Result, ResultExt};
pub use naming::{NameOptions, physical_name};
pub use output::{Input, Output, Outputs, Secret, ToOutputString, redact};
pub use plan::{Action, Change, Plan, PropChange};
pub use provider::{
    Context, Delete, Diff, DiffRequest, Found, Has, Provider, ProviderSet, Providers, Read,
    Reconcile,
};
pub use resource::{
    Attrs, Captured, Declaration, Declare, Handle, Hooks, LocalBoxFuture, Meta, NoBinding,
    PlanHook, Resource, ResourceExt, RuntimeHook, StackInfo,
};
pub use scope::{Phase, Scope, binding_key};
pub use secret::{SecretSource, lookup as lookup_secret};
pub use stack::{App, Deployment, FUNCTION_ENV, Options, STAGE_ENV, Stack};
pub use state::{Generation, LocalState, MemoryState, ResourceState, StateStore, Status};

pub use spelter_macros::{Bindings, attrs, resource};

#[doc(hidden)]
pub use serde;
#[doc(hidden)]
pub use serde_json;

/// What a spelter program usually needs in scope.
pub mod prelude {
    pub use crate::{
        Bindings, Declare, Handle, Input, Output, Resource, ResourceExt, Result, ResultExt, Scope,
        Secret, Stack, StackInfo, bail, declare, interpolate, outputs, secret,
    };
}
