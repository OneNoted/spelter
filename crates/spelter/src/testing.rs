//! A provider conformance test run by an ordinary Cargo integration test.
//! Fixtures must use an isolated service. The suite deliberately edits and
//! deletes objects and injects lost replies at the state boundary.

use crate::{
    Action, App, Drift, Error, MemoryState, Options, Resource, ResourceExt, Result, Row, Secret,
    SecretSource, Stack, StateStore, Status,
};
use spelter_core::{BoxFuture, Lock, Sealed};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Three declarations of the same logical resource. The update must preserve
/// its physical address. The replacement must select another address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Revision {
    Initial,
    Updated,
    Replaced,
}

/// Use this synthetic value in a secret property when the resource has one.
/// The suite checks that neither a review nor a state snapshot contains it.
pub const SECRET_CANARY: &str = "spelter-conformance-synthetic-value";

/// A named, deterministic credential for a provider's test resource.
/// Use `.token(Canary)` and check for [SECRET_CANARY] at the service.
pub struct Canary;

#[diagnostic::do_not_recommend]
impl SecretSource for Canary {
    const NAME: &'static str = "SPELTER_FIXTURE_CANARY";

    fn read() -> Result<Secret<String>> {
        Ok(Secret::new(SECRET_CANARY.to_owned()))
    }
}

/// All methods operate on the same disposable service. The implementation
/// checks the live service independently of the attributes the provider returns.
pub trait ProviderFixture: Clone + 'static {
    type Resource: Resource;
    fn provider(&self) -> <Self::Resource as Resource>::Provider;
    fn resource(&self, revision: Revision) -> Self::Resource;
    /// Optionally declare downstream resources that consume predicted public
    /// outputs. [check_approvals] verifies their inputs on create, update and
    /// replacement, then destroys the whole graph. Use the same provider.
    fn consumer(
        &self,
        _cx: &crate::Scope,
        _resource: &crate::Handle<Self::Resource>,
    ) -> Result<()> {
        Ok(())
    }
    /// Assert the complete set of objects and their values, including old names.
    fn check(&self, expected: Option<Revision>) -> impl Future<Output = Result<()>>;
    /// Make a change that should be visible in the observed attributes.
    fn drift(&self) -> impl Future<Output = Result<()>>;
    /// Remove the managed object directly, without invoking provider code.
    fn remove(&self, revision: Revision) -> impl Future<Output = Result<()>>;
    /// Whether the program fixes the name of this revision by hand, rather
    /// than leaving it to the provider to generate. False by default.
    ///
    /// A provider whose objects carry no owner knows its own after a
    /// create whose acknowledgement was lost only by a name it generated
    /// for the instance; under a name fixed by hand it cannot tell its
    /// object from someone else's. For a revision named by hand the suite
    /// accepts a restarted deploy that is refused, when the refusal names
    /// `--adopt` and adopting then recovers. Every other revision must
    /// recover without adoption. The suite checks that a revision said to
    /// be named by hand has an address that does not depend on the
    /// instance the engine chooses.
    fn named_by_hand(&self, _revision: Revision) -> bool {
        false
    }
    /// Create an object the stack does not own at the address of the
    /// initial revision. The suite does so, and checks that the plan
    /// refuses it, unless that address depends on the instance the engine
    /// chooses, which nothing outside the engine can know.
    fn create_foreign(&self) -> impl Future<Output = Result<()>> {
        async {
            Err(Error::invalid(
                "the initial revision's address does not depend on the instance, so the suite needs create_foreign to place an object the stack does not own there",
            ))
        }
    }
    /// Confirm the foreign object is unchanged and remove it.
    fn check_foreign_and_remove(&self) -> impl Future<Output = Result<()>> {
        async {
            Err(Error::invalid(
                "implement check_foreign_and_remove beside create_foreign",
            ))
        }
    }
    /// Another declaration of the resource, with a name fixed by hand, at
    /// whose address [`create_foreign_target`](Self::create_foreign_target)
    /// places an object the stack does not own. The suite checks that the
    /// plan refuses it, as well as one at the initial address. `None` by
    /// default.
    fn foreign_target(&self) -> Option<Self::Resource> {
        None
    }
    /// Create an object the stack does not own at the address of
    /// [`foreign_target`](Self::foreign_target).
    fn create_foreign_target(&self) -> impl Future<Output = Result<()>> {
        async {
            Err(Error::invalid(
                "implement create_foreign_target beside foreign_target",
            ))
        }
    }
    /// Confirm the object at the foreign target is unchanged and remove it.
    fn check_foreign_target_and_remove(&self) -> impl Future<Output = Result<()>> {
        async {
            Err(Error::invalid(
                "implement check_foreign_target_and_remove beside foreign_target",
            ))
        }
    }
}

