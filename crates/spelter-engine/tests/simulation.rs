//! The engine under random documents and a process that dies at every
//! possible point.
//!
//! A deploy has durable effects: calls that change the cloud and writes to
//! state. The process can die between any two of them. This test generates
//! random stacks and random edits to them, and for every edit kills the
//! deploy after each number of effects in turn. After each death it deploys
//! again, as a person would, and separately puts the old document back and
//! deploys that. It checks what must always hold:
//!
//! - the next deploy succeeds;
//! - the cloud holds exactly what the document declares: nothing missing,
//!   nothing left over, every reference pointing at the live object;
//! - state records exactly that, with nothing half-finished;
//! - planning again finds nothing to do;
//! - at no moment was an object deleted while another still pointed at it.
//!
//! Without a crash it also checks that the plan was a promise: the deploy
//! did to each resource what the plan said, or, where the plan said
//! "may update", that or nothing.
//!
//! Names can come from the engine, the cloud or user input. The providers
//! can forecast exactly, give no forecast or get the forecast wrong. Each
//! naming scheme is also tested with stalls and lost replies.
//!
//! A failure prints the seed, the step and the crash point. Run one case
//! again with `SIM_SEED=<seed> cargo test -p spelter-engine --test simulation`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::executor::block_on;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use spelter_core::{Data, Document, Error, Result, SecretRef, Tree};
use spelter_engine::{
    Action, Amendment, Apply, Approver, Change, Delete, Deployment, Effect, Engine, Holder,
    Identity, Lock, Observe, Observed, Opaque, Options, Partial, Plan, PlanRequest, Planned,
    Program, Provider, Providers, Row, Runtime, Sealed, Silent, StateStore, Status,
};

#[path = "simulation/checkpoints.rs"]
mod checkpoints;
#[path = "simulation/features.rs"]
mod features;
#[path = "simulation/mixed.rs"]
mod mixed;
#[path = "simulation/protocol.rs"]
mod protocol;

const PASSWORD: &str = "generated-secret-78425";

/// How the pretend cloud names its objects.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Naming {
    /// By the name the engine's identity gives. It can be foreseen.
    Engine,
    /// The user selects a region. Rolling back selects the same name again,
    /// even if the engine has allocated a new instance in the meantime.
    Region,
    /// Replacements at the same address require the old object to leave first.
    Fixed,
    Service,
    /// By a key the cloud picks when the object is created. It cannot be
    /// foreseen, and the provider finds its objects by a tag.
    Cloud,
}

/// What the provider says while planning.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Forecast {
    /// Everything it can know.
    Exact,
    /// Nothing.
    Nothing,
    /// That an update never changes an attribute, which is false for size.
    Wrong,
}

#[derive(Clone, Copy, Debug)]
struct Shape {
    naming: Naming,
    forecast: Forecast,
    /// Every third provider call says it is not ready, and every fifth
    /// does its work and then fails as if the answer was lost.
    faults: bool,
    /// Some providers cannot have two generations side by side.
    delete_first: bool,
}

/// One object in the pretend cloud.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
struct Object {
    #[serde(default)]
    uid: u64,
    /// The resource it belongs to, and the instance: the tag it is found by.
    owner: String,
    instance: String,
    region: u64,
    size: u64,
    label: String,
    peer: Option<String>,
}

/// Everything durable: the cloud and the state store, plus the switch that
/// kills the process.
#[derive(Clone, Default, PartialEq)]
struct Durable {
    cloud: BTreeMap<String, Object>,
    /// Addresses of objects actually left behind by a retained Drop or
    /// Forget. A missing row alone is never evidence of a release.
    released: BTreeSet<String>,
    rows: BTreeMap<String, Row>,
    outputs: Option<Sealed>,
    envelope: Option<spelter_core::WrappedKey>,
    action: Option<Value>,
    /// Keys the cloud has handed out.
    keys: u64,
    /// Provider calls so far, which decides the faults.
    calls: u64,
}

fn names(row: &Row, instance: &str) -> bool {
    row.current().instance() == instance || row.retired().iter().any(|o| o.instance() == instance)
}

impl Durable {
    // Count even a lost object. Only an intentional release ends
    // our responsibility for what its label points to.
    fn pointing_at(&self, key: &str) -> Vec<String> {
        self.cloud
            .iter()
            .filter(|(other, object)| {
                other.as_str() != key && object.label == key && !self.released.contains(*other)
            })
            .map(|(other, _)| other.clone())
            .collect()
    }

    // A rollback can promote a retired generation. Only a tag that leaves
    // both positions through a retained cleanup releases an actual object.
    fn checkpoint(&mut self, id: &str, next: Option<&Row>) {
        let Some(row) = self.rows.get(id).filter(|row| row.retain()) else {
            return;
        };
        let leaving = match next {
            None if row.retired().is_empty() => row.current().instance(),
            Some(n)
                if n.current().instance() == row.current().instance()
                    && n.retired().len() + 1 == row.retired().len() =>
            {
                let Some(old) = row.retired().iter().find(|o| !names(n, o.instance())) else {
                    return;
                };
                old.instance()
            }
            _ => return,
        };
        for (address, obj) in &self.cloud {
            if obj.instance == leaving {
                self.released.insert(address.clone());
            }
        }
    }
}

#[derive(Default)]
struct World {
    owner: Option<String>,
    lose_at: Option<usize>,
    takeover: Option<Durable>,
    resume: Option<futures::future::Shared<futures::channel::oneshot::Receiver<()>>>,
    refused: bool,
    locks: usize,
    captured: usize,
    capture: Option<protocol::Capture>,
    permission: protocol::Permission,
    /// Provider effects at an address the stack had released.
    touched: BTreeSet<String>,
    trace: Vec<&'static str>,
    durable: Durable,
    /// Durable effects performed so far in this run.
    effects: usize,
    /// Die when about to perform the effect after this many.
    crash_after: Option<usize>,
    dead: bool,
    /// Moments where something a live object pointed at was deleted.
    violations: Vec<String>,
}

impl World {
    fn write(&mut self, token: &str) -> Result<()> {
        if self.owner.as_deref() != Some(token) {
            self.refused = true;
            return Err(Error::conflict("lost stage lock"));
        }
        Ok(())
    }

    fn alive(&self) -> Result<()> {
        if self.dead {
            return Err(Error::msg("the process is dead"));
        }
        Ok(())
    }

