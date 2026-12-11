//! The engine under random programs and a process that dies at every
//! possible point.
//!
//! A deploy has durable effects: calls that change the cloud and writes to
//! state. The process can die between any two of them. This test generates
//! random stacks and random edits to them, and for every edit kills the
//! deploy after each number of effects in turn. After each death it deploys
//! again, as a person would, and checks what must always hold:
//!
//! - the second deploy succeeds;
//! - the cloud holds exactly what the program declares: nothing missing,
//!   nothing left over, every reference pointing at the live object;
//! - state records exactly that, with nothing half-finished;
//! - planning again finds nothing to do;
//! - at no moment was an object deleted while another still pointed at it.
//!
//! Without a crash it also checks that the plan told the truth: what the
//! deploy did to each resource is what the plan said it would do.
//!
//! A failure prints the seed, the step and the crash point. Run one case
//! again with `SIM_SEED=<seed> cargo test -p spelter --test simulation`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use spelter::prelude::*;
use spelter::serde_json::Value;
use spelter::{
    App, Delete, Found, Options, Provider, Read, Reconcile, ResourceState, StateStore, Status,
};

/// One object in the pretend cloud.
#[derive(Clone, Debug, PartialEq)]
struct Object {
    owner: String,
    region: u32,
    size: u32,
    label: String,
}

/// Everything durable: the cloud and the state store, plus the switch that
/// kills the process.
#[derive(Default)]
struct World {
    cloud: BTreeMap<String, Object>,
    rows: BTreeMap<String, ResourceState>,
    outputs: Option<Value>,
    /// Durable effects performed so far in this run.
    effects: usize,
    /// Die when about to perform the effect after this many.
    crash_after: Option<usize>,
    dead: bool,
    /// Moments where something a live object pointed at was deleted.
    violations: Vec<String>,
    /// The provider cannot look a resource up, as if it had no `read`.
    cannot_read: bool,
}

impl World {
    fn alive(&self) -> Result<()> {
        if self.dead {
            bail!("the process is dead");
        }
        Ok(())
    }

    /// Called just before every durable effect.
    fn effect(&mut self) -> Result<()> {
        self.alive()?;
        if self.crash_after == Some(self.effects) {
            self.dead = true;
            bail!("the process died");
        }
        self.effects += 1;
        Ok(())
    }
}

#[derive(Clone, Default)]
struct Sim(Arc<Mutex<World>>);

impl Sim {
    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
}

#[spelter::attrs]
struct ThingAttrs {
    name: String,
    size: u32,
}

#[spelter::resource("Sim.Thing", attrs = ThingAttrs, provider = Sim)]
struct Thing {
    /// Changing the region replaces the thing.
    #[prop(immutable)]
    region: u32,
    size: u32,
    label: Option<Input<String>>,
}

spelter::provider_set!(Sim: Thing);

impl Provider<Thing> for Sim {
    async fn reconcile(&self, request: Reconcile<'_, Thing>) -> Result<ThingAttrs> {
        let name = request.cx.physical_name();
        let mut world = self.world();
        world.alive()?;
        let desired = Object {
            owner: request.cx.fqn.to_string(),
            region: request.news.region,
            size: request.news.size,
            label: request.news.label.as_deref().cloned().unwrap_or_default(),
        };
        if world.cloud.get(&name) != Some(&desired) {
            world.effect()?;
            world.cloud.insert(name.clone(), desired);
        }
        Ok(ThingAttrs {
            name,
            size: request.news.size,
        })
    }

    async fn delete(&self, request: Delete<'_, Thing>) -> Result<()> {
        let name = &request.output.name;
        let mut world = self.world();
        world.alive()?;
        if world.cloud.contains_key(name) {
            world.effect()?;
            let pointing: Vec<String> = world
                .cloud
                .iter()
                .filter(|(other, object)| *other != name && object.label == *name)
                .map(|(other, _)| other.clone())
                .collect();
            if !pointing.is_empty() {
                world.violations.push(format!(
                    "{name} was deleted while {pointing:?} still pointed at it"
                ));
            }
            world.cloud.remove(name);
        }
        Ok(())
    }

