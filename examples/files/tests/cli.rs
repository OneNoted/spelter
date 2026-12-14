use std::fs;
use std::process::Command;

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
    let path = root.join("target/files-example/test/greeting.txt");
    let original = fs::read(&path).unwrap();
    fs::write(&path, vec![b'x'; original.len()]).unwrap();
    assert_eq!(
        json(&run("b", &["drift", "--json"], 2))["resources"]["Greeting"],
        "changed"
    );
    run("b", &["drift", "--repair"], 0);
    assert_eq!(fs::read(&path).unwrap(), original);
    fs::remove_file(&path).unwrap();
    assert_eq!(
        json(&run("b", &["drift", "--json"], 2))["resources"]["Greeting"],
        "missing"
    );
    run("b", &["drift", "--yes"], 0);
    run("b", &["drift"], 0);
    run("b", &["destroy", "--yes"], 0);
    assert!(!path.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_stage_overrides_environment_file_and_user_defaults() {
    let root = std::env::temp_dir().join(format!("spelter-stage-cli-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    // A document must be available even when state cannot be opened.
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
        call(
            "local",
            &["state", "migrate", "--to", "postgres", "--yes"],
            pg,
            true,
        );
        assert!(call("local", &["state", "ls"], pg, true).is_empty());
        assert_eq!(run(&["state", "export"], pg, true), snapshot);
        run(&["destroy", "--yes"], pg, true);
        assert!(run(&["state", "list"], pg, true).is_empty());
    }
    fs::remove_dir_all(&root).unwrap();
}
