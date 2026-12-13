//! The spelter engine.
//!
//! It is given a stack [`Document`](spelter_core::Document), the
//! [`Providers`] of the resource types the document uses, a [`StateStore`]
//! and a way to call the [`Program`] back. It says what a deploy will do
//! ([`Engine::plan`]) and does it ([`Engine::deploy`]).
//!
//! The engine knows nothing about Rust types, clouds or capabilities.
//! Everything it is told is data, so the same engine serves a program in
//! any language.
//!
//! What it promises:
//!
//! - **A plan is what the deploy does.** A value that only exists after the
//!   deploy is shown as such, and a resource that depends on one is planned
//!   as "may update". If such a resource turns out to need more than the
//!   plan showed, the deploy stops before it and asks.
//! - **A deploy can die anywhere.** Every step of a resource's lifecycle is
//!   saved before it is taken ([`Transition`]), and the next deploy finishes
//!   from that record.
//! - **Deleting never needs what a crash can lose.** A provider finds a
//!   resource from its identity and props.
//! - **Secret inputs are fingerprinted.** Generated secrets require encrypted storage.
//! - **One deploy per stage at a time**, and a bound on concurrent calls.

mod drift;
mod encrypted;
mod engine;
mod graph;
mod imports;
mod plan;
mod provider;
mod rename;
mod resolve;
mod runtime;
mod seal;

pub use drift::{Drift, DriftReport};
pub use engine::{
    Amendment, ApproveAll, ApprovePlanned, Approver, Deployment, Engine, Event, Options, Reporter,
    Silent, wording,
};
pub use plan::{Action, Change, GrantChange, GrantKind, Paint, Plan, PropChange};
pub use provider::{NoProgram, Providers};
pub use runtime::Runtime;
pub use seal::{SECRET, UNKNOWN};
pub use spelter_core::{
    Apply, Delete, Difference, Effect, Generation, Identity, LocalState, Lock, MemoryState,
    NameOptions, Observe, Observed, Opaque, Partial, PlanRequest, Planned, Prior, Program,
    Provider, Retired, Row, Seal, Sealed, StateStore, Status, Step, Transition, physical_name,
    step,
};