    /// Called just before every durable effect.
    fn effect(&mut self, kind: &'static str) -> Result<()> {
        self.alive()?;
        if self.crash_after == Some(self.effects) {
            self.dead = true;
            return Err(Error::msg("the process died"));
        }
        if self.lose_at == Some(self.effects) {
            // B takes the stage. A can finish an in-flight cloud call, but
            // cannot change the checkpoint B started from, even on drop.
            self.owner = None;
            self.takeover = Some(self.durable.clone());
        }
        self.trace.push(kind);
        self.effects += 1;
        Ok(())
    }
}

#[derive(Clone)]
struct Sim {
    lock_probe: bool,
    private: bool,
    version: u32,
    world: Arc<Mutex<World>>,
    shape: Shape,
}

/// What a faulty provider does with one call.
enum Fault {
    None,
    NotReady,
    LoseAnswer,
}

impl Sim {
    // Direct lock tests share capture with deploys. Count them separately.
    fn lock_probe(&self) -> Self {
        Self {
            lock_probe: true,
            ..self.clone()
        }
    }

    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    fn fault(&self, world: &mut World) -> Fault {
        if !self.shape.faults {
            return Fault::None;
        }
        world.durable.calls += 1;
        if world.durable.calls.is_multiple_of(3) {
            Fault::NotReady
        } else if world.durable.calls.is_multiple_of(5) {
            Fault::LoseAnswer
        } else {
            Fault::None
        }
    }

    /// The key of the object an identity stands for, if it exists.
    fn find(&self, world: &World, identity: &Identity<'_>, region: u64) -> Option<String> {
        match self.shape.naming {
            Naming::Engine => {
                let name = identity.physical_name();
                world.durable.cloud.contains_key(&name).then_some(name)
            }
            Naming::Fixed | Naming::Service => world
                .durable
                .cloud
                .contains_key(identity.id)
                .then(|| identity.id.into()),
            Naming::Region => {
                let name = regional_name(identity, region);
                world.durable.cloud.contains_key(&name).then_some(name)
            }
            Naming::Cloud => world
                .durable
                .cloud
                .iter()
                .find(|(_, object)| {
                    object.owner == identity.id && object.instance == identity.instance
                })
                .map(|(key, _)| key.clone()),
        }
    }
}

/// The one place the pretend cloud says who holds `object`, from what the
/// object itself carries: nobody Spelter knows of, the instance asking, or
/// another instance of the stack. Whether that other instance still
/// belongs to a resource, or the stack let the object go, is the engine's
/// to decide from its rows.
fn holder(object: &Object, identity: &Identity<'_>) -> Holder {
    if object.owner.is_empty() {
        Holder::Foreign
    } else if object.instance == identity.instance {
        Holder::Ours
    } else {
        Holder::Generation(object.instance.clone())
    }
}

fn attrs(name: &str, size: u64) -> Value {
    json!({ "name": name, "size": size })
}

fn unknown() -> Partial {
    Tree::Leaf(Opaque::Unknown)
}

fn number<L>(tree: Option<&Tree<L>>) -> Option<u64> {
    match tree {
        Some(Tree::Number(number)) => number.as_u64(),
        _ => None,
    }
}

fn regional_name(identity: &Identity<'_>, region: u64) -> String {
    format!("{}-{region}", identity.naming_id.unwrap_or(identity.id))
}

impl Provider for Sim {
    fn stable_identity(&self, id: Identity<'_>) -> Option<Value> {
        (self.shape.naming == Naming::Engine).then(|| json!({"name":id.physical_name()}))
    }

    fn generates_secrets(&self) -> bool {
        self.private
    }

    fn version(&self) -> u32 {
        self.version
    }

    fn upgrade(&self, record: spelter_core::Upgrade<'_>) -> Result<()> {
        if let Tree::Map(props) = record.props
            && let Some(size) = props.remove("oldSize")
        {
            props.insert("size".into(), size);
        }
        Ok(())
    }

    fn physical_key(&self, identity: Identity<'_>, props: &Sealed) -> Result<String> {
        Ok(match self.shape.naming {
            Naming::Engine => identity.physical_name(),
            Naming::Fixed | Naming::Service => identity.id.to_owned(),
            Naming::Region => regional_name(&identity, number(props.get("region")).unwrap()),
            _ => identity.instance.to_owned(),
        })
    }

