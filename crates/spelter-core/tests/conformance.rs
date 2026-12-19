//! Run by scripts/check proof. Feed the native model the actual Rust
//! requests. Compare the entire projected result, including illegal steps.
use serde_json::{Value, json};
use spelter_core::{Attempt, Inputs, OnRemoval, Recorded, Row, Transition, Tree, step};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

fn attempts(key: &str) -> Attempt {
    Attempt {
        version: 1,
        instance: key.into(),
        naming_id: None,
        provider: Default::default(),
        destination: Some("new".into()),
        secret_inputs: Default::default(),
        inputs: Inputs::default(),
        attrs: None,
        upstream: vec!["B".into()],
    }
}

fn changes() -> Vec<Transition> {
    use Transition::*;
    let mut ts = vec![
        Delete,
        Forget,
        Checkpoint { approval: None },
        Checkpoint {
            approval: Some("approved".into()),
        },
        Redirect {
            ids: Default::default(),
        },
        Redirect {
            ids: std::sync::Arc::new([("B".into(), "A".into())].into()),
        },
    ];
    for id in ["", "R", "Other/Ok", "bad//path", "å"] {
        ts.push(Rename { id: id.into() });
    }
    for kind in ["", "K", "Other"] {
        for version in 0..=2 {
            ts.push(Upgrade {
                kind: kind.into(),
                version,
                props: Tree::from(json!({"v":version})),
                links: vec![],
            });
        }
    }
    for key in ["a", "b", "c"] {
        ts.push(Drop {
            instance: key.into(),
        });
        for version in 0..=2 {
            ts.push(UpgradeRetired {
                instance: key.into(),
                version,
                props: Tree::from(json!({"n":1})),
            });
        }
    }
    for protect in [false, true] {
        let upstream = vec!["B".into(), "A".into(), "A".into()];
        ts.push(Update {
            upstream: upstream.clone(),
            protect,
        });
        for on_removal in [OnRemoval::Delete, OnRemoval::Retain, OnRemoval::Destroy] {
            ts.push(Create {
                default_provider: true,
                id: "R".into(),
                kind: "K".into(),
                origin: None,
                on_removal,
                protect,
                generation: attempts("a"),
            });
            ts.push(Confirm {
                recorded: Recorded::default(),
                access: Some(json!({})),
                inputs: Inputs::default(),
                encrypted_attrs: Some(vec![1]),
                attrs: Value::Null,
                upstream: upstream.clone(),
                on_removal,
                protect,
            });
            ts.push(Record {
                recorded: Recorded::default(),
                inputs: Inputs::default(),
                upstream: upstream.clone(),
                on_removal,
                protect,
            });
            for key in ["a", "b", "c"] {
                for delete_first in [false, true] {
                    ts.push(Resume {
                        delete_first,
                        generation: attempts(key),
                        on_removal,
                        protect,
                    });
                }
                ts.push(Recreate {
                    generation: attempts(key),
                    on_removal,
                    protect,
                });
                ts.push(Replace {
                    generation: attempts(key),
                    delete_first: protect,
                    on_removal,
                });
            }
            let a = attempts("a");
            for generation in [
                Attempt {
                    naming_id: Some("Other".into()),
                    ..a.clone()
                },
                Attempt {
                    attrs: Some(Value::Null),
                    ..a.clone()
                },
                Attempt {
                    provider: spelter_core::ProviderConfig {
                        local: true,
                        name: None,
                    },
                    ..a
                },
            ] {
                ts.push(Recreate {
                    generation,
                    on_removal,
                    protect,
                });
            }
        }
    }
    ts
}

