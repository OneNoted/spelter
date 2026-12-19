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

std::thread_local! {
    static PASS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

static NEXT_PASS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn pass_id() -> Option<u64> {
    let id = PASS.with(std::cell::Cell::get);
    (id != 0).then_some(id)
}

pub(crate) fn with_pass<F: Future>(id: u64, future: F) -> impl Future<Output = F::Output> {
    struct Scoped<F>(u64, std::pin::Pin<Box<F>>);
    struct Reset(u64);
    impl Drop for Reset {
        fn drop(&mut self) {
            PASS.with(|p| p.set(self.0));
        }
    }
    impl<F: Future> Future for Scoped<F> {
        type Output = F::Output;
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            let _reset = Reset(PASS.with(|p| p.replace(self.0)));
            self.1.as_mut().poll(cx)
        }
    }
    Scoped(id, Box::pin(future))
}

pub(crate) fn in_pass<F: Future>(future: F) -> impl Future<Output = F::Output> {
    with_pass(
        NEXT_PASS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        future,
    )
}
