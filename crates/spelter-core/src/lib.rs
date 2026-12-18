//! What every spelter crate shares.
//!
//! - The [`Document`]: what a program declares, as data. A program in any
//!   language produces one, and it is all the engine is given besides a way
//!   to call the program back.
//! - [`Tree`]: JSON with leaves of another kind in it. An [`Expr`] is a
//!   tree whose leaves are filled in later; [`Data`] is a tree whose leaves
//!   are secrets.
//! - [`Error`], with a kind the engine can act on.
//! - The contracts around the engine: what it asks of a [`Provider`], of a
//!   [`Program`] and of a [`StateStore`], and the [`Row`] it keeps per
//!   resource. The engine itself is another crate, so a program built to
//!   run as a function knows the contracts without carrying the engine.
//!
//! Programs use these through the `spelter` crate.

mod build;
mod data;
mod document;
mod error;
mod expr;
mod key;
mod naming;
mod provider;
mod seal;
pub mod shown;
mod state;
mod tree;

pub use build::{cargo_environment, cargo_output_directory, tool_environment};
pub use data::{Data, Hidden, SECRET_MARKER};
pub use document::{
    ACTION, Document, FORMAT, Given, Inputs, OnRemoval, ProviderConfig, Resource,
    check_binding_paths, invalid_id,
};
pub use error::{Error, ErrorKind, Result, ResultExt};
pub use expr::{Call, Expr, External, Hole, Ref, SecretRef, SecretUse, Source};
pub use key::{DataKey, KeySource, WrappedKey};
pub use naming::{NameOptions, physical_name};
pub use provider::{
    Apply, BoxFuture, Contents, Delete, DeleteReason, Description, Difference, Effect, Holder,
    Identity, Inside, Inspection, LogLine, LogQuery, LogStream, Observation, Observe, Observed,
    PlanRequest, Planned, Prior, Program, Provider, Unseen, Upgrade,
};
pub use seal::{Opaque, Partial, Seal, Sealed, Veil};
pub use state::{
    ArchiveFormat, Attempt, Generation, InputLink, LocalState, Lock, MemoryState, Recorded,
    Retired, Row, StateArchive, StateStore, StateWriter, Status, Step, Transition, step,
};
pub use tree::{Marked, Tree, Written, from_tree};
