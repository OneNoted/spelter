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
    Amendment, ApproveAll, ApprovePlanned, Approver, Deployment, Engine, Event, More, Options,
    Reporter, Silent, wording,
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
    Apply, AsRecorded, ByHand, Contents, Delete, Difference, Effect, Evidence, Generation,
    Identity, Inside, LocalState, Lock, Mark, Marks, MemoryState, NameOptions, Observe, Observed,
    Opaque, Partial, PlanRequest, Planned, Prior, Program, Provider, Retired, Row, Seal, Sealed,
    StateStore, StateWriter, Status, Step, Transition, Unseen, Veil, physical_name, step,
};

std::thread_local! {
    static PASS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

static NEXT_PASS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn pass_id() -> Option<u64> {
    let id = PASS.with(std::cell::Cell::get);
    (id != 0).then_some(id)
}

pub(crate) async fn with_pass<F: Future>(id: u64, future: F) -> F::Output {
    struct Reset(u64);
    impl Drop for Reset {
        fn drop(&mut self) {
            PASS.with(|p| p.set(self.0));
        }
    }
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        let _reset = Reset(PASS.with(|p| p.replace(id)));
        future.as_mut().poll(cx)
    })
    .await
}

pub(crate) fn in_pass<F: Future>(future: F) -> impl Future<Output = F::Output> {
    with_pass(
        NEXT_PASS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        future,
    )
}
