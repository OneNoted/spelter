// Seeded walks with stable physical names. Binding cycles need a provider
// with reservable names, and a saved deployment needs a closed document.
use super::*;
use spelter_engine::{ApproveAll, SavedPlan, Selection};
use std::collections::BTreeSet;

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
    /// Objects let go at an address: retained when their thing moved.
    releases: usize,
    /// Edits back to a released address: refused without adoption, then
    /// deployed with it.
    returns: usize,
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
    regional: bool,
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
        coverage.selections += 1;
        return vec![spec[i].id.clone()];
    }
    // A replacement in a reversible walk must not destroy a protected
    // object or intentionally leave an unmanaged generation on rollback.
    if rng.below(4) == 0 && replaceable && !spec[i].lifecycle.protect && !spec[i].lifecycle.retain {
        spec[i].region += 1;
        coverage.replacements += 1;
    }
    // The pretend cloud's regional address follows the logical ID, where a
    // real one keeps the naming ID through a move, so moves stay with the
    // names the engine makes.
    if rng.below(3) == 0 && !regional {
        let j = rng.below(spec.len());
        let target = &mut spec[j];
        target.lifecycle.former = Some(std::mem::replace(&mut target.id, format!("T{next}")));
        *next += 1;
        coverage.renames += 1;
    }
    // Binding cycles need names the engine can reserve.
    if rng.below(3) == 0 && !regional {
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
fn release_or_return(
    rng: &mut Rng,
    spec: &mut Spec,
    released: &BTreeSet<String>,
    coverage: &mut Coverage,
) {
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
        coverage.releases += 1;
    }
}

/// Addresses a deploy from `from` to `to` may let go: where a thing was,
/// when it moves and the document retains it.
fn releasable(from: &Spec, to: &Spec) -> impl Iterator<Item = String> {
    from.iter()
        .zip(to)
        .filter(|(old, new)| new.lifecycle.retain && address(old) != address(new))
        .map(|(old, _)| address(old))
        .collect::<Vec<_>>()
        .into_iter()
}

/// Whether deploying `spec` onto `durable` takes back an object the stack
/// let go, or starts where an earlier deploy began to: a thing, or a
/// generation a row holds, is at an address where the object is one no
/// row holds.
fn takes_back(durable: &Durable, spec: &Spec) -> bool {
    let held: BTreeSet<&str> = durable
        .rows
        .values()
        .flat_map(|row| {
            std::iter::once(row.current().instance())
                .chain(row.retired().iter().map(|old| old.instance()))
        })
        .collect();
    let regional =
        |id: &str, props: &Sealed| format!("{id}-{}", number(props.get("region")).unwrap());
    let named = durable.rows.values().flat_map(|row| {
        std::iter::once(regional(row.id(), &row.current().inputs().props)).chain(
            row.retired()
                .iter()
                .map(|old| regional(row.id(), old.props())),
        )
    });
    spec.iter().map(address).chain(named).any(|name| {
        durable
            .cloud
            .get(&name)
            .is_some_and(|object| !held.contains(object.instance.as_str()))
    })
}

/// Leave a deploy that takes back a released object out of the capture
/// the proof replays: the formal model has no adoption of a released
/// address, and refuses it.
fn capture_unless_taking_back(machine: &Machine, durable: &Durable, spec: &Spec) {
    machine.sim.world().uncaptured = takes_back(durable, spec);
}

