// Seeded walks with stable physical names. Binding cycles need a provider
// with reservable names, and a saved deployment needs a closed document.
use super::*;
use spelter_engine::{ApproveAll, SavedPlan, Selection};
use std::collections::BTreeSet;

// Keep the original move-only seeds as well. Drawing a rename changes
// every subsequent random edit and would otherwise lose those cases.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Walk {
    Engine,
    Moves,
    Region,
}

#[derive(Default, Debug)]
struct Coverage {
    edits: usize,
    crashes: usize,
    replacements: usize,
    renames: usize,
    cycles: usize,
    selections: usize,
    retains: usize,
    protects: usize,
    saved: usize,
    releases: usize,
    removals: usize,
    returns: usize,
    moved_back: usize,
    reintroduced: usize,
    after_rename: usize,
    partial_returns: usize,
    retry_refusals: usize,
    rollback_refusals: usize,
    retries_without_adoption: usize,
    rollbacks_without_adoption: usize,
    deploys: usize,
}

fn change_policy(t: &mut ThingSpec, retain: bool, coverage: &mut Coverage) {
    if retain {
        t.lifecycle.retain = !t.lifecycle.retain;
        t.lifecycle.protect = false;
        coverage.retains += 1;
    } else {
        t.lifecycle.protect = !t.lifecycle.protect;
        t.lifecycle.retain = false;
        coverage.protects += 1;
    }
}

// Compose edits on the same live graph. A partial deploy can change size
// and policy, but cannot move IDs or detach unselected consumers.
fn change(
    rng: &mut Rng,
    spec: &mut Spec,
    next: &mut usize,
    walk: Walk,
    coverage: &mut Coverage,
) -> Vec<String> {
    for thing in spec.iter_mut() {
        thing.lifecycle.former = None;
    }
    let i = rng.below(spec.len());
    let replaceable = !spec[i].lifecycle.protect && !spec[i].lifecycle.retain;
    if rng.below(3) == 0 {
        change_policy(&mut spec[i], rng.below(2) == 0, coverage);
    } else {
        spec[i].size += 1;
    }
    if rng.below(4) == 0 {
        return vec![spec[i].id.clone()];
    }
    // A replacement in a reversible walk must not destroy a protected
    // object or intentionally leave an unmanaged generation on rollback.
    if rng.below(4) == 0 && replaceable && !spec[i].lifecycle.protect && !spec[i].lifecycle.retain {
        spec[i].region += 1;
    }
    if rng.below(3) == 0 && walk != Walk::Moves {
        let j = rng.below(spec.len());
        let target = &mut spec[j];
        target.lifecycle.former = Some(std::mem::replace(&mut target.id, format!("T{next}")));
        *next += 1;
    }
    // Binding cycles need names the engine can reserve.
    if rng.below(3) == 0 && walk == Walk::Engine {
        // Form, rewire or break a cycle. Labels can add other members.
        if let Some(j) = spec[i].lifecycle.peer.take() {
            spec[j].lifecycle.peer = None;
        } else {
            let j = (i + 1 + rng.below(spec.len() - 1)) % spec.len();
            if let Some(k) = spec[j].lifecycle.peer.replace(i) {
                spec[k].lifecycle.peer = None;
            }
            spec[i].lifecycle.peer = Some(j);
        }
        coverage.cycles += 1;
    }
    Vec::new()
}

/// Where a thing's object is under regional names.
fn address(thing: &ThingSpec) -> String {
    format!("{}-{}", thing.id, thing.region)
}

/// Let a thing's object go by retaining it while the thing moves to
/// another region, or move a thing back to an address where an object of
/// it was let go, retaining or not what it has now.
fn release_or_return(rng: &mut Rng, spec: &mut Spec, released: &BTreeSet<String>) {
    for thing in spec.iter_mut() {
        thing.lifecycle.former = None;
    }
    // The regions each thing was let go in, other than where it is.
    let back = |thing: &ThingSpec| -> Vec<u64> {
        released
            .iter()
            .filter_map(|name| {
                let (id, region) = name.rsplit_once('-')?;
                (id == thing.id).then(|| region.parse().ok()).flatten()
            })
            .filter(|region| *region != thing.region)
            .collect()
    };
    let returnable: Vec<usize> = (0..spec.len())
        .filter(|i| !spec[*i].lifecycle.protect && !back(&spec[*i]).is_empty())
        .collect();
    if !returnable.is_empty() && rng.below(3) != 0 {
        let i = returnable[rng.below(returnable.len())];
        let regions = back(&spec[i]);
        spec[i].region = regions[rng.below(regions.len())];
        spec[i].lifecycle.retain = rng.below(2) == 0;
        return;
    }
    let i = rng.below(spec.len());
    let thing = &mut spec[i];
    if !thing.lifecycle.protect {
        thing.lifecycle.retain = true;
        thing.region += 1 + rng.below(2) as u64;
    }
}

