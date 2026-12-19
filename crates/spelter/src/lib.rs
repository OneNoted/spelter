//! Declare and deploy infrastructure from a Rust application.
//!
//! Return an [`App`] from `main`. A [`Stack`] gives your program
//! a [`Scope`] with the selected stage, available providers and the
//! resources you declare. For example, a frontend can use the domain
//! exported by a separate networking stack.
//!
//! ```no_run
//! use spelter::prelude::*;
//!
//! fn main() -> App {
//!     Stack::new("frontend").program(|cx| async move {
//!         let network = StackRef::new("network", cx.stage());
//!         let domain = network.output::<String>("domain");
//!         Ok(outputs! { url: interpolate!("https://{}", domain) })
//!     })
//! }
//! ```
//!
//! Run `cargo run -- graph` to inspect the declaration. `cargo run -- plan`
//! resolves the domain from the other stack's stored outputs. Use a binary
//! named `spelter` or select an existing one under `[package.metadata.spelter]`
//! to run these commands with `cargo spelter`.
//!
//! ## Resources and runtime clients
//!
//! - Add a [`Resource`] with [`Scope::add`](Scope::add). A
//!   [`Provider`] implements its lifecycle. Use [`testing`]
//!   to exercise a provider against an independent fixture.
//! - A handle exposes typed [`Output`]s. Passing one to another resource
//!   records a dependency and orders the two.
//! - Derive [`Bindings`](derive@Bindings) on a handler's dependencies.
//!   The same fields describe access at deployment and contain working
//!   clients at runtime.
//! - Use [`secret!`] to name a credential and [`Secret`] to mark its value.
//!   The engine fingerprints supplied inputs and encrypts generated private
//!   attributes with the configured [state key](Stack::state_key).
//! - Declare plain settings with [`vars!`] and read them through [`Var`];
//!   read a declared secret through [`SecretValue`]. Every host delivers
//!   both to the struct a handler is given.
//!
//! ## Authorizing a deployment
//!
//! Native Rust declarations and providers are trusted code. A [`Document`]
//! can initially contain references to callbacks in the authoring process.
//! [`App::save_plan`] closes the document and records the intended effects.
//! Inspect its [`Graph`] and [`Permissions`] before approving the digest.
//! [`App::apply_saved`] checks the approved work against live observations
//! without evaluating the declaration again.

// A program built to run as a function builds its declarations and never
// reads them: it only looks for the function it is.
#![cfg_attr(spelter_function, allow(dead_code))]

extern crate self as spelter;

#[cfg(not(spelter_function))]
mod advice;
mod binding;
#[cfg(not(spelter_function))]
mod cli;
#[cfg(not(spelter_function))]
mod workspace;
#[cfg(not(spelter_function))]
pub use workspace::{Build, CargoWorkspace, RUNTIME_FLAGS, SourceChanges};
#[cfg(not(spelter_function))]
mod collect;
mod command;
#[cfg(not(spelter_function))]
mod contributions;
#[cfg(not(spelter_function))]
pub use contributions::{
    AuthIdentity, AuthLogin, AuthProfiles, AuthProvider, BuildService, Contribution, Dev,
    DevService, DevTarget, ProviderBuild, ProviderCommand, StateBackend, login_environment,
    profile, profile_for,
};
#[doc(hidden)]
pub mod key;
mod macros;
mod provider;
mod reference;
#[cfg(not(spelter_function))]
mod registry;
mod resource;
mod scope;
mod secret;
mod settle;
mod stack;
#[cfg(not(spelter_function))]
pub mod testing;
mod value;
mod values;

#[doc(hidden)]
pub use binding::{__contract_bytes, BindingFields};
pub use binding::{
    BindingContract, Bindings, Connected, Connector, Given, Grant, Group, Host, Keeps, StaticGrant,
    Wired, Wiring, allowed, connect,
};
pub use command::{Artifact, Command};
pub use provider::{
    Apply, Changes, Delete, Forecast, Found, Observe, Planning, Prior, Provider, PublicAttrs,
};
pub use reference::StackRef;
pub use resource::{
    Attrs, Declaration, Declare, Handle, RemovalPolicy, Resource, ResourceExt, Run, Settled,
    StackInfo, Unsettled,
};
pub use scope::{Phase, Scope};
pub use secret::{SecretSource, lookup as lookup_secret};
pub use spelter_core::{
    BoxFuture, DataKey, KeySource, WrappedKey, cargo_environment, cargo_output_directory,
    tool_environment,
};
#[cfg(not(spelter_function))]
pub use spelter_engine::pass_id;
pub use stack::{App, FUNCTION_ENV, Options, STAGE_ENV, Stack};
pub use value::{__Interpolate, Computation, Input, Output, Outputs, Secret, Value};
#[doc(hidden)]
pub use values::__VarValue;
pub use values::{SecretValue, Var, Variable, host_name};

pub use spelter_core::{
    Contents, Data, DeleteReason, Description, Document, Error, ErrorKind, External, Hidden,
    Holder, Identity, Inside, Inspection, LocalState, LogLine, LogQuery, LogStream, MemoryState,
    NameOptions, Observation, OnRemoval, ProviderConfig, Result, ResultExt, Row, SecretUse,
    Source as ImportSource, StateArchive, StateStore, StateWriter, Status, Step, Unseen, Upgrade,
    bail, physical_name,
};

// What only a deploy needs. A program built to run as a function is
// compiled without the engine, the command line and everything below.
#[cfg(not(spelter_function))]
pub use cli::DEPLOYER;
#[cfg(not(spelter_function))]
#[doc(hidden)]
pub use inventory as __inventory;
#[cfg(not(spelter_function))]
#[doc(hidden)]
pub use registry::Registration;
#[cfg(not(spelter_function))]
pub use registry::{Listed, Manages, Registry, listed};
#[cfg(not(spelter_function))]
pub use spelter_engine::{
    AccessChange, AccessReport, Action, Advice, Amendment, ApproveAll, ApprovePlanned, Approver,
    AuthorizedEffect, Change, Disposition, Drift, DriftReport, Event, Explanation, Gone,
    GrantChange, GrantKind, Graph, GraphEdge, GraphNode, ImportUse, Line, LocalKey, LogEntry,
    Permission, Permissions, Plan, PolicyVerdict, PolicyViolation, PropChange, Receipt, Removal,
    Reporter, SavedPlan, Silent, SourceLocation, Sources,
};
#[cfg(not(spelter_function))]
pub use stack::{Deployment, TestStack};

#[doc(hidden)]
pub use spelter_macros::__declaration_key;
pub use spelter_macros::{Bindings, attrs, resource};

/// Wait for Ctrl-C or, on Unix, the termination request sent by a container
/// runtime. A local development session can propagate signal setup failures
/// and still run its cleanup before returning. WebAssembly has no signals.
#[cfg(not(target_family = "wasm"))]
pub async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = term.recv() => (),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[doc(hidden)]
pub use futures;
#[doc(hidden)]
pub use serde;
#[doc(hidden)]
pub use serde_json;

/// What a spelter program usually needs in scope.
pub mod prelude {
    pub use crate::{
        App, Bindings, Connected, Connector, Declare, Handle, Input, Output, Outputs,
        RemovalPolicy, Resource, ResourceExt, Result, ResultExt, Scope, Secret, SecretValue, Stack,
        StackInfo, StackRef, Var, bail, declare, interpolate, outputs, secret, vars,
    };
}