/// A seeded walk. With regional names a thing's address follows its
/// region, so objects are also let go and returned to.
fn walk(seed: u64, naming: Naming, coverage: &mut Coverage) {
    let regional = naming == Naming::Region;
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
    // Every address the walk let go of so far, or may have, when a deploy
    // was stopped part way.
    let mut released = BTreeSet::new();
    for step in 0..8 {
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
            let include = if regional && rng.below(3) == 0 {
                release_or_return(&mut rng, &mut spec, &released, coverage);
                Vec::new()
            } else {
                change(&mut rng, &mut spec, &mut next, regional, coverage)
            };
            for (old, new) in before.iter_mut().zip(&spec) {
                // Undo a move at either side of the migration checkpoint.
                old.lifecycle.former = (old.id != new.id).then(|| new.id.clone());
            }
            include
        };
        let base = machine.snapshot();
        // Moving to an address where an object was let go takes it back,
        // which needs adoption.
        let returning = regional
            && before.iter().zip(&spec).any(|(old, new)| {
                address(old) != address(new) && base.cloud.contains_key(&address(new))
            });
        released.extend(releasable(&before, &spec));
        released.extend(releasable(&spec, &before));
        let mut doc = document(&spec);
        let mut engine = machine.engine();
        engine.options.selection = Selection::project(&mut doc, &include, &[]).unwrap();
        let wants_save = rng.below(10) == 0;
        // A saved plan cannot take anything over.
        let save = wants_save && !returning;
        let case = |point| {
            format!(
                "{naming:?} seed {seed}, step {step}, stop {point}, saved={save}, returning={returning}, selection={include:?}, before={:?}, after={:?}",
                document(&before).write(),
                document(&spec).write()
            )
        };
        if returning {
            machine.restore(&base, None);
            let refused = block_on(engine.deploy(&doc, &ApproveAll));
            assert!(refused.is_err(), "{} without adoption", case(0));
            assert_eq!(machine.sim.world().effects, 0, "{}", case(0));
            assert!(machine.snapshot() == base, "{} refused, yet wrote", case(0));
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
                let (deployment, receipt) =
                    block_on(engine.apply_saved(&plan, plan.digest(), false))?;
                plan.verify_receipt(&receipt)?;
                Ok(deployment)
            } else {
                block_on(engine.deploy(&doc, &ApproveAll))
            }
        };
        let check = |point| {
            machine
                .check_converged_releasing(&spec, &released)
                .unwrap_or_else(|e| panic!("{}: {e}", case(point)));
            let state = machine.snapshot();
            if !include.is_empty() {
                assert_eq!(state.outputs, base.outputs, "{}", case(point));
                for (id, row) in &base.rows {
                    if !doc.resources.iter().any(|r| r.id == *id) {
                        assert_eq!(&state.rows[id], row, "{}", case(point));
                    }
                }
            }
            for t in &spec {
                let name = &state.rows[&t.id].current().attrs().unwrap()["name"];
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
        if regional {
            capture_unless_taking_back(&machine, &base, &spec);
        }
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
        let effects = machine.sim.world().effects;
        assert!(effects > 0);
        coverage.edits += 1;
        for point in 0..effects {
            machine.restore(&base, Some(point));
            if regional {
                capture_unless_taking_back(&machine, &base, &spec);
            }
            assert!(
                apply().is_err() && machine.sim.world().dead,
                "{}",
                case(point)
            );
            let interrupted = machine.snapshot();
            machine.revive();
            if regional {
                capture_unless_taking_back(&machine, &interrupted, &spec);
            }
            apply().unwrap_or_else(|e| panic!("{} retry: {e}", case(point)));
            check(point);
            machine.restore(&interrupted, None);
            // A rollback may return to an address it let go.
            if regional {
                capture_unless_taking_back(&machine, &interrupted, &before);
            }
            let mut back = machine.engine();
            back.options.adopt = regional;
            block_on(back.deploy(&document(&before), &ApproveAll))
                .unwrap_or_else(|e| panic!("{} rollback: {e}", case(point)));
            machine
                .check_converged_releasing(&before, &released)
                .unwrap_or_else(|e| panic!("{} rollback: {e}", case(point)));
            coverage.crashes += 1;
        }
        machine.restore(&clean, None);
    }
}

#[test]
fn random_edits_combine_lifecycle_changes_cycles_selection_saved_plans_and_released_addresses() {
    for naming in [Naming::Engine, Naming::Region] {
        let mut coverage = Coverage::default();
        if let Ok(seed) = std::env::var("SIM_SEED") {
            walk(seed.parse().unwrap(), naming, &mut coverage);
        } else {
            for seed in 1..=24 {
                walk(seed, naming, &mut coverage);
            }
            let mut counts = vec![
                coverage.replacements,
                coverage.selections,
                coverage.retains,
                coverage.protects,
                coverage.saved,
            ];
            counts.extend(match naming {
                Naming::Region => [coverage.releases, coverage.returns],
                _ => [coverage.renames, coverage.cycles],
            });
            assert!(counts.into_iter().all(|count| count > 0), "{coverage:?}");
        }
        println!("Mixed {naming:?} {coverage:?}");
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
    machine.revive();
    let retry = machine.deploy(&original, &ApproveAll);
    assert_eq!(machine.snapshot().cloud, base.cloud);
    assert!(retry.is_err());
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
                    // Returning to a released regional name has its own
                    // regression above. Roll back while it is still named.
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
    assert!(refused > 0 && coverage.crashes > 400);
}