    fn observe<'a>(&'a self, request: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        Box::pin(async move {
            let world = self.world();
            world.alive()?;
            let key = match (self.shape.naming, request.attrs) {
                (Naming::Service, Some(record)) => world
                    .durable
                    .cloud
                    .iter()
                    .find(|(_, obj)| Some(obj.uid) == record["uid"].as_u64())
                    .map(|(key, _)| key.clone()),
                _ => self.find(
                    &world,
                    &request.identity,
                    number(request.props.get("region")).unwrap(),
                ),
            };
            Ok(key.map(|key| {
                let object = &world.durable.cloud[&key];
                Observed {
                    attrs: {
                        let mut result = attrs(&key, object.size);
                        if self.shape.naming == Naming::Service {
                            result["uid"] = json!(object.uid);
                        }
                        if self.private {
                            result["password"] = json!("<secret>");
                        }
                        result
                    },
                    holder: holder(object, &request.identity),
                }
            }))
        })
    }

    fn plan<'a>(&'a self, request: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
        Box::pin(async move {
            self.world().alive()?;
            // Changing the region replaces the thing.
            let replaced = request
                .differences
                .iter()
                .any(|difference| difference.known && difference.path == "props.region");
            let effect = if replaced {
                Effect::Replace {
                    delete_first: self.shape.delete_first
                        || number(request.inputs.props.get("deleteFirst")) == Some(1),
                }
            } else {
                Effect::Update
            };
            let attrs = match (self.shape.forecast, request.prior) {
                (Forecast::Nothing, _) => unknown(),
                (Forecast::Wrong, Some(prior)) => Tree::from(prior.attrs.clone()),
                (_, prior) => {
                    let name = match (self.shape.naming, prior) {
                        (Naming::Engine, _) => Tree::from(request.identity.physical_name()),
                        (Naming::Fixed | Naming::Service, _) => Tree::from(request.identity.id),
                        (Naming::Region, _) => Tree::from(regional_name(
                            &request.identity,
                            number(request.inputs.props.get("region")).unwrap(),
                        )),
                        (Naming::Cloud, Some(prior)) => Tree::from(prior.attrs["name"].clone()),
                        (Naming::Cloud, None) => unknown(),
                    };
                    let size = match request.inputs.props.get("size") {
                        Some(Tree::Number(size)) => Tree::Number(size.clone()),
                        _ => unknown(),
                    };
                    Tree::Map(BTreeMap::from([
                        ("name".to_string(), name),
                        ("size".to_string(), size),
                    ]))
                }
            };
            Ok(Planned::new(effect, attrs))
        })
    }

    fn apply<'a>(&'a self, request: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            let mut world = self.world();
            world.alive()?;
            let fault = self.fault(&mut world);
            if matches!(fault, Fault::NotReady) {
                return Err(Error::not_ready("the pretend cloud is busy"));
            }
            let props = &request.inputs.props;
            let size = number(props.get("size").or_else(|| props.get("oldSize"))).unwrap_or(0);
            let mut desired = Object {
                uid: 0,
                owner: request.identity.id.to_string(),
                instance: request.identity.instance.to_string(),
                region: number(props.get("region")).unwrap_or(0),
                size,
                peer: request
                    .inputs
                    .given
                    .get("peer")
                    .and_then(|g| g.wiring.as_str())
                    .map(str::to_owned),
                label: props
                    .get("label")
                    .and_then(Tree::as_str)
                    .unwrap_or_default()
                    .to_string(),
            };
            world.effect("apply")?;
            let World {
                capture, durable, ..
            } = &mut *world;
            if let Some(c) = capture {
                c.call(durable, request.identity, desired.region, "apply");
            }
            let saved = world.durable.rows.get(request.identity.id);
            if !saved.is_some_and(|r| {
                matches!(r.status(), Status::Pending(_))
                    && r.current().instance() == request.identity.instance
            }) {
                world
                    .violations
                    .push("provider called without durable intent".into());
            } else if saved.unwrap().status() == Status::Pending(spelter_core::Step::Update)
                && request.prior.is_none()
            {
                world.violations.push("update without prior".into());
            }
            if self.private
                && request.prior.is_some()
                && request
                    .previous
                    .and_then(|data| data.get("password"))
                    .map(Tree::expose)
                    != Some(json!(PASSWORD))
            {
                world.violations.push("lost private attribute".into());
            }
            let key = match self.find(&world, &request.identity, desired.region) {
                Some(key) => {
                    if world.durable.released.remove(&key) {
                        world.touched.insert(key.clone());
                        if !request.adopting {
                            world
                                .violations
                                .push(format!("took {key} without adoption"));
                        }
                    }
                    if world.durable.cloud[&key].owner.is_empty() && !request.adopting {
                        return Err(Error::conflict("foreign object without adoption"));
                    }
                    desired.uid = world.durable.cloud[&key].uid;
                    if world.durable.cloud[&key] != desired {
                        world.durable.cloud.insert(key.clone(), desired);
                    }
                    key
                }
                None => {
                    let key = match self.shape.naming {
                        Naming::Engine => request.identity.physical_name(),
                        Naming::Fixed => request.identity.id.to_owned(),
                        Naming::Service => {
                            world.durable.keys += 1;
                            desired.uid = world.durable.keys;
                            request.identity.id.to_owned()
                        }
                        Naming::Region => regional_name(&request.identity, desired.region),
                        Naming::Cloud => {
                            world.durable.keys += 1;
                            format!("object-{}", world.durable.keys)
                        }
                    };
                    world.durable.cloud.insert(key.clone(), desired);
                    key
                }
            };
            if matches!(fault, Fault::LoseAnswer) {
                return Err(Error::msg("the answer was lost on the way back"));
            }
            let mut attributes = attrs(&key, size);
            if self.shape.naming == Naming::Service {
                attributes["uid"] = json!(world.durable.cloud[&key].uid);
            }
            let mut result = Tree::from(attributes);
            if self.private
                && let Tree::Map(values) = &mut result
            {
                values.insert(
                    "password".into(),
                    Tree::Leaf(spelter_core::Hidden::new(json!(PASSWORD))),
                );
            }
            Ok(result)
        })
    }

    /// Finds the object from its identity. The attributes it is handed are
    /// never read: a crash can lose them.
    fn delete<'a>(&'a self, request: Delete<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.world();
            world.alive()?;
            let fault = self.fault(&mut world);
            if matches!(fault, Fault::NotReady) {
                return Err(Error::not_ready("the pretend cloud is busy"));
            }
            world.effect("delete")?;
            let World {
                capture, durable, ..
            } = &mut *world;
            if let Some(c) = capture {
                c.call(
                    durable,
                    request.identity,
                    number(request.props.get("region")).unwrap(),
                    "delete",
                );
            }
            let Some(key) = self.find(
                &world,
                &request.identity,
                number(request.props.get("region")).unwrap(),
            ) else {
                return Err(Error::not_found("there is no such object"));
            };
            if world.durable.released.remove(&key) {
                world.touched.insert(key.clone());
                world
                    .violations
                    .push(format!("deleted released object {key}"));
            }
            let pointing = world.durable.pointing_at(&key);
            if !pointing.is_empty() {
                world.violations.push(format!(
                    "{key} was deleted while {pointing:?} still pointed at it"
                ));
            }
            world.durable.cloud.remove(&key);
            if matches!(fault, Fault::LoseAnswer) {
                return Err(Error::msg("the answer was lost on the way back"));
            }
            Ok(())
        })
    }
}

struct StageLock {
    sim: Sim,
    token: String,
    stack: String,
    stage: String,
}

impl StageLock {
    async fn write(&self) -> Result<std::sync::MutexGuard<'_, World>> {
        let resume = {
            let mut world = self.sim.world();
            world.effect("write")?;
            // Let any in-flight call finish, then suspend the stale writer
            // immediately before its next atomic ownership check.
            if world.owner.is_none() {
                world.resume.clone()
            } else {
                None
            }
        };
        if let Some(resume) = resume {
            resume
                .await
                .map_err(|_| Error::msg("successor cancelled"))?;
        }
        let mut world = self.sim.world();
        world.write(&self.token)?;
        Ok(world)
    }
}

impl Drop for StageLock {
    fn drop(&mut self) {
        let mut world = self.sim.world();
        if world.owner.as_ref() == Some(&self.token) {
            world.owner = None;
            world.capture = None;
        }
    }
}

impl StateStore for Sim {
    fn wrapped_key<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Option<spelter_core::WrappedKey>>> {
        Box::pin(async move { Ok(self.world().durable.envelope.clone()) })
    }

    fn address(&self) -> Result<String> {
        Ok("simulation".into())
    }