    async fn read(&self, request: Read<'_, Thing>) -> Result<Option<Found<ThingAttrs>>> {
        let name = request.cx.physical_name();
        let world = self.world();
        world.alive()?;
        if world.cannot_read {
            return Ok(None);
        }
        Ok(world.cloud.get(&name).map(|object| {
            Found::Owned(ThingAttrs {
                name: name.clone(),
                size: object.size,
            })
        }))
    }
}

impl StateStore for Sim {
    fn list<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Vec<ResourceState>>> {
        Box::pin(async move {
            let world = self.world();
            world.alive()?;
            Ok(world.rows.values().cloned().collect())
        })
    }

    fn put<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        state: &'a ResourceState,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.world();
            world.effect()?;
            world.rows.insert(state.fqn.clone(), state.clone());
            Ok(())
        })
    }

    fn remove<'a>(&'a self, _: &'a str, _: &'a str, fqn: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.world();
            world.effect()?;
            world.rows.remove(fqn);
            Ok(())
        })
    }

    fn outputs<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Option<Value>>> {
        Box::pin(async move {
            let world = self.world();
            world.alive()?;
            Ok(world.outputs.clone())
        })
    }

    fn put_outputs<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        outputs: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut world = self.world();
            world.effect()?;
            world.outputs = outputs.cloned();
            Ok(())
        })
    }

    fn stages<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move { Ok(vec!["sim".to_string()]) })
    }
}

/// What another thing's label points at.
#[derive(Clone, Debug, PartialEq)]
enum Uses {
    Nothing,
    /// The name of an earlier thing: stable while that thing is updated.
    NameOf(usize),
    /// The size of an earlier thing: changes when that thing is updated.
    SizeOf(usize),
}

