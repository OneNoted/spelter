use std::{fs, path::Path, process::Command};

use spelter::serde_json::{self, Value};

#[test]
fn the_cli_binds_the_review_to_its_state_paths_permissions_and_exact_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let state = root.join("state");
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    let run = |dir: &Path, args: &[&str], success: bool| {
        let result = Command::new(env!("CARGO_BIN_EXE_files"))
            .current_dir(dir)
            .env("SPELTER_DIR", &state)
            .env_remove("SPELTER_FUNCTION")
            .args(["--stage", "test"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            result.status.success(),
            success,
            "{args:?} {}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let json = |args: &[&str]| serde_json::from_str::<Value>(&run(root, args, true)).unwrap();
    let graph = json(&["graph", "--json"]);
    assert_eq!(graph["resolved"], false);
    assert_eq!(graph["edges"][0]["to"], "Greeting");
    let explain = json(&["explain", "Greeting", "--field", "bytes", "--json"]);
    assert_eq!(explain["affected"][0], "Index");
    let plan = json(&["plan", "--out", "approved.plan", "--json"]);
    let sha = plan["approval"].as_str().unwrap();
    let path = root.join("approved.plan");
    let plan = path.to_str().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
    }
    run(root, &["plan", "--out", plan], false);
    let policy = run(root, &["permissions", plan, "--json"], true);
    fs::write(root.join("policy.json"), &policy).unwrap();
    let mut deny: Value = serde_json::from_str(&policy).unwrap();
    deny["resources"].as_object_mut().unwrap().remove("Index");
    let greeting = &mut deny["resources"]["Greeting"];
    let original_target = greeting["target"].clone();
    greeting["target"] = "elsewhere".into();
    greeting["destination"] = "a different host".into();
    fs::write(root.join("deny.json"), deny.to_string()).unwrap();
    for command in ["verify", "apply"] {
        let response = run(
            root,
            &[
                command,
                plan,
                "--expect",
                sha,
                "--policy",
                "deny.json",
                "--json",
            ],
            false,
        );
        let report: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(report["approval"], sha);
        assert!(report["policy"].is_boolean());
        let verdict = &report["policy_verdict"];
        assert_eq!(verdict["format"], "spelter.permission-check.v1");
        assert_eq!(verdict["authorized"], false);
        assert_eq!(verdict["stack"], serde_json::json!([]));
        assert_eq!(
            verdict["resources"]["Index"][0]["reason"],
            "missing_resource"
        );
        let reasons = verdict["resources"]["Greeting"].as_array().unwrap();
        assert_eq!(reasons.len(), 2);
        assert_eq!(reasons[0]["reason"], "destination");
        assert_eq!(reasons[1]["reason"], "target");
        assert_eq!(reasons[1]["approved"], "elsewhere");
        assert_eq!(reasons[1]["requested"], original_target);
        assert!(
            !root.join("target").exists(),
            "no effects after policy denial"
        );
    }
    let passed = json(&[
        "verify",
        plan,
        "--expect",
        sha,
        "--policy",
        "policy.json",
        "--json",
    ]);
    assert_eq!(passed["policy"], true);
    assert_eq!(passed["policy_verdict"]["authorized"], true);
    assert_eq!(passed["policy_verdict"]["resources"], serde_json::json!({}));
    run(
        root,
        &["verify", plan, "--expect", sha, "--policy", "policy.json"],
        true,
    );
    run(
        root,
        &["apply", plan, "--expect", sha, "--policy", "deny.json"],
        false,
    );
    run(root, &["apply", plan, "--expect", "wrong"], false);
    for unavailable in ["missing/receipt.json", "approved.plan"] {
        run(
            root,
            &["apply", plan, "--expect", sha, "--receipt", unavailable],
            false,
        );
        assert!(
            !root.join("target").exists(),
            "no effects when recording is impossible"
        );
    }
    let apply = ["apply", plan, "--expect", sha, "--json"];
    run(&other, &apply, false);
    assert!(!other.join("target").exists());
    let dir = root.join("target/files-example/test");
    let first = dir.join("greeting.txt");
    let second = dir.join("index.txt");
    assert!(!dir.exists());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&other, root.join("target")).unwrap();
        run(root, &apply, false);
        assert!(!other.join("files-example").exists());
        fs::remove_file(root.join("target")).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    fs::write(&second, "unowned").unwrap();
    run(root, &apply, false);
    assert!(!first.exists());
    assert_eq!(fs::read_to_string(&second).unwrap(), "unowned");
    fs::remove_file(&second).unwrap();
    let receipt = json(&[
        "apply",
        plan,
        "--expect",
        sha,
        "--policy",
        "policy.json",
        "--receipt",
        "receipt.json",
        "--json",
    ]);
    assert_eq!(receipt["effects"].as_array().unwrap().len(), 2);
    assert_eq!(json(&apply)["effects"].as_array().unwrap().len(), 0);
    let verify = [
        "verify",
        plan,
        "--expect",
        sha,
        "--receipt",
        "receipt.json",
        "--json",
    ];
    assert_eq!(json(&verify)["observed"], 2);
    let mut forged = receipt;
    forged["effects"][0]["permissions"] = "more".into();
    fs::write(root.join("receipt.json"), forged.to_string()).unwrap();
    run(root, &verify, false);
    let removal = json(&["plan", "--destroy", "--out", "remove.plan", "--json"]);
    let offline = json(&["verify", "remove.plan", "--json"]);
    assert_eq!(offline["changes"], removal["changes"]);
    assert_eq!(offline["operations"], removal["effects"]);
    let plain = run(root, &["verify", "remove.plan"], true);
    assert!(plain.contains("2 to delete"), "{plain}");
    for change in offline["changes"].as_array().unwrap() {
        assert!(
            plain.contains(change["target"].as_str().unwrap()),
            "{plain}"
        );
        assert_eq!(change["target"], change["removals"][0]["target"]);
    }
    run(
        root,
        &[
            "apply",
            "remove.plan",
            "--expect",
            removal["approval"].as_str().unwrap(),
        ],
        true,
    );
    assert!(!first.exists() && !second.exists());
}