    fn lock<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Lock>> {
        Box::pin(async move {
            let mut world = self.world();
            world.alive()?;
            if world.owner.is_some() {
                return Err(Error::conflict("stage busy"));
            }
            if (stack, stage) != ("sim", "sim") {
                return Err(Error::invalid("unknown simulation stage"));
            }
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let token = NEXT.fetch_add(1, Ordering::Relaxed).to_string();
            let permission = std::mem::take(&mut world.permission);
            world.capture = protocol::begin(
                self.shape.naming,
                &world.durable,
                permission,
                self.lock_probe,
            );
            world.locks += 1;
            world.captured += usize::from(world.capture.is_some());
            world.owner = Some(token.clone());
            Ok(Box::new(StageLock {
                sim: self.clone(),
                token,
                stack: stack.into(),
                stage: stage.into(),
            }) as Lock)
        })
    }

    fn list<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(async move {
            let world = self.world();
            world.alive()?;
            Ok(world.durable.rows.values().cloned().collect())
        })
    }

    fn outputs<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Option<Sealed>>> {
        Box::pin(async move {
            let world = self.world();
            world.alive()?;
            Ok(world.durable.outputs.clone())
        })
    }

    fn stages<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move { Ok(vec!["sim".to_string()]) })
    }
}

impl spelter_core::StateWriter for StageLock {
    fn put_key<'a>(&'a self, key: &'a spelter_core::WrappedKey) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.write().await?;
            world.durable.envelope = Some(key.clone());
            checkpoints::check(&world.durable, self.sim.lock_probe);
            Ok(())
        })
    }

    fn replace_stage<'a>(
        &'a self,
        archive: &'a spelter_core::StateArchive,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.write().await?;
            archive.check(&self.stack, &self.stage)?;
            world.durable.rows.clone_from(&archive.rows);
            world.durable.outputs.clone_from(&archive.outputs);
            world.durable.envelope.clone_from(&archive.key);
            checkpoints::check(&world.durable, self.sim.lock_probe);
            Ok(())
        })
    }

    fn prepare_clear(&self) -> Result<BoxFuture<'_, Result<()>>> {
        Ok(Box::pin(async move {
            let mut world = self.write().await?;
            world.durable.rows.clear();
            world.durable.outputs = None;
            world.durable.envelope = None;
            checkpoints::check(&world.durable, self.sim.lock_probe);
            Ok(())
        }))
    }

    fn restore<'a>(&'a self, archive: &'a spelter_core::StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.write().await?;
            archive.check(&self.stack, &self.stage)?;
            if !world.durable.rows.is_empty()
                || world.durable.outputs.is_some()
                || world.durable.envelope.is_some()
            {
                return Err(Error::conflict("the destination stage already has state"));
            }
            world.durable.rows.clone_from(&archive.rows);
            world.durable.outputs.clone_from(&archive.outputs);
            world.durable.envelope.clone_from(&archive.key);
            checkpoints::check(&world.durable, self.sim.lock_probe);
            Ok(())
        })
    }

    fn replace_rows<'a>(&'a self, rows: &'a BTreeMap<String, Row>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.write().await?;
            spelter_core::StateArchive::check_rows(rows)?;
            let World {
                capture, durable, ..
            } = &mut *world;
            if let Some(c) = capture {
                c.batch(durable, rows);
            }
            world.durable.rows.clone_from(rows);
            checkpoints::check(&world.durable, self.sim.lock_probe);
            Ok(())
        })
    }

    fn put<'a>(&'a self, row: &'a Row) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.write().await?;
            let World {
                capture, durable, ..
            } = &mut *world;
            if let Some(c) = capture {
                c.save(durable, row.id(), Some(row));
            }
            durable.checkpoint(row.id(), Some(row));
            world.durable.rows.insert(row.id().to_owned(), row.clone());
            checkpoints::check(&world.durable, self.sim.lock_probe);
            Ok(())
        })
    }

    fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.write().await?;
            let World {
                capture, durable, ..
            } = &mut *world;
            if let Some(c) = capture {
                c.save(durable, id, None);
            }
            durable.checkpoint(id, None);
            world.durable.rows.remove(id);
            checkpoints::check(&world.durable, self.sim.lock_probe);
            Ok(())
        })
    }

    fn put_outputs<'a>(&'a self, outputs: Option<&'a Sealed>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.write().await?;
            world.durable.outputs = outputs.cloned();
            checkpoints::check(&world.durable, self.sim.lock_probe);
            Ok(())
        })
    }
}

/// The program side: function 1 turns a size into a label.
impl Program for Sim {
    fn action<'a>(&'a self, _: &'a str, input: Data) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            let mut world = self.world();
            world.effect("action")?;
            world.durable.action = Some(input.expose());
            Ok(input)
        })
    }

    fn call<'a>(&'a self, closure: u32, args: Vec<Data>) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            assert_eq!(closure, 1);
            let size = args[0].expose().as_u64().expect("a size");
            Ok(Tree::from(json!(format!("size {size}"))))
        })
    }

    fn secret<'a>(&'a self, _: &'a SecretRef) -> BoxFuture<'a, Result<spelter_core::Hidden>> {
        Box::pin(async { Err(Error::msg("the simulation has no secrets")) })
    }
}

/// Approves everything, and remembers which resources needed more than
/// their plan showed.
#[derive(Default)]
struct Asked(Mutex<Vec<String>>);

impl Approver for Asked {
    fn plan<'a>(&'a self, _: &'a Plan) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }

    fn amendment<'a>(&'a self, amendment: Amendment<'a>) -> BoxFuture<'a, bool> {
        self.0.lock().unwrap().push(amendment.now.id.clone());
        Box::pin(async { true })
    }
}

/// What another thing's label points at.
#[derive(Clone, Debug, PartialEq)]
enum Uses {
    Nothing,
    /// The name of another thing: stable while that thing is updated.
    NameOf(usize),
    /// The size of another thing, through a function of the program:
    /// changes when that thing is updated.
    SizeOf(usize),
}