fn enumerate() -> usize {
    let ts = changes();
    let mut count = 0;
    let mut cross = |row: Option<&Row>| {
        for t in &ts {
            let _ = step(row, t.clone());
            count += 1;
        }
    };
    cross(None);
    // Canonical instance names up to renaming. Include structurally valid
    // but unreachable status/policy/cleanup combinations to exercise guards.
    for status in [
        json!("live"),
        json!({"pending":"create"}),
        json!({"pending":"update"}),
        json!({"pending":"replace"}),
        json!({"pending":"delete"}),
    ] {
        // The wire flags encode three policies. Retain and destroy are exclusive.
        for bits in 0..8 {
            if bits & 1 != 0 && bits & 4 != 0 {
                continue;
            }
            for len in 0..=2 {
                for flags in 0..(1 << len) {
                    let retired = (0..len)
                        .map(|i| {
                            json!({
                                "version":1,"instance":(["b","c"][i]),"props":{},"upstream":["B","A"],
                                "delete_first":flags & (1<<i) != 0
                            })
                        })
                        .collect::<Vec<_>>();
                    let row: Row = serde_json::from_value(json!({
                        "id":"R","type":"K","approval":"old","status":status,
                        "retain":bits & 1 != 0,"protect":bits & 2 != 0,"destroy":bits & 4 != 0,
                        "current":{"instance":"a","version":1,"inputs":{"props":{}},
                          "attrs":{"id":1},"upstream":["B"],"access":true,"encrypted_attrs":[5]},
                        "retired":retired
                    }))
                    .unwrap();
                    cross(Some(&row));
                }
            }
        }
    }
    count
}

fn replay(exe: &Path, lines: &[String]) {
    let mut child = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = BufWriter::new(child.stdin.take().unwrap());
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            for l in lines {
                writeln!(input, "{}", l.split_once('\t').unwrap().0).unwrap();
            }
            input.flush().unwrap();
        });
        // Drain stdout before reporting the first disagreement. Otherwise
        // a writer blocked on a full pipe could keep the scope alive.
        let mut mismatch = None;
        for line in lines {
            let (request, expected) = line.split_once('\t').unwrap();
            let response = output.next().unwrap().unwrap();
            if response != expected && mismatch.is_none() {
                let parse = |s: &str| serde_json::from_str::<Value>(s).unwrap();
                if parse(&response) != parse(expected) {
                    mismatch = Some(format!(
                        "request {request}\nRust {expected}\nLean {response}"
                    ));
                }
            }
        }
        assert!(output.next().is_none());
        if let Some(error) = mismatch {
            panic!("{error}");
        }
    });
    assert!(child.wait().unwrap().success());
}

#[test]
#[ignore = "scripts/check proof builds the pinned native model and supplies recorded inputs"]
fn agrees_with_lean() {
    let dir = std::env::var_os("SPELTER_PROOF").unwrap();
    let dir = Path::new(&dir);
    let exe = dir.join("replay");
    let read = |name| {
        let file = File::open(dir.join(name)).unwrap();
        let lines: Vec<_> = BufReader::new(file).lines().map(Result::unwrap).collect();
        assert!(!lines.is_empty());
        lines
    };
    let mut cases = BTreeSet::new();
    for file in ["core", "lifecycle", "simulation"] {
        cases.extend(read(file));
    }
    let recorded: Vec<_> = cases.into_iter().collect();
    replay(&exe, &recorded);
    println!("{} distinct recorded triples", recorded.len());
    let events = read("events");
    replay(&exe, &events);
    let mut traces = 0;
    let mut empty = 0;
    let mut probes = 0;
    for line in &events {
        let run: Value = serde_json::from_str(line.split_once('\t').unwrap().0).unwrap();
        let streams = run["traces"].as_array().unwrap();
        traces += streams.len();
        probes += usize::from(run["probe"].as_bool().unwrap());
        empty += usize::from(streams.iter().all(|s| s[1].as_array().unwrap().is_empty()));
    }
    println!(
        "{} deployments and repairs, {probes} lock probes, {empty} runs without lifecycle writes, {traces} per-resource traces",
        events.len() - probes
    );
    let n = enumerate();
    let rows = read("enumerated");
    assert_eq!(n, rows.len());
    replay(&exe, &rows);
    println!("{n} enumerated triples");
    let start = Instant::now();
    replay(&exe, &rows[..10_000]);
    println!(
        "10,000 native calls with JSON and comparison in {:?}",
        start.elapsed()
    );
}
