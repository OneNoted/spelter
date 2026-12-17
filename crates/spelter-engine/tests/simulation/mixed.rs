// Seeded walks with stable physical names. Binding cycles need a provider
// with reservable names, and a saved deployment needs a closed document.
use super::*;
use spelter_engine::{ApproveAll, SavedPlan, Selection};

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
    if rng.below(3) == 0 {
        let j = rng.below(spec.len());
        let target = &mut spec[j];
        target.lifecycle.former = Some(std::mem::replace(&mut target.id, format!("T{next}")));
        *next += 1;
        coverage.renames += 1;
    }
    if rng.below(3) == 0 {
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

fn walk(seed: u64, coverage: &mut Coverage) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let machine = Machine::new(
        seed,
        Shape {
            naming: Naming::Engine,
            forecast: Forecast::Exact,
            faults: false,
            delete_first: false,
        },
    );
    let mut spec = Spec::new();
    let mut next = 0;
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
            let include = change(&mut rng, &mut spec, &mut next, coverage);
            for (old, new) in before.iter_mut().zip(&spec) {
                // Undo a move at either side of the migration checkpoint.
                old.lifecycle.former = (old.id != new.id).then(|| new.id.clone());
            }
            include
        };
        let base = machine.snapshot();
        let mut doc = document(&spec);
        let mut engine = machine.engine();
        engine.options.selection = Selection::project(&mut doc, &include, &[]).unwrap();
        let save = rng.below(10) == 0;
        let case = |point| {
            format!(
                "seed {seed}, step {step}, stop {point}, saved={save}, selection={include:?}, before={:?}, after={:?}",
                document(&before).write(),
                document(&spec).write()
            )
        };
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
                .check_converged(&spec)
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
            assert!(
                apply().is_err() && machine.sim.world().dead,
                "{}",
                case(point)
            );
            let interrupted = machine.snapshot();
            machine.revive();
            apply().unwrap_or_else(|e| panic!("{} retry: {e}", case(point)));
            check(point);
            machine.restore(&interrupted, None);
            machine
                .deploy(&before, &ApproveAll)
                .unwrap_or_else(|e| panic!("{} rollback: {e}", case(point)));
            machine
                .check_converged(&before)
                .unwrap_or_else(|e| panic!("{} rollback: {e}", case(point)));
            coverage.crashes += 1;
        }
        machine.restore(&clean, None);
    }
}

#[test]
fn random_edits_combine_lifecycle_changes_cycles_selection_and_saved_plans() {
    let mut coverage = Coverage::default();
    if let Ok(seed) = std::env::var("SIM_SEED") {
        walk(seed.parse().unwrap(), &mut coverage);
    } else {
        for seed in 1..=24 {
            walk(seed, &mut coverage);
        }
        assert!(
            [
                coverage.replacements,
                coverage.renames,
                coverage.cycles,
                coverage.selections,
                coverage.retains,
                coverage.protects,
                coverage.saved
            ]
            .into_iter()
            .all(|count| count > 0)
        );
    }
    println!("Mixed {coverage:?}");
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
#[ignore = "engine bug: a retry can silently reclaim a released physical address"]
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