#[derive(Clone, Debug, PartialEq)]
struct ThingSpec {
    id: String,
    region: u64,
    size: u64,
    uses: Uses,
    lifecycle: Lifecycle,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Lifecycle {
    former: Option<String>,
    peer: Option<usize>,
    retain: bool,
    protect: bool,
}

type Spec = Vec<ThingSpec>;

/// A small deterministic generator, so a failing case can be run again.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// A thing may point at any thing before it in the list, which keeps the
/// references free of cycles.
fn random_uses(rng: &mut Rng, earlier: usize) -> Uses {
    if earlier == 0 {
        return Uses::Nothing;
    }
    match rng.below(3) {
        0 => Uses::Nothing,
        1 => Uses::NameOf(rng.below(earlier)),
        _ => Uses::SizeOf(rng.below(earlier)),
    }
}

fn shift(uses: &Uses, from: usize, by: isize) -> Uses {
    let moved = |index: usize| {
        if index >= from {
            (index as isize + by) as usize
        } else {
            index
        }
    };
    match uses {
        Uses::Nothing => Uses::Nothing,
        Uses::NameOf(index) => Uses::NameOf(moved(*index)),
        Uses::SizeOf(index) => Uses::SizeOf(moved(*index)),
    }
}

/// Change the document the way a person edits one: add, remove, resize,
/// move to another region, or point a label somewhere else.
fn edit(rng: &mut Rng, spec: &mut Spec, next_id: &mut usize) {
    let edits = 1 + rng.below(3);
    for _ in 0..edits {
        match rng.below(6) {
            0 | 1 if spec.len() < 6 => {
                // A new thing goes anywhere in the list, so that an old
                // thing can later point at a newer one.
                let position = rng.below(spec.len() + 1);
                for thing in spec.iter_mut() {
                    thing.uses = shift(&thing.uses, position, 1);
                }
                let uses = random_uses(rng, position);
                spec.insert(
                    position,
                    ThingSpec {
                        id: format!("T{next_id}"),
                        region: rng.below(3) as u64,
                        size: 1 + rng.below(4) as u64,
                        uses,
                        lifecycle: Lifecycle::default(),
                    },
                );
                *next_id += 1;
            }
            2 if !spec.is_empty() => {
                // Remove one, and unhook whatever pointed at it.
                let removed = rng.below(spec.len());
                spec.remove(removed);
                for thing in spec.iter_mut() {
                    thing.uses = match &thing.uses {
                        Uses::NameOf(index) | Uses::SizeOf(index) if *index == removed => {
                            Uses::Nothing
                        }
                        other => shift(other, removed, -1),
                    };
                }
            }
            3 if !spec.is_empty() => {
                let index = rng.below(spec.len());
                spec[index].size += 1;
            }
            4 if !spec.is_empty() => {
                let index = rng.below(spec.len());
                spec[index].region += 1;
            }
            5 if !spec.is_empty() => {
                let index = rng.below(spec.len());
                spec[index].uses = random_uses(rng, index);
            }
            _ => {}
        }
    }
}

fn document(spec: &Spec) -> Document {
    let resources: Vec<Value> = spec
        .iter()
        .map(|thing| {
            let mut props = json!({ "region": thing.region, "size": thing.size });
            match &thing.uses {
                Uses::Nothing => {}
                Uses::NameOf(index) => {
                    props["label"] = json!({ "$ref": [spec[*index].id, "name"] });
                }
                Uses::SizeOf(index) => {
                    props["label"] = json!({
                        "$call": { "closure": 1, "args": [{ "$ref": [spec[*index].id, "size"] }] }
                    });
                }
            }
            let mut resource = json!({ "id": thing.id, "type": "Sim.Thing", "props": props,
                "retain": thing.lifecycle.retain, "protect": thing.lifecycle.protect });
            if let Some(old) = &thing.lifecycle.former {
                resource["renamedFrom"] = json!([old]);
            }
            if let Some(index) = thing.lifecycle.peer {
                let peer = &spec[index].id;
                resource["given"] = json!({"peer":{"capability":"Sim.Peer","on":[peer],"allow":[],
                    "wiring":{"$ref":[peer,"name"]}}});
            }
            resource
        })
        .collect();
    let outputs: BTreeMap<&String, Value> = spec
        .iter()
        .map(|thing| (&thing.id, json!({ "$ref": [thing.id, "name"] })))
        .collect();
    Document::read(&json!({
        "spelter": 1,
        "stack": "sim",
        "stage": "sim",
        "resources": resources,
        "outputs": outputs,
    }))
    .expect("the generator makes valid documents")
}

/// One simulated machine: a cloud, a state store and an engine on them.
struct Machine {
    sim: Sim,
    providers: Providers,
    runtime: Runtime,
}

impl Machine {
    fn new(seed: u64, shape: Shape) -> Machine {
        let sim = Sim {
            lock_probe: false,
            private: false,
            version: 0,
            world: Arc::new(Mutex::new(World::default())),
            shape,
        };
        let mut providers = Providers::new();
        providers.insert("Sim.Thing", None, Arc::new(sim.clone()));
        let counter = AtomicU64::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let runtime = Runtime::instant().entropy(move |bytes| {
            for chunk in bytes.chunks_mut(8) {
                let mut mixed = counter
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_mul(0x9E37_79B9_7F4A_7C15);
                mixed ^= mixed >> 30;
                mixed = mixed.wrapping_mul(0xBF58_476D_1CE4_E5B9);
                mixed ^= mixed >> 27;
                for (byte, value) in chunk.iter_mut().zip(mixed.to_be_bytes()) {
                    *byte = value;
                }
            }
            Ok(())
        });
        Machine {
            sim,
            providers,
            runtime,
        }
    }

    fn engine(&self) -> Engine<'_> {
        Engine {
            providers: &self.providers,
            state: &self.sim,
            program: &self.sim,
            reporter: &Silent,
            runtime: &self.runtime,
            options: Options::default(),
        }
    }

    // Carry the caller's permission independently of Apply::adopting.
    // The default for a lock is no permission.
    async fn deploy_document(
        &self,
        engine: &Engine<'_>,
        doc: &Document,
        approver: &dyn Approver,
    ) -> Result<Deployment> {
        self.sim.world().permission = protocol::Permission::new(engine.options.adopt, doc);
        engine.deploy(doc, approver).await
    }

    fn plan(&self, spec: &Spec) -> Result<Plan> {
        block_on(self.engine().plan(&document(spec)))
    }

    fn deploy(&self, spec: &Spec, approver: &dyn Approver) -> Result<Deployment> {
        block_on(self.deploy_document(&self.engine(), &document(spec), approver))
    }

    /// Deploy as a person would after a failure: again, until it works. A
    /// provider that loses answers makes a deploy fail without anything
    /// being wrong, so a few attempts are allowed.
    fn deploy_until_done(&self, spec: &Spec, approver: &dyn Approver) -> Result<Deployment> {
        let attempts = if self.sim.shape.faults { 12 } else { 1 };
        let mut last = None;
        for _ in 0..attempts {
            match self.deploy(spec, approver) {
                Ok(deployment) => return Ok(deployment),
                Err(error) => last = Some(error),
            }
        }
        Err(last.expect("at least one attempt"))
    }

    fn snapshot(&self) -> Durable {
        self.sim.world().durable.clone()
    }

    fn restore(&self, durable: &Durable, crash_after: Option<usize>) {
        let mut world = self.sim.world();
        world.durable = durable.clone();
        world.lose_at = None;
        world.owner = None;
        world.takeover = None;
        world.resume = None;
        world.refused = false;
        world.trace.clear();
        world.touched.clear();
        world.effects = 0;
        world.crash_after = crash_after;
        world.dead = false;
        world.violations.clear();
    }