fn test_stack() -> Stack {
    Stack::new("conformance").state_key(Secret::new([42; 32]))
}

fn public(value: impl serde::Serialize) -> Result<()> {
    if serde_json::to_string(&value)?.contains(SECRET_CANARY) {
        return Err(Error::invalid(
            "the secret canary appeared in the plan or state",
        ));
    }
    Ok(())
}

/// Exercise planning, ownership, lost acknowledgements, drift, replacement,
/// protection and idempotent cleanup through the production engine.
pub async fn check_provider<F: ProviderFixture>(fixture: F) -> Result<()> {
    use Revision::*;
    let state = Interrupt::default();
    let options = Options::stage("test");
    let app = |revision, protected| {
        let f = fixture.clone();
        test_stack()
            .provide(f.provider())
            .state(state.clone())
            .program(move |cx| {
                cx.add(f.resource(revision).protect_if(protected));
                async { Ok(()) }
            })
    };
    let id = fixture.resource(Initial).id().to_owned();
    fixture.check(None).await?;
    for revision in [Initial, Updated, Replaced] {
        if fixture.named_by_hand(revision) && depends_on_instance(&fixture, revision).await? {
            return Err(Error::invalid(format!(
                "the fixture says the {revision:?} revision is named by hand, but its address depends on the instance the engine chooses"
            )));
        }
    }
    // An object the stack does not own, at the initial address whenever
    // anything outside the engine can know it, and at the fixture's
    // foreign target too.
    let refused = |rejected: Result<crate::Plan>| {
        let error = rejected
            .err()
            .ok_or_else(|| Error::invalid("the plan would take over an unowned object"))?;
        if !error.to_string().contains("adopt") {
            return Err(error.context("expected an ownership conflict"));
        }
        Ok(())
    };
    if !depends_on_instance(&fixture, Initial).await? {
        fixture.create_foreign().await?;
        let rejected = app(Initial, false).plan(&options).await;
        fixture.check_foreign_and_remove().await?;
        refused(rejected)?;
    }
    if fixture.foreign_target().is_some() {
        let f = fixture.clone();
        let foreign = test_stack()
            .provide(f.provider())
            .state(state.clone())
            .program(move |cx| {
                if let Some(target) = f.foreign_target() {
                    cx.add(target);
                }
                async { Ok(()) }
            });
        fixture.create_foreign_target().await?;
        let rejected = foreign.plan(&options).await;
        fixture.check_foreign_target_and_remove().await?;
        refused(rejected)?;
    }
    fixture.check(None).await?;
    async fn review(app: &App, options: &Options, id: &str, action: Action) -> Result<()> {
        let plan = app.plan(options).await?;
        public(&plan)?;
        let actual = plan.change(id).map(|c| c.action);
        if actual != Some(action) {
            return Err(Error::invalid(format!(
                "expected {action:?} for {id}, got {actual:?}"
            )));
        }
        Ok(())
    }
    let mut previous = None;
    for (revision, action) in [
        (Initial, Action::Create),
        (Updated, Action::Update),
        (Replaced, Action::Replace),
    ] {
        let candidate = app(revision, false);
        review(&candidate, &options, &id, action).await?;
        // Planning may read the service, but must leave it untouched.
        fixture.check(previous).await?;
        state.arm();
        let interrupted = candidate.deploy(&options).await;
        state.assert_interrupted(interrupted)?;
        public(candidate.export_state(&options).await?)?;
        // Simulate process restart. The only continuity is the backend and
        // the service itself, never a cached resource handle.
        let restarted = app(revision, false);
        let by_hand = action != Action::Update && fixture.named_by_hand(revision);
        recover(&restarted, &options, by_hand).await?;
        fixture.check(Some(revision)).await?;
        public(restarted.export_state(&options).await?)?;
        review(&restarted, &options, &id, Action::Noop).await?;
        restarted.deploy(&options).await?;
        fixture.check(Some(revision)).await?;
        if restarted.drift(&options).await?.resources.get(&id) != Some(&Drift::Unchanged) {
            return Err(Error::invalid("the deployed resource immediately drifted"));
        }
        previous = Some(revision);
    }
    let final_app = app(Replaced, false);
    fixture.drift().await?;
    if final_app.drift(&options).await?.resources.get(&id) != Some(&Drift::Changed) {
        return Err(Error::invalid("an out-of-band edit was not detected"));
    }
    let has_secret = final_app.resources(&options).await?.iter().any(|r| {
        let mut secret = false;
        r.current()
            .inputs()
            .to_tree()
            .leaves(&mut |_| secret = true);
        secret
    });
    if has_secret {
        if final_app.repair(&options).await.is_ok() {
            return Err(Error::invalid(
                "drift repair should require re-supplying secrets",
            ));
        }
        let mut opts = options.clone();
        opts.force = true;
        final_app.deploy(&opts).await?;
    } else {
        final_app.repair(&options).await?;
    }
    fixture.check(Some(Replaced)).await?;
    app(Replaced, true).deploy(&options).await?;
    if final_app.destroy(&options).await.is_ok() {
        return Err(Error::invalid("protection did not prevent deletion"));
    }
    fixture.check(Some(Replaced)).await?;
    final_app.deploy(&options).await?;

    fixture.remove(Replaced).await?;
    fixture.check(None).await?;
    if final_app.drift(&options).await?.resources.get(&id) != Some(&Drift::Missing) {
        return Err(Error::invalid("a missing object was not detected"));
    }
    let mut refresh = options.clone();
    refresh.force = true;
    if crate::Provider::<F::Resource>::recreate_missing(&fixture.provider()) {
        review(&final_app, &refresh, &id, Action::Create).await?;
        fixture.check(None).await?;
        state.arm();
        state.assert_interrupted(final_app.deploy(&refresh).await)?;
        // A new server identity must survive a lost create acknowledgement.
        recover(
            &app(Replaced, false),
            &refresh,
            fixture.named_by_hand(Replaced),
        )
        .await?;
        fixture.check(Some(Replaced)).await?;
        review(&final_app, &refresh, &id, Action::Noop).await?;
    } else {
        if final_app.plan(&options).await.is_ok() || final_app.deploy(&refresh).await.is_ok() {
            return Err(Error::invalid(
                "recreated a resource that requires recovery",
            ));
        }
        fixture.check(None).await?;
    }
    state.arm();
    state.assert_interrupted(final_app.destroy(&options).await)?;
    fixture.check(None).await?;
    app(Replaced, false).destroy(&options).await?;
    final_app.destroy(&options).await?;
    fixture.check(None).await?;
    if !final_app.resources(&options).await?.is_empty() {
        return Err(Error::invalid("destroy left state behind"));
    }
    Ok(())
}

