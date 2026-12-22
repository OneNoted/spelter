use std::process::Command;

#[test]
fn project_commands_work_outside_a_stack_and_never_overwrite_an_app() {
    let dir = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cargo-spelter"))
            .current_dir(dir.path())
            .env("CARGO_NET_OFFLINE", "true")
            .args(args)
            .output()
            .unwrap()
    };
    for (command, needle) in [
        (&["new", "--help"][..], "provider"),
        (&["new", "worker", "--help"], "--ai"),
        (&["new", "kubernetes", "-h"], "ConfigMap"),
        (&["new", "provider", "--help"], "--sdk"),
        (&["test-provider", "--help"], "conformance"),
    ] {
        let out = cli(command);
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains(needle));
    }
    assert!(dir.path().read_dir().unwrap().next().is_none());
    for name in ["..", "bad/name", "a--b", "9", "UPPER"] {
        assert!(!cli(&["new", "kubernetes", name]).status.success());
    }
    assert!(
        !cli(&["new", "kubernetes", "web", "--sdk", "missing"])
            .status
            .success()
    );
    for (kind, name) in [
        ("kubernetes", "build"),
        ("kubernetes", "spelter"),
        ("provider", "core"),
    ] {
        let rejected = cli(&["new", kind, name, "--sdk", "bundled"]);
        assert!(!rejected.status.success(), "generated {kind} {name}");
        assert!(dir.path().read_dir().unwrap().next().is_none());
    }
    let app = dir.path().join("web");
    assert!(!app.exists());
    std::fs::create_dir(&app).unwrap();
    let source = app.join("Cargo.toml");
    std::fs::write(&source, "original").unwrap();
    assert!(
        !cli(&["new", "kubernetes", "web", "--sdk", "bundled"])
            .status
            .success()
    );
    assert_eq!(std::fs::read_to_string(source).unwrap(), "original");
    assert_eq!(app.read_dir().unwrap().count(), 1);
}