    fn revive(&self) {
        let mut world = self.sim.world();
        world.dead = false;
        world.crash_after = None;
        world.lose_at = None;
        world.owner = None;
    }

    /// What must hold after any successful deploy of `spec`.
    fn check_converged(&self, spec: &Spec) -> Result<(), String> {
        self.check_converged_releasing(spec, &BTreeSet::new())
    }

    /// [`Machine::check_converged`], where an object at an address in
    /// `released` may remain without a row: the stack let it go there.
    fn check_converged_releasing(
        &self,
        spec: &Spec,
        released: &BTreeSet<String>,
    ) -> Result<(), String> {
        let world = self.sim.world();
        if !world.violations.is_empty() {
            return Err(world.violations.join("; "));
        }
        let cloud = &world.durable.cloud;
        if !world.durable.released.is_subset(released) {
            return Err(format!(
                "unexpected release: {:?}",
                world.durable.released.difference(released)
            ));
        }
        let released = &world.durable.released;
        let mut names: Vec<Option<String>> = Vec::new();
        for thing in spec {
            let owned: Vec<&String> = cloud
                .iter()
                .filter(|(name, object)| object.owner == thing.id && !released.contains(*name))
                .map(|(name, _)| name)
                .collect();
            let [name] = owned.as_slice() else {
                return Err(format!(
                    "{} should exist exactly once in the cloud, found {}: {owned:?}",
                    thing.id,
                    owned.len()
                ));
            };
            names.push(Some((*name).clone()));
        }
        for (thing, name) in spec.iter().zip(&names) {
            let name = name.as_ref().expect("checked above");
            let object = &cloud[name];
            if world.durable.rows.get(&thing.id).is_none_or(|row| {
                row.retain() != thing.lifecycle.retain
                    || row.protect() != thing.lifecycle.protect
                    || row.current().instance() != object.instance
                    || row.current().attrs().and_then(|a| a["name"].as_str()) != Some(name)
            }) {
                return Err(format!(
                    "state for {} does not identify the live object {name}",
                    thing.id
                ));
            }
            let label = match &thing.uses {
                Uses::Nothing => String::new(),
                Uses::NameOf(index) => names[*index].clone().unwrap_or_default(),
                Uses::SizeOf(index) => format!("size {}", spec[*index].size),
            };
            let peer = thing.lifecycle.peer.and_then(|i| names[i].as_deref());
            if (
                object.region,
                object.size,
                &object.label,
                object.peer.as_deref(),
            ) != (thing.region, thing.size, &label, peer)
            {
                return Err(format!(
                    "{name} is {object:?}, the document says region {}, size {}, label {label:?}",
                    thing.region, thing.size
                ));
            }
        }
        let extra: Vec<&String> = cloud
            .keys()
            .filter(|name| !names.contains(&Some((*name).clone())) && !released.contains(*name))
            .collect();
        if !extra.is_empty() {
            return Err(format!("left over in the cloud: {extra:?}"));
        }
        let mut declared: Vec<&str> = spec.iter().map(|thing| thing.id.as_str()).collect();
        declared.sort_unstable();
        let recorded: Vec<&str> = world.durable.rows.keys().map(String::as_str).collect();
        if declared != recorded {
            return Err(format!(
                "state records {recorded:?}, the document declares {declared:?}"
            ));
        }
        for row in world.durable.rows.values() {
            if row.status() != Status::Live || !row.retired().is_empty() {
                return Err(format!(
                    "state of {} is unfinished: {:?} with {} retired generation(s)",
                    row.id(),
                    row.status(),
                    row.retired().len()
                ));
            }
        }
        Ok(())
    }
}

/// What kind of promise a finding breaks.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// A deploy after a crash did not reach what the document declares.
    Convergence,
    /// The deploy did something other than what the plan said.
    Plan,
}

/// What one configuration explored and found.
#[derive(Default)]
struct Explored {
    findings: Vec<(Kind, String)>,
    /// Edits to the document, each deployed once without a crash.
    edits: usize,
    /// Points at which a deploy was killed. Each is recovered twice: by
    /// deploying again, and by rolling back.
    crash_points: usize,
    /// Plan entries that said "may update".
    conditional: usize,
    /// Resources that needed more than their plan showed.
    amendments: usize,
}

struct Case<'a> {
    seed: u64,
    step: usize,
    crash: Option<usize>,
    before: &'a Spec,
    after: &'a Spec,
}

impl Case<'_> {
    /// One finding, with everything needed to see it again.
    fn finding(&self, what: &str) -> String {
        format!(
            "seed {}, step {}, {}: {what}\n  from: {:?}\n  to:   {:?}",
            self.seed,
            self.step,
            match self.crash {
                Some(k) => format!("process died after {k} effect(s)"),
                None => "no crash".to_string(),
            },
            self.before,
            self.after
        )
    }
}

/// Did the deploy do to one resource what the plan said?
fn kept(change: &Change, did: Option<Action>, amended: bool) -> bool {
    match (change.conditional, did) {
        (_, None) => false,
        (false, Some(did)) => did == change.action || amended,
        (true, Some(did)) => matches!(did, Action::Noop | Action::Update) || amended,
    }
}

