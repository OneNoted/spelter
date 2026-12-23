use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn agents_can_discover_flags_and_tell_changed_unchanged_and_failed_plans_apart() {
    let root = tempfile::tempdir().unwrap();
    let run = |args: &[&str], code| {
        let out = Command::new(env!("CARGO_BIN_EXE_files"))
            .current_dir(root.path())
            .env("SPELTER_DIR", "state")
            .env_remove("SPELTER_FUNCTION")
            .args(["--stage", "check"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
        let bytes = if code == 1 { &out.stderr } else { &out.stdout };
        spelter::serde_json::from_slice::<spelter::serde_json::Value>(bytes).unwrap()
    };
    let error = |args: &[&str]| {
        run(args, 1)["error"]["message"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let help = run(&["commands"], 0);
    let apply = &help["commands"]["apply"]["options"];
    assert!(apply["--expect"]["help"].is_string() && apply["--json"]["help"].is_string());
    assert!(!error(&["apply", "saved.plan", "--json"]).contains("--stage <NAME>"));
    let plan = &help["commands"]["plan"];
    assert_eq!(plan["options"]["--include"]["repeatable"], true);
    assert_eq!(plan["options"]["--check"]["takes_value"], false);
    assert_eq!(help["options"]["--stage"]["takes_value"], true);
    assert!(help["commands"]["state"]["commands"]["list"].is_object());
    assert!(error(&["destroy", "--yes", "--json"]).contains("stage check has no state"));
    assert!(!root.path().join("state").exists());
    let failed = run(&["plan", "--include", "Typo", "--check", "--json"], 1);
    assert_eq!(failed["error"]["kind"], "invalid");
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Greeting")
    );
    let usage = run(
        &[
            "plan",
            "--destroy",
            "--include",
            "Index",
            "--check",
            "--json",
        ],
        1,
    );
    assert_eq!(usage["error"]["kind"], "usage");
    let plan = run(&["plan", "--check", "--json", "--out", "saved.plan"], 2);
    let mismatch = [
        "apply",
        "saved.plan",
        "--stage=other",
        "--expect=wrong",
        "--json",
    ];
    assert!(error(&mismatch).contains("files/check"));
    assert_eq!(plan["changes"].as_array().unwrap().len(), 2);
    assert!(
        !root
            .path()
            .join("target/files-example/check/greeting.txt")
            .exists()
    );
    run(&["deploy", "--yes", "--json"], 0);
    run(&["plan", "--check", "--json"], 0);
    run(&["plan", "--destroy", "--check", "--json"], 2);
    run(&["destroy", "--yes", "--json"], 0);
    run(&["plan", "--destroy", "--check", "--json"], 0);
}

#[test]
fn partial_plans_keep_their_boundary_from_review_through_apply() {
    let root = tempfile::tempdir().unwrap();
    let run = |args: &[&str], success: bool| {
        let out = Command::new(env!("CARGO_BIN_EXE_files"))
            .current_dir(root.path())
            .env("SPELTER_DIR", "state")
            .env_remove("SPELTER_FUNCTION")
            .args(["--stage", "partial"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            success,
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let json = |args: &[&str]| {
        spelter::serde_json::from_str::<spelter::serde_json::Value>(&run(args, true)).unwrap()
    };
    let files = root.path().join("target/files-example/partial");
    run(
        &[
            "deploy",
            "--include",
            "Index",
            "--exclude",
            "Greeting",
            "--yes",
        ],
        false,
    );
    run(&["plan", "--destroy", "--include", "Greeting"], false);
    run(&["destroy", "--exclude", "Index", "--yes"], false);
    run(&["deploy", "--json"], false);
    let graph = json(&["graph", "--include", "Greeting", "--json"]);
    assert_eq!(graph["nodes"].as_object().unwrap().len(), 1);
    assert!(graph["nodes"]["Greeting"].is_object());
    let permissions = json(&["permissions", "--include", "Index", "--json"]);
    assert_eq!(permissions["resources"].as_object().unwrap().len(), 2);
    let preview = json(&["deploy", "--dry-run", "--json", "--include", "Index"]);
    assert_eq!(preview["changes"].as_array().unwrap().len(), 2);
    assert!(!files.exists());
    let plan = json(&[
        "plan",
        "--include",
        "Greet*",
        "--out",
        "selected.plan",
        "--json",
    ]);
    assert_eq!(plan["partial"], true);
    assert_eq!(plan["changes"].as_array().unwrap().len(), 1);
    let hash = plan["approval"].as_str().unwrap();
    let review = json(&["verify", "selected.plan", "--expect", hash, "--json"]);
    run(
        &["graph", "--plan", "selected.plan", "--include", "Index"],
        false,
    );
    run(
        &["permissions", "selected.plan", "--exclude", "Greeting"],
        false,
    );
    assert_eq!(review["partial"], true);
    assert_eq!(review["operations"][0]["id"], "Greeting");
    run(
        &[
            "apply",
            "selected.plan",
            "--expect",
            hash,
            "--include",
            "Index",
        ],
        false,
    );
    assert!(!files.exists());
    run(&["apply", "selected.plan", "--expect", hash], true);
    assert!(files.join("greeting.txt").is_file());
    assert!(!files.join("index.txt").exists());
    let result = json(&["deploy", "--include", "Index", "--yes", "--json"]);
    assert_eq!(result["partial"], true);
    assert_eq!(result["changes"][1]["action"], "create");
    assert_eq!(result["outputs"], spelter::serde_json::json!({}));
    assert!(files.join("index.txt").is_file());
    let rows = json(&["state", "ls", "--include", "Index", "--json"]);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["id"], "Index");
    assert!(rows[0].get("current").is_none());
    assert_eq!(json(&["state", "stages", "--json"])[0], "partial");
    run(&["deploy", "--exclude", "Index", "--yes"], true);
    assert!(files.join("index.txt").is_file());
    let deploy = json(&["deploy", "--yes", "--json"]);
    assert_eq!(deploy["partial"], false);
    assert_eq!(deploy["outputs"], json(&["outputs"]));
    assert!(json(&["outputs"])["index"].is_string());
    run(&["destroy", "--json"], false);
    assert!(files.join("index.txt").is_file());
    let result = json(&["destroy", "--yes", "--json"]);
    assert_eq!(result["changes"].as_array().unwrap().len(), 2);
    assert_eq!(result["changes"][0]["action"], "delete");
    assert!(!files.join("index.txt").exists());
}

fn closed_stdout(root: &Path, args: &[&str], code: i32) {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let result = Command::new(env!("CARGO_BIN_EXE_files"))
        .current_dir(root)
        .env("SPELTER_DIR", root)
        .env_remove("SPELTER_FUNCTION")
        .args(["--stage", "test"])
        .args(args)
        .stdout(writer)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(code), "{args:?} {err}");
    assert!(!err.contains("panicked"), "{args:?} {err}");
}

#[test]
fn closing_the_reader_early_preserves_the_inspection_exit_code() {
    let root = tempfile::tempdir().unwrap();
    let inspect = |args: &[&str], code| closed_stdout(root.path(), args, code);
    inspect(&["graph", "--dot"], 0);
    inspect(&["graph"], 0);
    inspect(&["graph", "--json"], 0);
    inspect(&["explain", "Greeting"], 0);
    inspect(&["permissions"], 0);
    inspect(&["plan", "--json"], 0);
    inspect(&["plan", "--out", "plan.json"], 0);
    inspect(&["verify", "plan.json"], 0);
    inspect(&["deploy", "--dry-run"], 0);
    inspect(&["explain", "Unknown"], 1);
    inspect(&["state", "export"], 1);
    inspect(&["deploy", "--yes"], 1);
    assert!(
        !root
            .path()
            .join("target/files-example/test/greeting.txt")
            .exists()
    );
}

#[test]
fn losing_both_output_streams_preserves_the_original_failure() {
    let root = tempfile::tempdir().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = Command::new(env!("CARGO_BIN_EXE_files"))
        .current_dir(root.path())
        .env("SPELTER_DIR", root.path())
        .env_remove("SPELTER_FUNCTION")
        .args(["--stage", "test", "explain", "Unknown"])
        .stdout(writer.try_clone().unwrap())
        .stderr(writer)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn closed_stdout_cannot_turn_a_confirmed_apply_into_a_failed_deployment() {
    let root = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| closed_stdout(root.path(), args, 0);
    run(&["plan", "--out", "plan.json"]);
    let bytes = fs::read(root.path().join("plan.json")).unwrap();
    let plan = spelter::SavedPlan::read(spelter::serde_json::from_slice(&bytes).unwrap()).unwrap();
    let digest = plan.digest();
    for (name, writes, previous) in [("first", 2, 0), ("retry", 0, 2)] {
        let receipt = format!("{name}.json");
        run(&[
            "apply",
            "plan.json",
            "--expect",
            digest,
            "--receipt",
            &receipt,
        ]);
        run(&[
            "verify",
            "plan.json",
            "--expect",
            digest,
            "--receipt",
            &receipt,
        ]);
        let bytes = fs::read(root.path().join(receipt)).unwrap();
        let record: spelter::Receipt = spelter::serde_json::from_slice(&bytes).unwrap();
        assert_eq!(record.effects.len(), writes);
        assert_eq!(record.previous.len(), previous);
    }
    assert!(
        root.path()
            .join("target/files-example/test/greeting.txt")
            .is_file()
    );
}

#[test]
#[cfg(target_os = "linux")]
fn a_failed_inspection_write_is_still_an_error() {
    let root = tempfile::tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_files"))
        .current_dir(root.path())
        .env("SPELTER_DIR", root.path())
        .env_remove("SPELTER_FUNCTION")
        .args(["--stage", "test", "graph", "--json"])
        .stdout(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{err}");
    assert!(!err.is_empty() && !err.contains("panicked"), "{err}");
}

#[test]
fn plans_snapshots_repairs_and_exit_codes_work_from_the_command_line() {
    let root = std::env::temp_dir().join(format!("spelter-files-cli-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let run = |dir: &str, args: &[&str], code: i32| {
        let result = Command::new(env!("CARGO_BIN_EXE_files"))
            .current_dir(&root)
            .env("SPELTER_DIR", dir)
            .env_remove("SPELTER_FUNCTION")
            .args(["--stage", "test"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(code),
            "{args:?} {}",
            String::from_utf8_lossy(&result.stderr)
        );
        if args.starts_with(&["state", "delete"]) {
            let warning = String::from_utf8_lossy(&result.stderr);
            assert!(
                warning.contains("Forget Index")
                    && warning.contains("no longer be managed")
                    && warning.contains("deploy --adopt"),
                "{warning}"
            );
        }
        String::from_utf8(result.stdout).unwrap()
    };
    let json =
        |text: &str| spelter::serde_json::from_str::<spelter::serde_json::Value>(text).unwrap();
    let plan = json(&run("a", &["plan", "--json"], 0));
    assert_eq!(plan["changes"][0]["action"], "create");
    let greeting = root.join("target/files-example/test/greeting.txt");
    assert_eq!(plan["changes"][0]["target"], greeting.to_str().unwrap());
    assert_eq!(
        plan["changes"][0]["props"][0]["after"],
        "Hello from the test stage.\n"
    );
    assert!(plan.get("work").is_none());
    run("a", &["deploy", "--yes"], 0);
    let snapshot = run("a", &["state", "export"], 0);
    fs::write(root.join("snapshot.json"), snapshot).unwrap();
    run("b", &["state", "import", "snapshot.json", "--yes"], 0);
    run("a", &["state", "delete", "Index"], 1);
    run("a", &["state", "delete", "Index", "--yes"], 0);
    let path = root.join("target/files-example/test/greeting.txt");
    let original = fs::read(&path).unwrap();
    fs::write(&path, vec![b'x'; original.len()]).unwrap();
    assert_eq!(
        json(&run("b", &["drift", "--json"], 2))["resources"]["Greeting"],
        "changed"
    );
    let repaired = run("b", &["drift", "--repair"], 0);
    let (planned, done) = repaired.split_once("Greeting\tRepaired").unwrap();
    assert!(planned.contains("~ Greeting"), "{repaired}");
    assert!(!done.contains("Greeting"), "{repaired}");
    assert_eq!(fs::read(&path).unwrap(), original);
    fs::remove_file(&path).unwrap();
    assert_eq!(
        json(&run("b", &["drift", "--json"], 2))["resources"]["Greeting"],
        "missing"
    );
    run("b", &["drift", "--yes"], 0);
    run("b", &["drift"], 0);
    let removed = run("b", &["destroy", "--yes"], 0);
    assert!(removed.contains("✓ Index (Example.File) deleted"));
    assert!(!removed.contains('✗'));
    assert!(!path.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_stage_overrides_environment_file_and_user_defaults() {
    let root = std::env::temp_dir().join(format!("spelter-stage-cli-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("no-state"), "").unwrap();
    let run = |user: &str, stage: Option<&str>, args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_files"));
        cmd.current_dir(&root)
            .env_remove("SPELTER_FUNCTION")
            .env_remove("SPELTER_STAGE")
            .env("USER", user)
            .env("SPELTER_DIR", "no-state")
            .arg("document")
            .args(args);
        if let Some(s) = stage {
            cmd.env("SPELTER_STAGE", s);
        }
        let result = cmd.output().unwrap();
        if result.status.success() {
            let doc: spelter::serde_json::Value =
                spelter::serde_json::from_slice(&result.stdout).unwrap();
            Ok(doc["stage"].as_str().unwrap().to_owned())
        } else {
            Err(String::from_utf8_lossy(&result.stderr).to_string())
        }
    };
    assert_eq!(
        run("-First.Last / Dept-", None, &[]).unwrap(),
        "live_First-Last-Dept"
    );
    assert_eq!(run(" / ", None, &[]).unwrap(), "live_unknown");
    assert_eq!(run("Ada", None, &["--local"]).unwrap(), "dev_Ada");
    fs::write(root.join(".env"), "SPELTER_STAGE=default_file").unwrap();
    fs::write(root.join("stage.env"), "SPELTER_STAGE=Preview").unwrap();
    assert_eq!(run("", None, &[]).unwrap(), "default_file");
    let file = ["--env-file", "stage.env"];
    assert_eq!(run("", None, &file).unwrap(), "Preview");
    assert_eq!(run("", Some("shell"), &file).unwrap(), "shell");
    assert_eq!(
        run(
            "",
            Some("shell"),
            &["--stage", "cli", "--env-file", "stage.env"]
        )
        .unwrap(),
        "cli"
    );
    assert!(
        run("", Some("bad/stage"), &[])
            .unwrap_err()
            .contains("invalid stage")
    );
    assert!(
        run("", None, &["--env-file", "missing"])
            .unwrap_err()
            .contains("missing")
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(all(unix, feature = "postgres"))]
#[test]
fn postgres_cli_discovers_without_connecting() {
    postgres_cli(None);
}

#[cfg(all(unix, feature = "postgres"))]
#[test]
#[ignore = "scripts/check postgres"]
fn postgres_cli_reopens_and_moves_a_deployment() {
    let dir = std::env::var_os("SPELTER_TEST_PG_SOCKET")
        .expect("scripts/check postgres supplies a private socket");
    postgres_cli(Some(&dir));
}

#[cfg(all(unix, feature = "postgres"))]
fn postgres_cli(socket: Option<&std::ffi::OsStr>) {
    let root = std::env::temp_dir().join(format!(
        "spelter-cli-pg-{}-{}",
        std::process::id(),
        socket.is_some()
    ));
    fs::create_dir_all(&root).unwrap();
    let stage = format!("pg_{}", std::process::id());
    let call = |backend: &str, args: &[&str], socket: Option<&std::ffi::OsStr>, success| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_files"));
        cmd.current_dir(&root)
            .env_remove("SPELTER_FUNCTION")
            .env_remove("SPELTER_POSTGRES_SOCKET")
            .env_remove("SPELTER_POSTGRES_DATABASE")
            .env("SPELTER_DIR", root.join("local-state"))
            .args(["--stage", &stage, "--backend", backend])
            .args(args);
        if let Some(dir) = socket {
            cmd.env("SPELTER_POSTGRES_SOCKET", dir);
        }
        let output = cmd.output().unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{args:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(if success {
            output.stdout
        } else {
            output.stderr
        })
        .unwrap()
    };
    let run =
        |args: &[&str], socket: Option<&std::ffi::OsStr>, ok| call("postgres", args, socket, ok);
    let stores = run(&["state", "backends"], None, true);
    assert!(stores.contains("postgres") && stores.contains("local"));
    assert!(run(&["providers"], None, true).contains("Example.File"));
    assert!(run(&["state", "list"], None, false).contains("SPELTER_POSTGRES_SOCKET"));
    if let Some(dir) = socket {
        let pg = Some(dir);
        run(&["deploy", "--yes"], pg, true);
        assert!(run(&["state", "list"], pg, true).contains("Greeting"));
        assert!(run(&["plan", "--json"], pg, true).contains("noop"));
        let snapshot = run(&["state", "export"], pg, true);
        run(&["state", "migrate", "--to", "local", "--yes"], pg, true);
        assert!(run(&["state", "ls"], pg, true).is_empty());
        assert_eq!(call("local", &["state", "export"], pg, true), snapshot);
        let moved = call(
            "local",
            &["state", "migrate", "--to", "postgres", "--yes"],
            pg,
            true,
        );
        assert!(moved.contains(&format!("--backend postgres plan --stage {stage}")));
        assert!(call("local", &["plan"], pg, false).contains("if you moved state"));
        assert!(call("local", &["state", "ls"], pg, true).is_empty());
        assert_eq!(run(&["state", "export"], pg, true), snapshot);
        run(&["destroy", "--yes"], pg, true);
        assert!(run(&["state", "list"], pg, true).is_empty());
    }
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn applying_a_saved_plan_shows_each_resource_as_a_deploy_does() {
    let root = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_files"))
            .current_dir(root.path())
            .env("SPELTER_DIR", "state")
            .env_remove("SPELTER_FUNCTION")
            .args(["--stage", "check"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let saved = |args: &[&str], file: &str| {
        let plan = run(&[args, &["--json", "--out", file]].concat());
        let plan: spelter::serde_json::Value = spelter::serde_json::from_str(&plan).unwrap();
        plan["approval"].as_str().unwrap().to_owned()
    };
    let shown = |text: &str| -> Vec<String> {
        let lines = text.lines().take_while(|line| !line.starts_with('{'));
        let timed = |line: &str| {
            line.trim_end_matches(|c| "0123456789.s".contains(c))
                .to_owned()
        };
        lines
            .map(|line| timed(line).trim_end().to_owned())
            .collect()
    };
    let digest = saved(&["plan"], "first.plan");
    let applied = run(&["apply", "first.plan", "--expect", &digest]);
    assert_eq!(
        shown(&applied),
        [
            "✓ Greeting (Example.File) created",
            "✓ Index (Example.File) created",
            "Applied 2 approved operation(s) on check"
        ]
    );
    let digest = saved(&["plan", "--destroy"], "last.plan");
    let receipt = run(&["apply", "last.plan", "--expect", &digest, "--json"]);
    let receipt: spelter::serde_json::Value = spelter::serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt["effects"].as_array().unwrap().len(), 2);
}