// A leaf has no unselected consumers. Remove it and put it back, then
// move it between two renames. The generation keeps its naming ID across
// each rename, but a fresh generation uses the ID in the new program.
fn return_edits(step: usize, rng: &mut Rng, spec: &mut Spec, leaf: &ThingSpec) -> Vec<String> {
    for thing in spec.iter_mut() {
        thing.lifecycle.former = None;
    }
    match step {
        8 | 10 => spec.push(leaf.clone()),
        9 => {
            spec.pop().unwrap();
        }
        11 | 13 => {
            let t = spec.last_mut().unwrap();
            let id = if step == 11 {
                format!("{}Moved", leaf.id)
            } else {
                leaf.id.clone()
            };
            t.lifecycle.former = Some(std::mem::replace(&mut t.id, id));
        }
        12 => spec.last_mut().unwrap().region += 1 + rng.below(3) as u64,
        14 => {
            let t = spec.last_mut().unwrap();
            t.region = leaf.region;
            t.lifecycle.retain = rng.below(2) == 0;
            return vec![t.id.clone()];
        }
        _ => unreachable!(),
    }
    Vec::new()
}

fn adoption_refused(machine: &Machine, base: &Durable, error: Error, case: &str) {
    assert_eq!(
        error.kind(),
        spelter_core::ErrorKind::Invalid,
        "{case}: {error}"
    );
    assert!(
        error
            .message()
            .contains("kept by an earlier deploy or destroy")
            // The engine names no command line: it says a deploy that
            // allows adoption takes the object back.
            && error.message().contains("allowing adoption"),
        "{case}: {error}"
    );
    assert_eq!(machine.sim.world().effects, 0, "{case}: {error}");
    assert!(machine.snapshot() == *base, "{case} refused, yet wrote");
}

// Run both alternatives from the very same crash snapshot. A successful
// retry may release more objects, but may not even temporarily write one
// that was already released.
fn without_adoption(
    machine: &Machine,
    base: &Durable,
    doc: &Document,
    selection: Option<Selection>,
    case: &str,
) -> bool {
    machine.restore(base, None);
    let mut engine = machine.engine();
    engine.options.selection = selection;
    if let Err(e) = block_on(machine.deploy_document(&engine, doc, &ApproveAll)) {
        adoption_refused(machine, base, e, case);
        return false;
    }
    let world = machine.sim.world();
    assert!(
        world.touched.is_empty(),
        "{case}: touched {:?}",
        world.touched
    );
    for address in &base.released {
        assert_eq!(
            world.durable.cloud.get(address),
            base.cloud.get(address),
            "{case}"
        );
        assert!(world.durable.released.contains(address), "{case}");
    }
    true
}