/// Run one seed. Returns every finding instead of stopping at the first,
/// so one run shows how many distinct things are wrong.
fn run_seed(seed: u64, steps: usize, shape: Shape, explored: &mut Explored) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let machine = Machine::new(seed, shape);
    let mut spec: Spec = Vec::new();
    let mut next_id = 0;
    let mut findings = Vec::new();

    for step in 0..steps {
        let before = spec.clone();
        edit(&mut rng, &mut spec, &mut next_id);
        let base = machine.snapshot();
        let case = |crash| Case {
            seed,
            step,
            crash,
            before: &before,
            after: &spec,
        };

        // Without a crash: the deploy succeeds, converges, and did what
        // the plan said.
        machine.restore(&base, None);
        let asked = Asked::default();
        let outcome = machine.plan(&spec).and_then(|plan| {
            let changes = plan.changes.clone();
            block_on(machine.engine().apply(plan, &asked)).map(|deployment| (changes, deployment))
        });
        let effects = machine.sim.world().effects;
        match outcome {
            Ok((changes, deployment)) => {
                let amended = asked.0.lock().unwrap().clone();
                explored.amendments += amended.len();
                for change in &changes {
                    explored.conditional += usize::from(change.conditional);
                    let did = deployment.action(&change.id);
                    if !kept(change, did, amended.contains(&change.id)) {
                        findings.push((
                            Kind::Plan,
                            case(None).finding(&format!(
                                "the plan said {:?}{} for {}, the deploy did {did:?}",
                                change.action,
                                if change.conditional { " (may)" } else { "" },
                                change.id
                            )),
                        ));
                    }
                }
            }
            Err(error) if shape.faults => {
                // A lost answer fails a deploy. The next one finishes it.
                if let Err(error) = machine.deploy_until_done(&spec, &Asked::default()) {
                    findings.push((
                        Kind::Convergence,
                        case(None).finding(&format!("deploying again kept failing: {error}")),
                    ));
                }
                let _ = error;
            }
            Err(error) => findings.push((
                Kind::Convergence,
                case(None).finding(&format!("failed: {error}")),
            )),
        }
        if let Err(problem) = machine.check_converged(&spec) {
            findings.push((Kind::Convergence, case(None).finding(&problem)));
        }
        match machine.plan(&spec) {
            Ok(plan) if plan.is_noop() => {}
            Ok(plan) => findings.push((
                Kind::Convergence,
                case(None).finding(&format!(
                    "planning again after a deploy is not a no-op:\n{plan}"
                )),
            )),
            Err(error) => {
                findings.push((Kind::Convergence, case(None).finding(&error.to_string())))
            }
        }
        let clean = machine.snapshot();

        // With the process dying after every possible number of effects.
        explored.edits += 1;
        for crash in 0..effects {
            explored.crash_points += 1;
            machine.restore(&base, Some(crash));
            let died = machine.deploy(&spec, &Asked::default());
            if died.is_ok() {
                findings.push((
                    Kind::Convergence,
                    case(Some(crash))
                        .finding("the deploy reported success although the process died"),
                ));
            }
            machine.revive();
            if let Err(error) = machine.deploy_until_done(&spec, &Asked::default()) {
                findings.push((
                    Kind::Convergence,
                    case(Some(crash)).finding(&format!("the next deploy failed: {error}")),
                ));
                continue;
            }
            if let Err(problem) = machine.check_converged(&spec) {
                findings.push((Kind::Convergence, case(Some(crash)).finding(&problem)));
            }
            match machine.plan(&spec) {
                Ok(plan) if plan.is_noop() => {}
                Ok(plan) => findings.push((
                    Kind::Convergence,
                    case(Some(crash)).finding(&format!(
                        "planning again after recovering is not a no-op:\n{plan}"
                    )),
                )),
                Err(error) => findings.push((
                    Kind::Convergence,
                    case(Some(crash)).finding(&error.to_string()),
                )),
            }

            // The other thing a person does after a failed deploy: put the
            // old document back and deploy that.
            machine.restore(&base, Some(crash));
            let _ = machine.deploy(&spec, &Asked::default());
            machine.revive();
            let problem = match machine.deploy_until_done(&before, &Asked::default()) {
                Err(error) => Some(format!("rolling back failed: {error}")),
                Ok(_) => machine
                    .check_converged(&before)
                    .err()
                    .map(|problem| format!("after rolling back, {problem}")),
            };
            if let Some(problem) = problem {
                findings.push((Kind::Convergence, case(Some(crash)).finding(&problem)));
            }
        }
        machine.restore(&clean, None);
    }

    // Destroy, dying at every point, must end with nothing anywhere.
    let base = machine.snapshot();
    let nothing: Spec = Vec::new();
    machine.restore(&base, None);
    let _ = machine.deploy_until_done(&nothing, &Asked::default());
    let effects = machine.sim.world().effects;
    for crash in 0..=effects {
        machine.restore(&base, Some(crash));
        let _ = machine.deploy(&nothing, &Asked::default());
        machine.revive();
        let again = machine.deploy_until_done(&nothing, &Asked::default());
        let world = machine.sim.world();
        let problem = if let Err(error) = again {
            Some(format!("the next destroy failed: {error}"))
        } else if !world.durable.cloud.is_empty() || !world.durable.rows.is_empty() {
            Some(format!(
                "destroy left {} object(s) and {} row(s) behind",
                world.durable.cloud.len(),
                world.durable.rows.len()
            ))
        } else if !world.violations.is_empty() {
            Some(world.violations.join("; "))
        } else {
            None
        };
        if let Some(problem) = problem {
            let case = Case {
                seed,
                step: steps,
                crash: Some(crash),
                before: &spec,
                after: &nothing,
            };
            findings.push((Kind::Convergence, case.finding(&problem)));
        }
    }
    explored.findings.extend(findings);
}

/// Run every seed against one shape of provider.
fn explore(shape: Shape, seeds: u64) -> Explored {
    let seeds: Vec<u64> = match std::env::var("SIM_SEED") {
        Ok(seed) => vec![seed.parse().expect("SIM_SEED is a number")],
        Err(_) => (1..=seeds).collect(),
    };
    let mut explored = Explored::default();
    for seed in &seeds {
        run_seed(*seed, 6, shape, &mut explored);
    }
    println!(
        "{shape:?}: {} edits, {} crash points, {} conditional plan entries, {} amendments over {} seeds",
        explored.edits,
        explored.crash_points,
        explored.conditional,
        explored.amendments,
        seeds.len()
    );
    assert!(
        explored.crash_points > 500 || seeds.len() == 1,
        "the simulation explored almost nothing"
    );
    explored
}

/// Fail with the findings, grouped so the number of distinct problems is
/// visible.
fn assert_nothing_found(explored: &Explored) {
    if explored.findings.is_empty() {
        return;
    }
    let mut kinds: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for (kind, finding) in &explored.findings {
        let what = finding
            .lines()
            .next()
            .and_then(|line| line.split_once(": "))
            .map(|(_, what)| what.to_string())
            .unwrap_or_default();
        let group: String = what
            .split(|c: char| c.is_ascii_digit())
            .next()
            .unwrap_or_default()
            .chars()
            .take(60)
            .collect();
        kinds
            .entry(format!("{kind:?}: {group}"))
            .or_insert((0, finding.clone()))
            .0 += 1;
    }
    let mut report = format!(
        "{} finding(s) of {} kind(s)\n",
        explored.findings.len(),
        kinds.len()
    );
    for (count, first) in kinds.values() {
        report.push_str(&format!("\n[{count}x] {first}\n"));
    }
    panic!("{report}");
}

