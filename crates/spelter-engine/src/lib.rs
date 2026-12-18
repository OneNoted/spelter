//! The spelter engine.
//!
//! It is given a stack [`Document`](spelter_core::Document), the
//! [`Providers`] of the resource types the document uses, a [`StateStore`]
//! and a way to call the [`Program`] back. It says what a deploy will do
//! ([`Engine::plan`]) and does it ([`Engine::deploy`]).
//!
//! The engine works with typed data and provider interfaces. A native
//! declaration may supply callbacks. A [`SavedPlan`] requires a closed
//! document and pins the authorized operations. The checker verifies
//! records supplied by the trusted host and providers.
//!
//! ## Lifecycle guarantees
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

mod advice;
mod drift;
mod encrypted;
mod engine;
mod graph;
mod imports;
mod inspection;
mod keys;
pub use keys::LocalKey;
mod logs;
pub use logs::LogEntry;
mod plan;
mod protection;
mod provider;
mod rename;
mod resolve;
mod runtime;
mod seal;
mod selection;

pub use advice::{Advice, Deletion};
pub use drift::{Drift, DriftReport};
pub use engine::approval::{AuthorizedEffect, Receipt, SavedPlan};
pub use engine::{
    Amendment, ApproveAll, ApprovePlanned, Approver, Deployment, Engine, Event, Options, Reporter,
    Silent, wording,
};
pub use inspection::{
    AccessChange, AccessReport, Explanation, Graph, GraphEdge, GraphNode, ImportUse, Permission,
    Permissions, PolicyVerdict, PolicyViolation, SourceLocation, Sources,
};
pub use plan::{
    Action, Change, Disposition, Gone, GrantChange, GrantKind, Line, Paint, Plan, PropChange,
    Removal, Stop,
};
pub use provider::{NoProgram, Providers};
pub use runtime::Runtime;
pub use seal::{SECRET, UNKNOWN};
pub use selection::Selection;
pub use spelter_core::{
    Apply, Contents, Delete, Difference, Effect, Generation, Holder, Identity, Inside, LocalState,
    Lock, MemoryState, NameOptions, Observe, Observed, Opaque, Partial, PlanRequest, Planned,
    Prior, Program, Provider, Retired, Row, Seal, Sealed, StateStore, StateWriter, Status, Step,
    Transition, Unseen, Veil, physical_name, step,
};