/// A seeded walk. With regional names a thing's address follows its
/// region, so objects are also let go and returned to.
fn walk(seed: u64, walk: Walk, coverage: &mut Coverage) {
    let regional = walk != Walk::Engine;
    let naming = if regional {
        Naming::Region
    } else {
        Naming::Engine
    };
    let start = coverage.deploys;
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let machine = Machine::new(
        seed,
        Shape {
            naming,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
    );
    let mut spec = Spec::new();
    let mut next = 0;
    let mut leaf = data(seed % 3).pop().unwrap();
    leaf.lifecycle.retain = true;
    let mut visited = BTreeSet::new();
    for step in 0..if walk == Walk::Region { 15 } else { 8 } {
        let base = machine.snapshot();
        let mut before = spec.clone();
        let include = if spec.is_empty() {
            let count = 3 + rng.below(4);
            while spec.len() < count {
                edit(&mut rng, &mut spec, &mut next);
            }
            // The original generator also makes program callbacks. In this
            // walk a later save or cycle must be able to resolve every edge.
            for thing in &mut spec {
                if let Uses::SizeOf(index) = thing.uses {
                    thing.uses = Uses::NameOf(index);
                }
            }
            Vec::new()
        } else {
            let include = if step >= 8 {
                return_edits(step, &mut rng, &mut spec, &leaf)
            } else if regional && rng.below(3) == 0 {
                let candidates = if walk == Walk::Moves {
                    &visited
                } else {
                    &base.released
                };
                release_or_return(&mut rng, &mut spec, candidates);
                Vec::new()
            } else {
                change(&mut rng, &mut spec, &mut next, walk, coverage)
            };
            for (old, new) in before.iter_mut().zip(&spec) {
                // Undo a move at either side of the migration checkpoint.
                old.lifecycle.former = (old.id != new.id).then(|| new.id.clone());
                coverage.renames += usize::from(old.id != new.id);
                coverage.replacements += usize::from(old.region != new.region);
                // The move-only generator samples every address a forward
                // edit or its rollback could release. Verification always
                // uses the actual cloud, independent of this candidate set.
                if walk == Walk::Moves && old.region != new.region {
                    if new.lifecycle.retain {
                        visited.insert(address(old));
                    }
                    if old.lifecycle.retain {
                        visited.insert(address(new));
                    }
                }
            }
            include
        };
        coverage.selections += usize::from(!include.is_empty());
        let mut released = base.released.clone();
        let mut returned = BTreeSet::new();
        // Predict releases from the document and physical names in the
        // previous deployment, independently of the checkpoint observer.
        if regional {
            for (i, t) in spec.iter().enumerate() {
                let prior = before.get(i);
                let moved = prior.is_some_and(|old| old.region != t.region);
                if moved && t.lifecycle.retain {
                    let old = &base.rows[&prior.unwrap().id];
                    released.insert(
                        old.current().attrs().unwrap()["name"]
                            .as_str()
                            .unwrap()
                            .into(),
                    );
                }
                if (moved || prior.is_none()) && base.released.contains(&address(t)) {
                    returned.insert(address(t));
                    if let Some(old) = prior {
                        coverage.moved_back += 1;
                        coverage.after_rename +=
                            usize::from(base.rows[&old.id].current().naming_id().is_some());
                    } else {
                        coverage.reintroduced += 1;
                    }
                }
            }
            for old in before.iter().skip(spec.len()) {
                assert!(old.lifecycle.retain);
                coverage.removals += 1;
                released.insert(
                    base.rows[&old.id].current().attrs().unwrap()["name"]
                        .as_str()
                        .unwrap()
                        .into(),
                );
            }
        }
        let returning = !returned.is_empty();
        let mut doc = document(&spec);
        let mut engine = machine.engine();
        engine.options.selection = Selection::project(&mut doc, &include, &[]).unwrap();
        let wants_save = rng.below(10) == 0;
        // A saved plan cannot take anything over.
        let save = wants_save && !returning;
        let case = |point| {
            format!(
                "{walk:?} seed {seed}, step {step}, stop {point}, saved={save}, returning={returning}, selection={include:?}, before={:?}, after={:?}",
                document(&before).write(),
                document(&spec).write()
            )
        };
        if returning {
            machine.restore(&base, None);
            let err = block_on(machine.deploy_document(&engine, &doc, &ApproveAll))
                .err()
                .unwrap_or_else(|| panic!("{} returned without adoption", case(0)));
            adoption_refused(&machine, &base, err, &case(0));
            coverage.deploys += 1;
            coverage.partial_returns +=
                usize::from(!include.is_empty() && doc.resources.len() < spec.len());
            coverage.returns += 1;
        }
        engine.options.adopt = regional;
        if returning && wants_save {
            let refused = block_on(engine.save(&doc)).map(drop).unwrap_err();
            assert!(
                refused.to_string().contains("ownership transfer"),
                "{}: {refused}",
                case(0)
            );
            machine.restore(&base, None);
        }
        let saved = save.then(|| {
            coverage.saved += 1;
            let (_, review) =
                block_on(engine.save(&doc)).unwrap_or_else(|e| panic!("{} save: {e}", case(0)));
            serde_json::to_value(review).unwrap()
        });
        let apply = || -> Result<Deployment> {
            if let Some(bytes) = &saved {
                let plan = SavedPlan::read(bytes.clone())?;
                machine.sim.world().permission =
                    protocol::Permission::new(engine.options.adopt, &doc);
                let (deployment, receipt) =
                    block_on(engine.apply_saved(&plan, plan.digest(), false))?;
                plan.verify_receipt(&receipt)?;
                Ok(deployment)
            } else {
                block_on(machine.deploy_document(&engine, &doc, &ApproveAll))
            }
        };
        let check = |point| {
            machine
                .check_converged_releasing(&spec, &released)
                .unwrap_or_else(|e| panic!("{}: {e}", case(point)));
            let state = machine.snapshot();
            assert_eq!(
                state.released,
                released.difference(&returned).cloned().collect(),
                "{}",
                case(point)
            );
            for (old, new) in before.iter().zip(&spec) {
                if old.id != new.id && old.region == new.region {
                    let prior = base.rows[&old.id].current();
                    let now = state.rows[&new.id].current();
                    assert_eq!(prior.instance(), now.instance(), "{}", case(point));
                    assert_eq!(
                        prior.attrs().unwrap()["name"],
                        now.attrs().unwrap()["name"],
                        "{}",
                        case(point)
                    );
                }
            }
            for name in base.released.difference(&returned) {
                assert_eq!(state.cloud[name], base.cloud[name], "{}", case(point));
            }
            if !include.is_empty() {
                assert_eq!(state.outputs, base.outputs, "{}", case(point));
                for (id, row) in &base.rows {
                    if !doc.resources.iter().any(|r| r.id == *id) {
                        assert_eq!(&state.rows[id], row, "{}", case(point));
                    }
                }
            }
            for t in &spec {
                // Partial deploys preserve the entire previous output map,
                // even when a selected producer now has a different name.
                let published = if include.is_empty() { &state } else { &base };
                let name = &published.rows[&t.id].current().attrs().unwrap()["name"];
                assert_eq!(
                    state
                        .outputs
                        .as_ref()
                        .unwrap()
                        .get(&t.id)
                        .and_then(Tree::as_str),
                    name.as_str(),
                    "{}",
                    case(point)
                );
            }
            let plan = machine
                .plan(&spec)
                .unwrap_or_else(|e| panic!("{} replan: {e}", case(point)));
            assert!(plan.is_noop(), "{}: {plan}", case(point));
        };
        machine.restore(&base, None);
        let plan = block_on(engine.plan(&doc)).unwrap_or_else(|e| panic!("{} plan: {e}", case(0)));
        let deployment = apply().unwrap_or_else(|e| panic!("{} clean: {e}", case(0)));
        for change in &plan.changes {
            let did = deployment.action(&change.id);
            assert!(
                kept(change, did, false),
                "{} planned {change:?}, got {did:?}",
                case(0)
            );
        }
        check(0);
        let clean = machine.snapshot();
        assert_eq!(machine.sim.world().touched, returned, "{}", case(0));
        coverage.releases += clean.released.difference(&base.released).count();
        coverage.deploys += 1;
        let effects = machine.sim.world().effects;
        assert!(effects > 0 || plan.is_noop());
        coverage.edits += 1;
        for point in 0..effects {
            machine.restore(&base, Some(point));
            assert!(
                apply().is_err() && machine.sim.world().dead,
                "{}",
                case(point)
            );
            let interrupted = machine.snapshot();
            assert!(machine.sim.world().violations.is_empty(), "{}", case(point));
            machine.revive();
            apply().unwrap_or_else(|e| panic!("{} retry: {e}", case(point)));
            check(point);
            coverage.deploys += 3;
            // A rollback can release a newly created generation, or
            // restore a retirement. Count only the former as an exception.
            let mut rollback = released.clone();
            for row in interrupted.rows.values() {
                if before.iter().any(|t| {
                    t.lifecycle.retain
                        && (t.id == row.id() || t.lifecycle.former.as_deref() == Some(row.id()))
                }) || (!before.iter().any(|t| t.id == row.id()) && row.retain())
                {
                    for (key, obj) in &interrupted.cloud {
                        if names(row, &obj.instance) {
                            rollback.insert(key.clone());
                        }
                    }
                }
            }
            let previous = document(&before);
            if regional {
                coverage.deploys += 2;
                coverage.retries_without_adoption += 1;
                if without_adoption(
                    &machine,
                    &interrupted,
                    &doc,
                    engine.options.selection.clone(),
                    &case(point),
                ) {
                    check(point);
                } else {
                    coverage.retry_refusals += 1;
                }
                coverage.rollbacks_without_adoption += 1;
                if without_adoption(&machine, &interrupted, &previous, None, &case(point)) {
                    machine
                        .check_converged_releasing(&before, &rollback)
                        .unwrap_or_else(|e| {
                            panic!("{} rollback without adoption: {e}", case(point))
                        });
                } else {
                    coverage.rollback_refusals += 1;
                }
            }
            machine.restore(&interrupted, None);
            let mut back = machine.engine();
            back.options.adopt = regional;
            block_on(machine.deploy_document(&back, &previous, &ApproveAll))
                .unwrap_or_else(|e| panic!("{} rollback: {e}", case(point)));
            machine
                .check_converged_releasing(&before, &rollback)
                .unwrap_or_else(|e| panic!("{} rollback: {e}", case(point)));
            coverage.crashes += 1;
        }
        machine.restore(&clean, None);
    }
    let world = machine.sim.world();
    assert_eq!(coverage.deploys - start, world.locks);
    if std::env::var_os("SPELTER_EVENTS").is_some() {
        assert_eq!(world.captured, world.locks);
    }
}

#[test]
fn random_edits_combine_lifecycle_changes_cycles_selection_saved_plans_and_released_addresses() {
    for kind in [Walk::Engine, Walk::Moves, Walk::Region] {
        let mut coverage = Coverage::default();
        if let Ok(seed) = std::env::var("SIM_SEED") {
            walk(seed.parse().unwrap(), kind, &mut coverage);
        } else {
            for seed in 1..=24 {
                walk(seed, kind, &mut coverage);
            }
            let mut counts = vec![
                coverage.replacements,
                coverage.selections,
                coverage.retains,
                coverage.protects,
                coverage.saved,
                coverage.edits,
                coverage.crashes,
            ];
            if kind != Walk::Moves {
                counts.push(coverage.renames);
            }
            if kind == Walk::Region {
                counts.extend([
                    coverage.removals,
                    coverage.reintroduced,
                    coverage.after_rename,
                    coverage.partial_returns,
                ]);
                assert_eq!(coverage.removals, coverage.reintroduced);
            }
            if kind != Walk::Engine {
                counts.extend([
                    coverage.releases,
                    coverage.returns,
                    coverage.moved_back,
                    coverage.retry_refusals,
                    coverage.rollback_refusals,
                ]);
                assert_eq!(
                    coverage.returns,
                    coverage.reintroduced + coverage.moved_back
                );
                assert_eq!(coverage.crashes, coverage.retries_without_adoption);
                assert_eq!(coverage.crashes, coverage.rollbacks_without_adoption);
            } else {
                counts.push(coverage.cycles);
            }
            assert!(counts.into_iter().all(|count| count > 0), "{coverage:?}");
        }
        println!("Mixed {kind:?} {coverage:?}");
    }
}

fn data(region: u64) -> Spec {
    vec![ThingSpec {
        id: "Data".into(),
        region,
        size: 1,
        uses: Uses::Nothing,
        lifecycle: Lifecycle::default(),
    }]
}

#[test]
fn destroy_then_redeploy_checks_both_sources_of_adoption_and_all_removal_policies() {
    use spelter_core::OnRemoval;
    let machine = Machine::new(
        1,
        Shape {
            naming: Naming::Region,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
    );
    let mut doc = document(&data(1));
    doc.resources[0].on_removal = OnRemoval::Retain;
    let mut engine = machine.engine();
    block_on(machine.deploy_document(&engine, &doc, &ApproveAll)).unwrap();
    let original = machine.snapshot();
    block_on(engine.destroy("sim", "sim", &ApproveAll)).unwrap();
    let released = machine.snapshot();
    assert!(released.rows.is_empty());
    assert_eq!(released.cloud, original.cloud);
    assert!(released.released.contains("Data-1"));

    for (global, local) in [(true, false), (false, true)] {
        for policy in [OnRemoval::Delete, OnRemoval::Destroy] {
            machine.restore(&released, None);
            doc.resources[0].on_removal = policy;
            doc.resources[0].adopt = Some(local);
            engine.options.adopt = global;
            block_on(machine.deploy_document(&engine, &doc, &ApproveAll)).unwrap();
            let live = machine.snapshot();
            assert_eq!(live.rows["Data"].on_removal(), policy);
            assert_eq!(
                live.rows["Data"].current().instance(),
                live.cloud["Data-1"].instance
            );
            assert!(live.released.is_empty());
            block_on(engine.destroy("sim", "sim", &ApproveAll)).unwrap();
            let world = machine.sim.world();
            assert!(world.violations.is_empty());
            assert!(world.durable.cloud.is_empty() && world.durable.rows.is_empty());
            assert_eq!(world.trace.iter().filter(|&&e| e == "delete").count(), 1);
        }
    }

    // A crash after reservation leaves the released object in place.
    // Even Destroy must abandon the empty attempt, without deleting it.
    machine.restore(&released, Some(1));
    doc.resources[0].on_removal = OnRemoval::Destroy;
    doc.resources[0].adopt = None;
    engine.options.adopt = true;
    assert!(block_on(machine.deploy_document(&engine, &doc, &ApproveAll)).is_err());
    let crash = machine.snapshot();
    assert!(machine.sim.world().dead);
    assert!(crash.rows["Data"].current().attrs().is_none());
    assert_eq!(crash.cloud, released.cloud);
    machine.restore(&crash, None);
    engine.options.adopt = false;
    let err = block_on(machine.deploy_document(&engine, &doc, &ApproveAll))
        .err()
        .unwrap();
    adoption_refused(&machine, &crash, err, "retry after reserving a release");
    block_on(engine.destroy("sim", "sim", &ApproveAll)).unwrap();
    let world = machine.sim.world();
    assert!(world.touched.is_empty());
    assert!(!world.trace.contains(&"delete"));
    assert!(world.durable == released);
}

// Two identical clouds, both missing the consumer's row. Only a
// retained Forget should excuse the dangling reference at deletion.
#[test]
fn deletion_counts_lost_consumers_but_not_released_ones() {
    let machine = Machine::new(
        1,
        Shape {
            naming: Naming::Region,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
    );
    let mut spec = data(1);
    let mut client = spec[0].clone();
    client.id = "Client".into();
    client.uses = Uses::NameOf(0);
    client.lifecycle.retain = true;
    spec.push(client);
    machine.deploy(&spec, &ApproveAll).unwrap();
    let mut lost = machine.snapshot();
    lost.rows.remove("Client");
    assert_eq!(lost.pointing_at("Data-1"), ["Client-1"]);
    spec.pop();
    machine.deploy(&spec, &ApproveAll).unwrap();
    let released = machine.snapshot();
    assert_eq!(lost.cloud, released.cloud);
    assert_eq!(lost.rows, released.rows);
    assert!(released.pointing_at("Data-1").is_empty());
}

#[test]
fn returning_to_a_released_address_should_require_adoption() {
    let machine = Machine::new(
        72,
        Shape {
            naming: Naming::Region,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: true,
        },
    );
    let original = data(1);
    machine.deploy(&original, &ApproveAll).unwrap();
    let mut next = data(2);
    next[0].lifecycle.retain = true;
    // Save intent, drop the retained row, crash before applying the successor.
    let base = machine.snapshot();
    machine.restore(&base, Some(2));
    assert!(machine.deploy(&next, &ApproveAll).is_err());
    let crash = machine.snapshot();
    assert!(machine.sim.world().dead);
    assert!(crash.rows["Data"].retired().is_empty());
    assert_eq!(crash.cloud, base.cloud);
    machine.restore(&crash, None);
    let retry = machine.deploy(&original, &ApproveAll).err().unwrap();
    adoption_refused(&machine, &crash, retry, "delete-first rollback");
}

// Branch from each crash on a seeded walk. Don't restore the clean state
// until every retry has run against the exact interrupted cloud and rows.
#[test]
fn edit_the_replacement_and_its_policies_before_retrying_a_physical_name() {
    let mut coverage = Coverage::default();
    let mut refused = 0;
    for (naming, delete_first) in [
        (Naming::Fixed, true),
        (Naming::Region, true),
        (Naming::Region, false),
    ] {
        for seed in 1..=8 {
            let machine = Machine::new(
                seed,
                Shape {
                    naming,
                    forecast: Forecast::Exact,
                    faults: false,
                    delete_first,
                },
            );
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut before = data(1);
            machine.deploy(&before, &ApproveAll).unwrap();
            for _ in 0..4 {
                let base = machine.snapshot();
                let mut after = data(before[0].region + 1 + rng.next() % 8);
                after[0].lifecycle.retain = naming == Naming::Region && rng.below(2) == 0;
                machine.restore(&base, None);
                machine.deploy(&after, &ApproveAll).unwrap();
                let clean = machine.snapshot();
                let count = machine.sim.world().effects;
                for stop in 0..count {
                    machine.restore(&base, Some(stop));
                    assert!(machine.deploy(&after, &ApproveAll).is_err());
                    assert!(machine.sim.world().dead);
                    coverage.crashes += 1;
                    let crash = machine.snapshot();
                    let row = &crash.rows["Data"];
                    // Also retry a rollback that would take back the
                    // released predecessor. Keep the random policy edits
                    // below on their original sequence of named targets.
                    let original = address(&before[0]);
                    if crash.released.contains(&original) {
                        machine.restore(&crash, None);
                        let refused = machine.deploy(&before, &ApproveAll).err().unwrap();
                        adoption_refused(&machine, &crash, refused, "released predecessor");
                        let mut engine = machine.engine();
                        engine.options.adopt = true;
                        block_on(machine.deploy_document(&engine, &document(&before), &ApproveAll))
                            .unwrap();
                        let world = machine.sim.world();
                        assert!(world.violations.is_empty());
                        assert!(world.touched.contains(&original));
                        assert!(!world.durable.released.contains(&original));
                        assert_eq!(
                            world.durable.cloud[&original].instance,
                            world.durable.rows["Data"].current().instance()
                        );
                        coverage.returns += 1;
                    }
                    let mut targets = vec![after[0].region, after[0].region + 1 + rng.next() % 5];
                    if naming == Naming::Fixed
                        || row
                            .retired()
                            .iter()
                            .any(|o| o.instance() == base.rows["Data"].current().instance())
                    {
                        targets.push(before[0].region);
                    }
                    for region in targets {
                        for (retain, protect) in [(false, false), (true, false), (false, true)] {
                            let mut retry = data(region);
                            retry[0].lifecycle.retain = retain;
                            retry[0].lifecycle.protect = protect;
                            retry[0].size = 1 + rng.next() % 6;
                            coverage.edits += 1;
                            coverage.retains += usize::from(retain != after[0].lifecycle.retain);
                            coverage.protects += usize::from(protect);
                            coverage.replacements += usize::from(region != after[0].region);
                            machine.restore(&crash, None);
                            let result = machine.deploy(&retry, &ApproveAll);
                            let now = machine.snapshot();
                            let current =
                                number(row.current().inputs().props.get("region")).unwrap();
                            let pending = row.status() != Status::Live;
                            let replacing =
                                current != region && (!pending || naming != Naming::Fixed);
                            let sharing = naming == Naming::Fixed
                                && (replacing || row.retired().iter().any(|o| o.delete_first()));
                            let conflict = (protect && replacing) || (sharing && retain);
                            let case = format!(
                                "{naming:?} first={delete_first} seed={seed} stop={stop} {current}->{region} retain={retain} protect={protect}"
                            );
                            if conflict {
                                assert!(result.is_err(), "{case}");
                                assert_eq!(machine.sim.world().effects, 0, "{case}");
                                refused += 1;
                                continue;
                            }
                            result.unwrap_or_else(|e| panic!("{case}: {e}"));
                            let saved = &now.rows["Data"];
                            assert_eq!(saved.status(), Status::Live, "{case}");
                            assert!(saved.retired().is_empty(), "{case}");
                            assert_eq!(
                                (saved.retain(), saved.protect()),
                                (retain, protect),
                                "{case}"
                            );
                            let name = saved.current().attrs().unwrap()["name"].as_str().unwrap();
                            let live = &now.cloud[name];
                            assert_eq!(live.instance, saved.current().instance(), "{case}");
                            assert_eq!((live.region, live.size), (region, retry[0].size), "{case}");
                            let mut expected = crash.cloud.clone();
                            expected.retain(|_, o| {
                                retain
                                    || (row.current().instance() != o.instance
                                        && !row
                                            .retired()
                                            .iter()
                                            .any(|x| x.instance() == o.instance))
                            });
                            if let Some(old) = expected.insert(name.into(), live.clone()) {
                                assert_eq!(old.instance, live.instance, "{case}");
                            }
                            assert_eq!(now.cloud, expected, "{case}");
                            assert!(machine.sim.world().violations.is_empty(), "{case}");
                        }
                    }
                }
                machine.restore(&clean, None);
                before = after;
            }
        }
    }
    println!("Physical names {coverage:?}, {refused} refusals before writes");
    assert!(refused > 0 && coverage.crashes > 400 && coverage.returns > 0);
}