#[test]
fn a_deploy_converges_from_every_crash_point_and_does_exactly_what_its_plan_said() {
    let explored = explore(
        Shape {
            naming: Naming::Engine,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
        60,
    );
    assert_nothing_found(&explored);
    // This provider says everything, so nothing is left to "may".
    assert_eq!(explored.conditional, 0);
    assert_eq!(explored.amendments, 0);
}

#[test]
fn a_provider_that_foresees_nothing_gets_plans_that_say_so_and_still_hold() {
    let explored = explore(
        Shape {
            naming: Naming::Engine,
            forecast: Forecast::Nothing,
            faults: false,
            delete_first: false,
        },
        60,
    );
    assert_nothing_found(&explored);
    assert!(explored.conditional > 0, "nothing was ever uncertain");
    assert_eq!(explored.amendments, 0);
}

#[test]
fn objects_the_cloud_names_are_found_and_deleted_without_their_attributes() {
    let explored = explore(
        Shape {
            naming: Naming::Cloud,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
        60,
    );
    assert_nothing_found(&explored);
    assert!(explored.conditional > 0, "nothing was ever uncertain");
    assert_eq!(explored.amendments, 0);
}

#[test]
fn returning_to_a_user_selected_name_never_deletes_the_restored_object() {
    let explored = explore(
        Shape {
            naming: Naming::Region,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
        60,
    );
    assert_nothing_found(&explored);
}

#[test]
fn a_wrong_forecast_is_caught_before_the_deploy_does_more_than_its_plan_showed() {
    let explored = explore(
        Shape {
            naming: Naming::Engine,
            forecast: Forecast::Wrong,
            faults: false,
            delete_first: false,
        },
        60,
    );
    assert_nothing_found(&explored);
    assert!(
        explored.amendments > 0,
        "the wrong forecast never mattered, so nothing was tested"
    );
}

#[test]
fn stalls_and_lost_answers_do_not_stop_a_deploy_from_converging() {
    for naming in [Naming::Engine, Naming::Cloud, Naming::Region] {
        let explored = explore(
            Shape {
                naming,
                forecast: Forecast::Exact,
                faults: true,
                delete_first: false,
            },
            30,
        );
        assert_nothing_found(&explored);
    }
}

#[test]
fn retry_cannot_overwrite_a_retained_object_at_the_same_address() {
    use spelter_engine::ApproveAll;
    let machine = Machine::new(
        72,
        Shape {
            naming: Naming::Fixed,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: true,
        },
    );
    let mut spec = vec![ThingSpec {
        id: "Data".into(),
        region: 1,
        size: 1,
        uses: Uses::Nothing,
        lifecycle: Lifecycle::default(),
    }];
    machine.deploy(&spec, &ApproveAll).unwrap();
    let base = machine.snapshot();

    // Save the replacement intent and crash before deleting the original.
    spec[0].region = 2;
    machine.restore(&base, Some(1));
    assert!(machine.deploy(&spec, &ApproveAll).is_err());
    assert!(machine.sim.world().dead);
    let pending = machine.snapshot();
    assert_eq!(pending.cloud, base.cloud);
    assert!(pending.rows["Data"].retired()[0].delete_first());

    // Retaining the old object now conflicts with reusing its address.
    machine.revive();
    spec[0].lifecycle.retain = true;
    let retry = machine.deploy(&spec, &ApproveAll);
    assert_eq!(machine.snapshot().cloud, base.cloud);
    assert!(retry.is_err());
    assert_eq!(machine.snapshot().rows, pending.rows);
}

/// Stop at every state or cloud write and then load the original bytes into
/// a fresh engine. No reapproval or replacement program is available.
#[test]
fn the_same_saved_plan_recovers_at_every_durable_boundary() {
    use spelter_engine::SavedPlan;
    let mut interruptions = 0;
    for (naming, delete_first) in [
        (Naming::Region, false),
        (Naming::Region, true),
        (Naming::Fixed, true),
    ] {
        let machine = Machine::new(
            72,
            Shape {
                naming,
                forecast: Forecast::Exact,
                faults: false,
                delete_first,
            },
        );
        let app = |region, size| {
            let mut things = vec![ThingSpec {
                id: "Data".into(),
                region,
                size,
                uses: Uses::Nothing,
                lifecycle: Lifecycle::default(),
            }];
            // Deleting first is only safe on a standalone object.
            if !delete_first {
                things.push(ThingSpec {
                    id: "Api".into(),
                    region: 1,
                    size,
                    uses: Uses::NameOf(0),
                    lifecycle: Lifecycle::default(),
                });
            }
            things
        };
        for (spec, lose_target) in [
            (app(1, 1), false),
            (app(1, 3), false),
            (app(1, 3), true),
            (app(2, 3), false),
            (app(1, 2), false),
            (vec![], false),
        ] {
            if lose_target {
                let mut world = machine.sim.world();
                let count = world.durable.cloud.len();
                world.durable.cloud.retain(|_, o| o.owner != "Data");
                assert_eq!(world.durable.cloud.len(), count - 1);
            }
            let durable = machine.snapshot();
            let mut engine = machine.engine();
            engine.options.force = true;
            let (planned, review) = block_on(engine.save(&document(&spec))).unwrap();
            if lose_target {
                assert_eq!(planned.change("Data").unwrap().action, Action::Create);
            }
            let encoded = serde_json::to_value(&review).unwrap();
            let apply = || {
                let saved = SavedPlan::read(encoded.clone())?;
                let mut next = machine.engine();
                next.options.force = true;
                let (_, receipt) = block_on(next.apply_saved(&saved, review.digest(), false))?;
                saved.verify_receipt(&receipt)?;
                Ok::<_, Error>(receipt)
            };
            machine.restore(&durable, None);
            apply().unwrap();
            let count = machine.sim.world().effects;
            assert!(count > 0);
            for stop in 0..count {
                machine.restore(&durable, Some(stop));
                assert!(apply().is_err());
                assert!(machine.sim.world().dead);
                machine.revive();
                apply().unwrap_or_else(|e| {
                    panic!("{naming:?}, delete first {delete_first}, stop {stop}/{count}, {spec:?}: {e}")
                });
                machine.check_converged(&spec).unwrap();
                assert!(apply().unwrap().effects.is_empty());
                interruptions += 1;
            }
        }
    }
    eprintln!("Verified {interruptions} interrupted, saved applies");
    assert!(interruptions > 30);
}

#[path = "../../spelter-core/src/state/fencing.rs"]
mod fencing;

#[test]
fn simulated_writes_fail_after_takeover() {
    let m = Machine::new(
        1,
        Shape {
            naming: Naming::Engine,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
    );
    block_on(fencing::check(&m.sim.lock_probe(), "sim", "sim", async {
        m.sim.world().owner = None;
    }));
}