/// Whether the address of a revision depends on the instance the engine
/// chooses: two plans from empty state, each with an instance of its own,
/// target different addresses. A provider that reports no address beside
/// the instance does not show that it does, and is held to the checks of
/// one whose address anyone can know.
async fn depends_on_instance<F: ProviderFixture>(fixture: &F, revision: Revision) -> Result<bool> {
    let mut targets = Vec::new();
    for _ in 0..2 {
        let f = fixture.clone();
        let plan = test_stack()
            .provide(f.provider())
            .state(MemoryState::new())
            .program(move |cx| {
                cx.add(f.resource(revision));
                async { Ok(()) }
            })
            .plan(&Options::stage("test"))
            .await?;
        let id = fixture.resource(revision).id().to_owned();
        let change = plan
            .change(&id)
            .ok_or_else(|| Error::invalid(format!("the plan has no change for {id}")))?;
        let Some(target) = change.target.clone() else {
            return Ok(false);
        };
        targets.push(target);
    }
    Ok(targets[0] != targets[1])
}

/// Deploy again after a create whose acknowledgement was lost. It must
/// recover without adoption, unless the revision is named by hand: then a
/// refusal is accepted when it names `--adopt`, and adopting must recover.
async fn recover(app: &App, options: &Options, by_hand: bool) -> Result<()> {
    let refused = match app.deploy(options).await {
        Ok(_) => return Ok(()),
        Err(error) if by_hand => error,
        Err(error) => {
            return Err(error.context(
                "a create whose acknowledgement was lost must recover without adoption under a name the provider generates",
            ));
        }
    };
    recover_by_adoption(app, options, refused).await
}