#[derive(Clone, Debug, PartialEq)]
struct ThingSpec {
    id: String,
    region: u32,
    size: u32,
    uses: Uses,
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

/// Change the program the way a person edits one: add, remove, resize,
/// move to another region, or point a label somewhere else.
fn edit(rng: &mut Rng, spec: &mut Spec, next_id: &mut usize) {
    let edits = 1 + rng.below(3);
    for _ in 0..edits {
        match rng.below(6) {
            0 | 1 if spec.len() < 6 => {
                let uses = random_uses(rng, spec.len());
                spec.push(ThingSpec {
                    id: format!("T{next_id}"),
                    region: rng.below(3) as u32,
                    size: 1 + rng.below(4) as u32,
                    uses,
                });
                *next_id += 1;
            }
            2 if !spec.is_empty() => {
                // Remove one, and unhook whatever pointed at it.
                let removed = rng.below(spec.len());
                spec.remove(removed);
                for thing in spec.iter_mut() {
                    thing.uses = match thing.uses.clone() {
                        Uses::NameOf(i) | Uses::SizeOf(i) if i == removed => Uses::Nothing,
                        Uses::NameOf(i) if i > removed => Uses::NameOf(i - 1),
                        Uses::SizeOf(i) if i > removed => Uses::SizeOf(i - 1),
                        other => other,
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

fn app(sim: &Sim, spec: &Spec) -> App<Sim> {
    let spec = spec.clone();
    Stack::new("sim")
        .providers(sim.clone())
        .state(sim.clone())
        .program(move |cx| {
            let spec = spec.clone();
            async move {
                let mut handles: Vec<Handle<Thing>> = Vec::new();
                for thing in &spec {
                    let mut declaration =
                        Thing::new(&thing.id).region(thing.region).size(thing.size);
                    declaration = match &thing.uses {
                        Uses::Nothing => declaration,
                        Uses::NameOf(index) => declaration.label(handles[*index].name.clone()),
                        Uses::SizeOf(index) => declaration
                            .label(handles[*index].size.map(|size| format!("size {size}"))),
                    };
                    handles.push(cx.add(declaration));
                }
                Ok(())
            }
        })
}

fn options() -> Options {
    Options::stage("sim")
}

/// What must hold after any successful deploy of `spec`.
fn check_converged(sim: &Sim, spec: &Spec) -> Result<(), String> {
    let world = sim.world();
    if !world.violations.is_empty() {
        return Err(world.violations.join("; "));
    }
    let mut names: Vec<String> = Vec::new();
    for thing in spec {
        let owned: Vec<(&String, &Object)> = world
            .cloud
            .iter()
            .filter(|(_, object)| object.owner == thing.id)
            .collect();
        let [(name, object)] = owned.as_slice() else {
            return Err(format!(
                "{} should exist exactly once in the cloud, found {}: {:?}",
                thing.id,
                owned.len(),
                owned.iter().map(|(name, _)| *name).collect::<Vec<_>>()
            ));
        };
        let label = match &thing.uses {
            Uses::Nothing => String::new(),
            Uses::NameOf(index) => names[*index].clone(),
            Uses::SizeOf(index) => format!("size {}", spec[*index].size),
        };
        let expected = Object {
            owner: thing.id.clone(),
            region: thing.region,
            size: thing.size,
            label,
        };
        if **object != expected {
            return Err(format!(
                "{name} is {object:?}, the program says {expected:?}"
            ));
        }
        names.push((*name).clone());
    }
    if world.cloud.len() != spec.len() {
        let extra: Vec<&String> = world
            .cloud
            .keys()
            .filter(|name| !names.contains(name))
            .collect();
        return Err(format!("left over in the cloud: {extra:?}"));
    }
    let declared: Vec<&str> = {
        let mut ids: Vec<&str> = spec.iter().map(|thing| thing.id.as_str()).collect();
        ids.sort_unstable();
        ids
    };
    let recorded: Vec<&str> = world.rows.keys().map(String::as_str).collect();
    if declared != recorded {
        return Err(format!(
            "state records {recorded:?}, the program declares {declared:?}"
        ));
    }
    for row in world.rows.values() {
        if row.status != Status::Created || !row.old.is_empty() {
            return Err(format!(
                "state of {} is unfinished: {:?} with {} old generation(s)",
                row.fqn,
                row.status,
                row.old.len()
            ));
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Snapshot {
    cloud: BTreeMap<String, Object>,
    rows: BTreeMap<String, ResourceState>,
    outputs: Option<Value>,
}

fn snapshot(sim: &Sim) -> Snapshot {
    let world = sim.world();
    Snapshot {
        cloud: world.cloud.clone(),
        rows: world.rows.clone(),
        outputs: world.outputs.clone(),
    }
}

fn restore(sim: &Sim, snapshot: &Snapshot, crash_after: Option<usize>) {
    let mut world = sim.world();
    world.cloud = snapshot.cloud.clone();
    world.rows = snapshot.rows.clone();
    world.outputs = snapshot.outputs.clone();
    world.effects = 0;
    world.crash_after = crash_after;
    world.dead = false;
    world.violations.clear();
}

fn revive(sim: &Sim) {
    let mut world = sim.world();
    world.dead = false;
    world.crash_after = None;
}

/// What kind of promise a finding breaks.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// A deploy after a crash did not reach what the program declares.
    Convergence,
    /// The deploy did something other than what the plan said.
    Plan,
}

/// One finding, with everything needed to see it again.
fn finding(
    seed: u64,
    step: usize,
    crash: Option<usize>,
    before: &Spec,
    after: &Spec,
    what: &str,
) -> String {
    format!(
        "seed {seed}, step {step}, {}: {what}\n  from: {before:?}\n  to:   {after:?}",
        match crash {
            Some(k) => format!("process died after {k} effect(s)"),
            None => "no crash".to_string(),
        }
    )
}

/// What one seed explored and found.
#[derive(Default)]
struct Explored {
    findings: Vec<(Kind, String)>,
    /// Edits to the program, each deployed once without a crash.
    edits: usize,
    /// Points at which a deploy was killed. Each is recovered twice: by
    /// deploying again, and by rolling back.
    crash_points: usize,
}

/// Run one seed. Returns every finding instead of stopping at the first,
/// so one run shows how many distinct things are wrong.
async fn run_seed(seed: u64, steps: usize, cannot_read: bool) -> Explored {
    let mut findings = Vec::new();
    let (mut edits, mut crash_points) = (0, 0);
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let sim = Sim::default();
    sim.world().cannot_read = cannot_read;
    let mut spec: Spec = Vec::new();
    let mut next_id = 0;

    for step in 0..steps {
        let before = spec.clone();
        edit(&mut rng, &mut spec, &mut next_id);
        let base = snapshot(&sim);
        let app = app(&sim, &spec);

        // Without a crash: the deploy succeeds, converges, and did what
        // the plan said.
        restore(&sim, &base, None);
        let plan = app.plan(&options()).await;
        let deployed = app.deploy(&options()).await;
        let effects = sim.world().effects;
        match (&plan, &deployed) {
            (Ok(plan), Ok(deployment)) => {
                for change in &plan.changes {
                    let did = deployment.action(&change.fqn);
                    if did != Some(change.action) {
                        findings.push((
                            Kind::Plan,
                            finding(
                                seed,
                                step,
                                None,
                                &before,
                                &spec,
                                &format!(
                                    "the plan said {:?} for {}, the deploy did {did:?}",
                                    change.action, change.fqn
                                ),
                            ),
                        ));
                    }
                }
            }
            (Err(error), _) | (_, Err(error)) => {
                findings.push((
                    Kind::Convergence,
                    finding(
                        seed,
                        step,
                        None,
                        &before,
                        &spec,
                        &format!("failed: {error}"),
                    ),
                ));
            }
        }
        if let Err(problem) = check_converged(&sim, &spec) {
            findings.push((
                Kind::Convergence,
                finding(seed, step, None, &before, &spec, &problem),
            ));
        }
        match app.plan(&options()).await {
            Ok(plan) if plan.is_noop() => {}
            Ok(plan) => findings.push((
                Kind::Convergence,
                finding(
                    seed,
                    step,
                    None,
                    &before,
                    &spec,
                    &format!("planning again after a deploy is not a no-op:\n{plan}"),
                ),
            )),
            Err(error) => findings.push((
                Kind::Convergence,
                finding(seed, step, None, &before, &spec, &error.to_string()),
            )),
        }
        let clean = snapshot(&sim);

        // With the process dying after every possible number of effects.
        edits += 1;
        for crash in 0..effects {
            crash_points += 1;
            restore(&sim, &base, Some(crash));
            let died = app.deploy(&options()).await;
            if died.is_ok() {
                findings.push((
                    Kind::Convergence,
                    finding(
                        seed,
                        step,
                        Some(crash),
                        &before,
                        &spec,
                        "the deploy reported success although the process died",
                    ),
                ));
            }
            revive(&sim);
            if let Err(error) = app.deploy(&options()).await {
                findings.push((
                    Kind::Convergence,
                    finding(
                        seed,
                        step,
                        Some(crash),
                        &before,
                        &spec,
                        &format!("the next deploy failed: {error}"),
                    ),
                ));
                continue;
            }
            if let Err(problem) = check_converged(&sim, &spec) {
                findings.push((
                    Kind::Convergence,
                    finding(seed, step, Some(crash), &before, &spec, &problem),
                ));
            }
            match app.plan(&options()).await {
                Ok(plan) if plan.is_noop() => {}
                Ok(plan) => findings.push((
                    Kind::Convergence,
                    finding(
                        seed,
                        step,
                        Some(crash),
                        &before,
                        &spec,
                        &format!("planning again after recovering is not a no-op:\n{plan}"),
                    ),
                )),
                Err(error) => findings.push((
                    Kind::Convergence,
                    finding(seed, step, Some(crash), &before, &spec, &error.to_string()),
                )),
            }

            // The other thing a person does after a failed deploy: put the
            // old program back and deploy that.
            restore(&sim, &base, Some(crash));
            let _ = app.deploy(&options()).await;
            revive(&sim);
            let rolled_back = crate::app(&sim, &before);
            let problem = match rolled_back.deploy(&options()).await {
                Err(error) => Some(format!("rolling back failed: {error}")),
                Ok(_) => check_converged(&sim, &before)
                    .err()
                    .map(|problem| format!("after rolling back, {problem}")),
            };
            if let Some(problem) = problem {
                findings.push((
                    Kind::Convergence,
                    finding(seed, step, Some(crash), &before, &spec, &problem),
                ));
            }
        }
        restore(&sim, &clean, None);
    }

    // Destroy, dying at every point, must end with nothing anywhere.
    let base = snapshot(&sim);
    let app = app(&sim, &spec);
    restore(&sim, &base, None);
    let _ = app.destroy(&options()).await;
    let effects = sim.world().effects;
    for crash in 0..=effects {
        restore(&sim, &base, Some(crash));
        let _ = app.destroy(&options()).await;
        revive(&sim);
        let again = app.destroy(&options()).await;
        let world = sim.world();
        let problem = if let Err(error) = again {
            Some(format!("the next destroy failed: {error}"))
        } else if !world.cloud.is_empty() || !world.rows.is_empty() {
            Some(format!(
                "destroy left {} object(s) and {} record(s) behind",
                world.cloud.len(),
                world.rows.len()
            ))
        } else if !world.violations.is_empty() {
            Some(world.violations.join("; "))
        } else {
            None
        };
        if let Some(problem) = problem {
            findings.push((
                Kind::Convergence,
                finding(seed, steps, Some(crash), &spec, &Vec::new(), &problem),
            ));
        }
    }
    Explored {
        findings,
        edits,
        crash_points,
    }
}

/// Run every seed and fail with the findings of one kind, grouped so the
/// number of distinct problems is visible.
async fn explore(kind: Kind, cannot_read: bool) {
    let seeds: Vec<u64> = match std::env::var("SIM_SEED") {
        Ok(seed) => vec![seed.parse().expect("SIM_SEED is a number")],
        Err(_) => (1..=60).collect(),
    };
    let mut findings = Vec::new();
    let (mut edits, mut crash_points) = (0, 0);
    for seed in &seeds {
        let explored = run_seed(*seed, 6, cannot_read).await;
        edits += explored.edits;
        crash_points += explored.crash_points;
        findings.extend(
            explored
                .findings
                .into_iter()
                .filter(|(found, _)| *found == kind)
                .map(|(_, text)| text),
        );
    }
    println!(
        "explored {edits} edits and {crash_points} crash points over {} seeds",
        seeds.len()
    );
    assert!(
        crash_points > 1000 || seeds.len() == 1,
        "the simulation explored almost nothing"
    );
    if findings.is_empty() {
        return;
    }
    let mut kinds: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for finding in &findings {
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
        kinds.entry(group).or_insert((0, finding.clone())).0 += 1;
    }
    let mut report = format!(
        "{} finding(s) of {} kind(s) over {} seed(s)\n",
        findings.len(),
        kinds.len(),
        seeds.len()
    );
    for (count, first) in kinds.values() {
        report.push_str(&format!("\n[{count}x] {first}\n"));
    }
    panic!("{report}");
}

#[tokio::test]
async fn every_deploy_converges_wherever_the_previous_one_died() {
    explore(Kind::Convergence, false).await;
}

/// Known defect. The plan compares a resource against what it depends on
/// as it was before the deploy, so it can say "no change" for a resource
/// the deploy then updates, and "update" for one it leaves alone. A plan
/// must be what the deploy does.
#[tokio::test]
#[ignore = "known defect: the plan is a preview and can disagree with the deploy"]
async fn the_deploy_does_what_the_plan_said() {
    explore(Kind::Plan, false).await;
}

/// Known defect. A resource whose create was never confirmed can only be
/// deleted if the provider can find it again. A provider with no `read`
/// cannot, so a crash followed by a rollback leaves the object behind.
#[tokio::test]
#[ignore = "known defect: a provider that cannot look resources up leaks them after a crash and rollback"]
async fn a_provider_that_cannot_look_resources_up_still_leaks_nothing() {
    explore(Kind::Convergence, true).await;
}