#[test]
fn new_projects_are_formatted_and_locked_after_name_substitution() {
    let dir = tempfile::tempdir().unwrap();
    let longest = "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuv";
    for (kind, name, package) in [
        ("provider", "linear", "spelter-linear".to_owned()),
        ("provider", longest, format!("spelter-{longest}")),
        ("kubernetes", longest, longest.to_owned()),
        ("worker", "hello-world", "hello-world".to_owned()),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-spelter"))
            .current_dir(dir.path())
            .env("CARGO_NET_OFFLINE", "true")
            .args(["new", kind, name, "--sdk", "bundled"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let path = dir.path().join(package);
        if kind == "worker" {
            let printed = String::from_utf8_lossy(&output.stdout);
            let steps = "  cd hello-world
  cargo spelter dev      # serves http://localhost:8787
  wrangler login         # or set CLOUDFLARE_API_TOKEN, and CLOUDFLARE_ACCOUNT_ID when it reaches several accounts
  cargo spelter deploy   # prints the url once the Worker in src/lib.rs has .public()
  cargo spelter destroy
";
            assert!(printed.ends_with(steps), "{printed}");
            let site = std::fs::read_to_string(path.join("src/lib.rs")).unwrap();
            assert!(
                site.contains("outputs! { worker: site.name, url: site.url }"),
                "{site}"
            );
        }
        let workspace: toml::Table = include_str!("../../../Cargo.toml").parse().unwrap();
        let rust = workspace["workspace"]["package"]["rust-version"]
            .as_str()
            .unwrap();
        let targets = match kind {
            "worker" => "targets = [\"wasm32-unknown-unknown\"]\n",
            _ => "",
        };
        assert_eq!(
            std::fs::read_to_string(path.join("rust-toolchain.toml")).unwrap(),
            format!("[toolchain]\nchannel = \"{rust}\"\n{targets}"),
            "{kind} {name}"
        );
        let manifest = std::fs::read_to_string(path.join("Cargo.toml")).unwrap();
        assert!(
            manifest.contains("[profile.dev.package.\"*\"]\ndebug = 0"),
            "{kind} {name} missing dependency debug profile:\n{manifest}"
        );
        assert!(
            !manifest.contains("[profile.dev]\n"),
            "{kind} {name} should keep debug info for the project crate:\n{manifest}"
        );
        let checks = [
            &["fmt", "--all", "--", "--check"][..],
            &["tree", "--locked", "--offline", "--depth", "0", "--quiet"],
            &["check", "--locked", "--offline", "--all-targets", "--quiet"],
        ];
        for args in checks.into_iter().take(if name == longest { 2 } else { 3 }) {
            let check = Command::new(env!("CARGO"))
                .current_dir(&path)
                .env("CARGO_TARGET_DIR", dir.path().join("target"))
                .env("RUSTFLAGS", "-D warnings")
                .args(args)
                .output()
                .unwrap();
            assert!(
                check.status.success(),
                "{kind} {name}: cargo {args:?}\n{}\n{}",
                String::from_utf8_lossy(&check.stdout),
                String::from_utf8_lossy(&check.stderr)
            );
        }
    }
}

#[test]
fn independent_provider_uses_only_public_api_and_passes_conformance() {
    let dir = tempfile::tempdir().unwrap();
    let cli = |path: &std::path::Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cargo-spelter"))
            .current_dir(path)
            .env("CARGO_NET_OFFLINE", "true")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env("CARGO_PROFILE_TEST_DEBUG", "0")
            .env("FIXTURE_TOKEN", "synthetic-allowed")
            .env("UNRELATED_CREDENTIAL", "synthetic-not-allowed")
            .args(args)
            .output()
            .unwrap()
    };
    for name in ["..", "bad/name", "a--b", "9", "UPPER"] {
        assert!(!cli(dir.path(), &["new", "provider", name]).status.success());
    }
    let linked = cli(dir.path(), &["new", "provider", "linked"]);
    assert!(linked.status.success());
    assert!(!dir.path().join("spelter-linked/vendor").exists());
    let invalid = cli(
        dir.path(),
        &["new", "provider", "bad", "--sdk", "spelter-linked"],
    );
    assert!(!invalid.status.success());
    assert!(!dir.path().join("spelter-bad").exists());
    let create = || {
        cli(
            dir.path(),
            &["new", "provider", "my-cloud", "--sdk", "bundled"],
        )
    };
    assert!(create().status.success());
    assert!(!create().status.success());
    let path = dir.path().join("spelter-my-cloud");
    let result = cli(&path, &["test-provider", "--locked", "--quiet"]);
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    let plan = Command::new(env!("CARGO"))
        .current_dir(&path)
        .env_remove("CARGO_TARGET_DIR")
        .args([
            "run",
            "--offline",
            "--locked",
            "--example",
            "site",
            "--",
            "plan",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        plan.status.success(),
        "{}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["changes"][0]["id"], "Site");
    assert_eq!(plan["changes"][0]["action"], "create");
    let client = dir.path().join("consumer");
    std::fs::create_dir_all(client.join("src")).unwrap();
    std::fs::copy(path.join("examples/site.rs"), client.join("src/main.rs")).unwrap();
    std::fs::write(
        client.join("Cargo.toml"),
        r#"[package]
name = "website"
edition = "2024"
version = "0.1.0"
[package.metadata.spelter]
bin = "website"
[dependencies]
spelter = { path = "../spelter-my-cloud/vendor/crates/spelter" }
spelter-my-cloud = { path = "../spelter-my-cloud" }
"#,
    )
    .unwrap();
    assert!(
        Command::new(env!("CARGO"))
            .current_dir(&client)
            .args(["generate-lockfile", "--offline"])
            .status()
            .unwrap()
            .success()
    );
    let result = cli(&client, &["deploy", "--stage", "demo", "--yes"]);
    let text = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(text.contains("Website"), "{text}");
    let result = cli(&client, &["graph", "--json"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let graph: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(graph["nodes"]["Site"]["kind"], "MyCloud.Project");
    assert_eq!(graph["nodes"]["Site"]["provider"], "sandbox");

    let empty = cli(&path, &["test-provider", "--quiet", "nonexistent"]);
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stderr).contains("no passing conformance"));
    let tests = path.join("tests/conformance.rs");
    let suite = std::fs::read_to_string(&tests).unwrap();
    let boundary = r#"
#[test]
fn credential_boundary() {
    assert!(option_env!("FIXTURE_TOKEN").is_none());
    assert!(option_env!("UNRELATED_CREDENTIAL").is_none());
    assert!(std::env::var_os("UNRELATED_CREDENTIAL").is_none());
    assert_eq!(std::env::var("FIXTURE_TOKEN").unwrap(), "synthetic-allowed");
}
"#;
    std::fs::write(&tests, format!("{suite}{boundary}")).unwrap();
    let result = cli(
        &path,
        &[
            "test-provider",
            "--env",
            "FIXTURE_TOKEN",
            "--",
            "credential_boundary",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    std::fs::write(&tests, suite).unwrap();

    let file = path.join("src/lib.rs");
    let working = std::fs::read_to_string(&file).unwrap();
    let broken = working.replace("token: req.secrets.token.clone()", "token: None");
    assert_ne!(broken, working);
    std::fs::write(&file, broken).unwrap();
    let result = cli(&path, &["test-provider", "--locked", "--quiet"]);
    assert!(
        !result.status.success(),
        "a provider which dropped the secret passed"
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 failed"));
    let broken = working.replace(
        "forecast.know(|p| &p.title, &props.title)",
        "forecast.know(|p| &p.title, &format!(\"wrong {}\", props.title))",
    );
    assert_ne!(broken, working);
    std::fs::write(&file, broken).unwrap();
    let result = cli(&path, &["test-provider", "--locked", "--quiet"]);
    let text = String::from_utf8_lossy(&result.stdout);
    assert!(
        !result.status.success(),
        "a provider which lied about an output passed"
    );
    assert!(
        text.contains("actual inputs differ from the approved inputs"),
        "{text}"
    );
    let broken = working.replace("projects.remove(&req.props.slug);", "");
    std::fs::write(file, broken).unwrap();
    let result = cli(&path, &["test-provider", "--locked", "--quiet"]);
    assert!(
        !result.status.success(),
        "a provider which leaks resources passed"
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 failed"));
}