/// A create whose acknowledgement was lost, under a name the provider
/// cannot recognise as its own: the deploy was refused and must name
/// `--adopt`, and adopting must recover it.
async fn recover_by_adoption(app: &App, options: &Options, refused: Error) -> Result<()> {
    if !refused.to_string().contains("--adopt") {
        return Err(refused.context("expected the refusal to name --adopt"));
    }
    let mut adopt = options.clone();
    adopt.adopt = true;
    app.deploy(&adopt).await?;
    Ok(())
}

/// Test providers that support saved approvals. Run on an empty fixture,
/// for example after [check_provider]. Supply [Canary] for any credentials.
/// Every plan must pin a physical target and report its runtime permissions.
pub async fn check_approvals<F: ProviderFixture>(fixture: F) -> Result<()> {
    use Revision::*;

    let state = Interrupt::default();
    let options = Options::stage("test");
    let program = |revision: Option<Revision>, with_consumer| {
        let client = fixture.clone();
        test_stack()
            .provide(client.provider())
            .provide_secret::<Canary>()
            .state(state.clone())
            .program(move |cx| {
                let client = client.clone();
                async move {
                    if let Some(revision) = revision {
                        let handle = cx.add(client.resource(revision));
                        if with_consumer {
                            client.consumer(&cx, &handle)?;
                        }
                    }
                    Ok(())
                }
            })
    };
    let app = |revision| program(revision, false);

    let mut previous = None;
    for (revision, expected) in [
        (Some(Initial), Action::Create),
        (Some(Updated), Action::Update),
        (Some(Replaced), Action::Replace),
        (None, Action::Delete),
    ] {
        fixture.check(previous).await?;
        let (plan, saved) = app(revision).save_plan(&options).await?;
        if plan.changes.len() != 1 || plan.changes[0].action != expected {
            return Err(Error::invalid(format!("expected a reviewed {expected:?}")));
        }
        let digest = saved.digest();
        public(&saved)?;
        let policy = saved.permissions()?;
        public(&policy)?;
        let file = crate::SavedPlan::read(serde_json::to_value(&saved)?)?;
        file.permissions()?.check(&policy)?;
        fixture.check(previous).await?;

        // The applying host has no declaration. Recover the exact same
        // approved file after losing a confirmation, then check replay.
        state.arm();
        state.assert_interrupted(app(None).apply_saved(&file, digest, false).await)?;
        public(app(None).export_state(&options).await?)?;
        if let Some(revision) = revision
            && expected != Action::Update
            && fixture.named_by_hand(revision)
            && let Err(refused) = app(None).apply_saved(&file, digest, false).await
        {
            // Under a name fixed by hand, the approval need not cover
            // adoption: a refused replay must name --adopt, and an adopting
            // deploy, reviewed anew, must recover.
            recover_by_adoption(&app(Some(revision)), &options, refused).await?;
            fixture.check(Some(revision)).await?;
            previous = Some(revision);
            continue;
        }
        for retry in [false, true] {
            let host = app(None);
            let (_, receipt) = host.apply_saved(&file, digest, false).await?;
            file.verify_receipt(&receipt)?;
            if retry && !receipt.effects.is_empty() {
                return Err(Error::invalid("a completed approval performed more work"));
            }
            public(&receipt)?;
            public(host.export_state(&options).await?)?;
            fixture.check(revision).await?;
        }
        previous = revision;
    }

    // Exercise a real downstream write. A test of only the producing
    // resource cannot detect an incorrect forecast. The engine checks
    // the consumer's resolved inputs before dispatching its provider.
    let id = fixture.resource(Initial).id().to_owned();
    let graph = program(Some(Initial), true).graph(&options).await?;
    if graph.nodes.len() > 1 {
        if !graph
            .edges
            .iter()
            .any(|e| e.to == id && !e.inputs.is_empty())
        {
            return Err(Error::invalid(
                "the conformance consumer needs an output of the tested resource",
            ));
        }
        let host = app(None);
        let exercise = async {
            for revision in [Initial, Updated, Replaced] {
                let linked = program(Some(revision), true);
                let (_, saved) = linked.save_plan(&options).await?;
                public(&saved)?;
                let policy = saved.permissions()?;
                policy.check(&policy)?;
                let (_, receipt) = host.apply_saved(&saved, saved.digest(), false).await?;
                saved.verify_receipt(&receipt)?;
                if !linked.plan(&options).await?.is_noop() {
                    return Err(Error::invalid("the conformance consumer did not converge"));
                }
            }
            Ok(())
        }
        .await;
        // A bad forecast may fail after the producer was created.
        host.destroy(&options).await?;
        fixture.check(None).await?;
        exercise.map_err(|e: Error| e.context("checking forecasts with a downstream consumer"))?;
    }
    Ok(())
}

// Fail between an external effect and its confirmation. These failures have
// different consequences from returning an error before a provider writes.
#[derive(Clone, Default)]
struct Interrupt {
    inner: MemoryState,
    armed: Arc<AtomicBool>,
}

const LOST: &str = "test interrupted before confirmation";
impl Interrupt {
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }
    fn interrupt(&self) -> Result<()> {
        if self.armed.swap(false, Ordering::SeqCst) {
            Err(Error::msg(LOST))
        } else {
            Ok(())
        }
    }
    fn assert_interrupted<T>(&self, result: Result<T>) -> Result<()> {
        match result {
            Err(error)
                if !self.armed.load(Ordering::SeqCst) && error.to_string().contains(LOST) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
            Ok(_) => Err(Error::invalid(
                "expected a confirmation after the provider write",
            )),
        }
    }
}

impl StateStore for Interrupt {
    fn wrapped_key<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<crate::WrappedKey>>> {
        self.inner.wrapped_key(stack, stage)
    }

    fn address(&self) -> Result<String> {
        self.inner.address()
    }

    fn lock<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Lock>> {
        Box::pin(async move {
            let inner = self.inner.lock(stack, stage).await?;
            Ok(Box::new(InterruptWriter {
                inner,
                store: self.clone(),
            }) as Lock)
        })
    }

    fn list<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Vec<Row>>> {
        self.inner.list(stack, stage)
    }

    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Sealed>>> {
        self.inner.outputs(stack, stage)
    }

    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        self.inner.stages(stack)
    }
}

struct InterruptWriter {
    inner: Lock,
    store: Interrupt,
}
impl spelter_core::StateWriter for InterruptWriter {
    fn put_key<'a>(&'a self, key: &'a crate::WrappedKey) -> BoxFuture<'a, Result<()>> {
        self.inner.put_key(key)
    }
    fn replace_stage<'a>(&'a self, archive: &'a crate::StateArchive) -> BoxFuture<'a, Result<()>> {
        self.inner.replace_stage(archive)
    }

    fn put<'a>(&'a self, row: &'a Row) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if row.status() == Status::Live {
                self.store.interrupt()?;
            }
            self.inner.put(row).await
        })
    }

    fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.store.interrupt()?;
            self.inner.remove(id).await
        })
    }

    fn put_outputs<'a>(&'a self, outputs: Option<&'a Sealed>) -> BoxFuture<'a, Result<()>> {
        self.inner.put_outputs(outputs)
    }
}
