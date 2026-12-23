use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn cli(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-spelter"));
    command
        .current_dir(dir)
        .arg("spelter")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env_remove("SPELTER_DIR")
        .env_remove("SPELTER_STAGE")
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_BUILD_TARGET", "wasm32-unknown-unknown")
        .env("CARGO_PROFILE_DEV_DEBUG", "0")
        .env("CLOUDFLARE_API_TOKEN", "test-token")
        .env("KUBECONFIG", "test-config")
        .env("MY_ARBITRARY_APPLICATION_SECRET", "synthetic")
        .env("SPELTER_FUNCTION", "not-a-deployment");
    command
}

fn run(dir: &Path, args: &[&str]) -> Output {
    cli(dir).args(args).output().unwrap()
}

// Writes a program that can be started at once. A shell writes it, since a file
// this process has open for writing is also open in what another thread starts
// meanwhile, and Linux then [refuses to run it](https://man7.org/linux/man-pages/man2/execve.2.html).
#[cfg(unix)]
fn program(path: &std::path::Path, text: &str) {
    use std::io::Write;
    let mut shell = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = shell.stdin.take().unwrap();
    input.write_all(text.as_bytes()).unwrap();
    drop(input);
    assert!(shell.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn a_package_whose_main_is_the_stack_builds_only_its_host_binary() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'web'\n[dependencies]\nspelter = '*'\nspelter-cloudflare = '*'\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    for (name, script) in [
        ("web", "echo started"),
        (
            "cargo",
            r#"test -z "$CLOUDFLARE_API_TOKEN$KUBECONFIG$MY_ARBITRARY_APPLICATION_SECRET" || exit 1
case "$*" in
    check*wasm32-unknown-unknown*)
        case "$CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS$CARGO_ENCODED_RUSTFLAGS" in *spelter_function*) ;; *) exit 1 ;; esac
        echo "wasm check" >> builds
        if test -f broken; then echo 'wasm-only error' >&2; exit 1; fi ;;
    check*host-tuple*) echo "native check" >> builds ;;
    build*host-tuple*)
        echo "native build" >> builds
        printf '{"reason":"compiler-artifact","target":{"name":"web","kind":["bin"]},"executable":"%s/web"}\n' "$PWD" ;;
    *) exit 1 ;;
esac"#,
        ),
    ] {
        let path = root.join(name);
        program(&path, &format!("#!/bin/sh\n{script}\n"));
    }
    let launch = |args: &[&str], success: bool, builds: &[&str]| {
        fs::write(root.join("builds"), "").unwrap();
        let result = cli(root)
            .env("CARGO", root.join("cargo"))
            .env("PATH", root)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            result.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let log = fs::read_to_string(root.join("builds")).unwrap();
        assert_eq!(log.lines().collect::<Vec<_>>(), builds);
        result
    };
    for args in [&["plan"][..], &["dev"], &["dev", "--prepare"]] {
        let result = launch(args, true, &["native build"]);
        assert_eq!(result.stdout, b"started\n");
    }
    launch(&["check"], true, &["native check", "wasm check"]);
    fs::write(root.join("broken"), "").unwrap();
    let result = launch(&["check"], false, &["native check", "wasm check"]);
    assert!(String::from_utf8_lossy(&result.stderr).contains("wasm32-unknown-unknown"));
}

#[test]
fn fresh_project_plans_without_a_lockfile_and_shares_target_with_cargo_build() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
[package]
name = "fresh"
version = "0.1.0"
edition = "2024"
[package.metadata.spelter]
bin = "fresh"
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() { println!("planned {}", std::env::args().nth(1).unwrap_or_default()); }"#,
    )
    .unwrap();
    assert!(!root.join("Cargo.lock").exists());

    let local = cli(root)
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("CI")
        .args(["plan"])
        .output()
        .unwrap();
    assert!(
        local.status.success(),
        "{}",
        String::from_utf8_lossy(&local.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&local.stdout).trim(),
        "planned plan"
    );
    assert!(root.join("Cargo.lock").is_file());
    assert!(
        root.join("target/debug/fresh").is_file() || root.join("target/debug/fresh.exe").is_file()
    );
    assert!(!root.join("target/spelter/host").exists());

    fs::remove_file(root.join("Cargo.lock")).unwrap();
    let ci = cli(root)
        .env_remove("CARGO_BUILD_TARGET")
        .env("CI", "true")
        .args(["plan"])
        .output()
        .unwrap();
    assert!(!ci.status.success());
    let stderr = String::from_utf8_lossy(&ci.stderr);
    assert!(stderr.contains("--locked"), "{stderr}");

    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[build]\ntarget = \"wasm32-unknown-unknown\"\n",
    )
    .unwrap();
    let cross = cli(root)
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("CI")
        .args(["plan"])
        .output()
        .unwrap();
    assert!(
        cross.status.success(),
        "{}",
        String::from_utf8_lossy(&cross.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&cross.stdout).trim(),
        "planned plan"
    );
}

#[test]
fn installed_help_and_command_discovery_never_require_a_working_stack() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let inspect = |args: &[&str]| {
        let out = cli(root)
            .env("CARGO", root.join("missing-toolchain"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let outside = inspect(&["commands"]);
    fs::write(root.join("Cargo.toml"), "[invalid").unwrap();
    fs::write(
        root.join("spelter.rs"),
        "compile_error!(\"must not build\");",
    )
    .unwrap();
    for (args, text) in [
        (&[][..], "new worker"),
        (&["--help"][..], "doctor"),
        (&["--help"], "deploy"),
        (&["check", "--help"], "--worker"),
        (&["dev", "--help"], "--prepare"),
        (&["--stage", "review", "plan", "-h"], "--include"),
        (&["state", "ls", "--help"], "--exclude"),
        (&["new", "worker", "--help"], "--ai"),
    ] {
        assert!(inspect(args).contains(text), "{args:?} missing {text}");
    }
    let catalog: Value = serde_json::from_str(&outside).unwrap();
    assert_eq!(inspect(&["commands", "--json"]), outside);
    let tools = &catalog["commands"];
    assert_eq!(tools["new"]["launcher"], true);
    assert_eq!(tools["check"]["launcher"], true);
    assert!(tools["plan"].get("launcher").is_none());
    assert_eq!(
        tools["new"]["commands"]["worker"]["options"]["--ai"]["takes_value"],
        false
    );
    assert_eq!(
        tools["test-provider"]["options"]["--env"]["repeatable"],
        true
    );
    assert_eq!(tools["deploy"]["options"]["--include"]["repeatable"], true);
    assert_eq!(tools["logs"]["options"]["--tail"]["short"], "-t");
    assert_eq!(
        tools["doctor"]["arguments"][0]["choices"],
        json!(["worker", "kubernetes", "aws"])
    );
    assert!(
        tools["plan"]["options"]["--destroy"]["conflicts"]
            .as_array()
            .unwrap()
            .contains(&json!("--include"))
    );
    assert!(!root.join("target").exists());
    assert!(!root.join(".spelter").exists());
}

#[test]
fn doctor_checks_a_worker_project_for_the_worker_tools() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"edge\"\nversion = \"0.1.0\"\n\n[dependencies]\nspelter-cloudflare = \"0.1\"\n",
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let result = cli(&root.join("src"))
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["target"], "worker");
    let tools: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| check["tool"].as_str().unwrap())
        .collect();
    assert!(
        tools.contains(&"wasm32-unknown-unknown") && tools.contains(&"wrangler"),
        "{tools:?}"
    );
}

#[test]
fn doctor_explains_missing_tools_before_trying_to_build_a_broken_project() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("Cargo.toml"), "[invalid").unwrap();
    let result = cli(root)
        .env("PATH", root)
        .args(["doctor", "worker", "--json"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["ready"], false);
    assert_eq!(report["target"], "worker");
    let checks = report["checks"].as_array().unwrap();
    assert!(checks.iter().any(|c| c["tool"] == "wrangler"
        && c["required"] == true
        && c["ok"] == false
        && c["hint"].as_str().unwrap().contains("npm install")));
    assert!(
        !checks
            .iter()
            .any(|c| c["tool"] == "worker-build" || c["tool"] == "wasm-bindgen")
    );
    assert!(!root.join("target").exists());
    assert!(!run(root, &["doctor", "typo"]).status.success());
}

#[cfg(unix)]
#[test]
fn doctor_flags_aws_cli_v1_before_lambda_packaging() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (version, ok) in [("1.46.1", false), ("2.43.7", true)] {
        program(
            &root.join("aws"),
            &format!(
                "#!/bin/sh\ntest \"$1\" = --version || exit 1\necho aws-cli/{version} Python/3.14.10 private\n"
            ),
        );
        let output = cli(root)
            .env("PATH", root)
            .env_remove("AWS_EMULATOR_BIN")
            .args(["doctor", "aws", "--json"])
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let aws = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["tool"] == "aws")
            .unwrap();
        assert_eq!(aws["version"], version);
        assert_eq!(aws["ok"], ok);
        assert_eq!(aws["required"], false);
        assert!(!report.to_string().contains("private"));
        if !ok {
            assert!(aws["hint"].as_str().unwrap().contains("AWS CLI v2"));
        }
    }
}

#[cfg(unix)]
#[test]
fn doctor_reports_only_versions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("libstd-test.rlib"), "").unwrap();
    let install = |tool: &str, version: &str| {
        let path = root.join(tool);
        program(
            &path,
            &format!(
                r#"#!/bin/sh
test -z "$CLOUDFLARE_API_TOKEN$KUBECONFIG$MY_ARBITRARY_APPLICATION_SECRET" || exit 1
case "$1" in
    --print) pwd ;;
    --version) echo '{tool} {version} do-not-print-this' ;;
    *) exit 1 ;;
esac
"#,
            ),
        );
    };
    for (name, version) in [
        ("rustc", "1.100.1"),
        ("cargo", "1.100.1"),
        ("node", "v24.11.0"),
        ("wrangler", "4.156.0"),
        ("workerd", "1.20261011.0"),
    ] {
        install(name, version);
    }
    let check = || {
        cli(&src)
            .env("PATH", root)
            .args(["doctor", "worker", "--json"])
            .output()
            .unwrap()
    };
    let result = check();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    assert!(!String::from_utf8_lossy(&result.stdout).contains("do-not-print-this"));
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    let checks = report["checks"].as_array().unwrap();
    let wrangler = checks.iter().find(|c| c["tool"] == "wrangler").unwrap();
    assert_eq!(wrangler["version"], "4.156.0");
    let workerd = checks.iter().find(|c| c["tool"] == "workerd").unwrap();
    assert_eq!(workerd["required"], false);
    assert_eq!(workerd["version"], "1.20261011.0");
    install("rustc", "1.84.0");
    assert!(!check().status.success());
}

fn document(dir: &Path, stage: &str) -> Value {
    let result = run(dir, &["document", "--stage", stage]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn standalone_stack_only_collects_selected_resources_and_leaves_the_app_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    fs::create_dir(&src).unwrap();
    fs::write(root.join("Cargo.toml"), "this is not the host manifest").unwrap();
    fs::write(root.join("Cargo.lock"), "leave this alone").unwrap();
    fs::write(
        src.join("site.rs"),
        r#"
        use spelter_cloudflare::{WorkerBuild, WorkerScript, Zone};
        pub fn site(zone: &Zone) -> WorkerScript {
            WorkerBuild::rust().command("must-not-run", ["build"]).assets("public")
                .script("Site", &zone.account_id, "project", "2026-10-01")
        }
        #[allow(dead_code)]
        pub fn other(zone: &Zone) -> WorkerScript {
            WorkerBuild::rust().script("Unused", &zone.account_id, "other", "2026-10-01")
        }
    "#,
    )
    .unwrap();
    fs::write(
        root.join("spelter.rs"),
        r#"
        #[path = "src/site.rs"]
        mod site;
        use spelter::prelude::*;
        use spelter_cloudflare::Cloudflare;
        fn main() -> std::process::ExitCode {
            assert!(option_env!("CLOUDFLARE_API_TOKEN").is_none());
            assert!(option_env!("KUBECONFIG").is_none());
            assert!(option_env!("MY_ARBITRARY_APPLICATION_SECRET").is_none());
            assert_eq!(std::env::var("MY_ARBITRARY_APPLICATION_SECRET").unwrap(), "synthetic");
            let cloud = Cloudflare::default();
            let zone = cloud.zone("example.org");
            Stack::new("web").provide(cloud).program(move |cx| {
                let app = cx.add(site::site(&zone));
                if cx.stage() == "prod" {
                    cx.add(zone.apex("Apex", &app));
                }
                async { Ok(()) }
            }).main()
        }
    "#,
    )
    .unwrap();
    let prod = document(&src, "prod");
    #[cfg(unix)]
    {
        let help = run(&src, &["--help"]);
        assert!(help.status.success());
        assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: cargo spelter "));
    }
    let resources = prod["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0]["id"], "Site");
    assert_eq!(
        resources[1]["props"]["service"],
        json!({"$ref":["Site","service"]})
    );
    let preview = document(root, "preview_42");
    assert_eq!(preview["resources"].as_array().unwrap().len(), 1);
    assert_eq!(preview["resources"][0]["id"], "Site");
    assert_eq!(
        fs::read_to_string(root.join("Cargo.lock")).unwrap(),
        "leave this alone"
    );
    assert!(!root.join(".spelter").exists());
    assert!(!root.join("build").exists());

    let path = src.join("site.rs");
    let source = fs::read_to_string(&path)
        .unwrap()
        .replace("\"project\"", "\"edited-project\"");
    fs::write(path, source).unwrap();
    assert_eq!(
        document(root, "preview_42")["resources"][0]["props"]["name"],
        "edited-project"
    );
}

#[test]
fn a_cargo_managed_entry_runs_at_the_project_root_and_preserves_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let nested = root.join("src/bin");
    fs::create_dir_all(&nested).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\n[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname='app'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(
        nested.join("spelter.rs"),
        r#"
        fn main() {
            assert!(std::path::Path::new("Cargo.toml").is_file());
            assert!(option_env!("CLOUDFLARE_API_TOKEN").is_none());
            assert!(option_env!("KUBECONFIG").is_none());
            assert!(option_env!("MY_ARBITRARY_APPLICATION_SECRET").is_none());
            assert_eq!(std::env::var("MY_ARBITRARY_APPLICATION_SECRET").unwrap(), "synthetic");
            assert!(std::env::var_os("SPELTER_FUNCTION").is_none());
            assert_eq!(std::env::args().skip(1).collect::<Vec<_>>(), ["drift", "--json"]);
            std::process::exit(2);
        }
    "#,
    )
    .unwrap();
    let check = run(&nested, &["check", "--json"]);
    assert!(check.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&check.stdout).unwrap(),
        json!({"checked":["host"]})
    );
    let result = run(&nested, &["drift", "--json"]);
    assert_eq!(
        result.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!root.join("target/spelter/Cargo.toml").exists());
    fs::write(
        nested.join("spelter.rs"),
        "fn main() { let _: u32 = false; /* private-source */ }",
    )
    .unwrap();
    let failed = run(&nested, &["plan", "--json"]);
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty());
    let stderr = String::from_utf8(failed.stderr).unwrap();
    assert!(!stderr.contains("private-source"));
    let diagnostics: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        diagnostics.iter().any(|d| d["compiler"]["code"] == "E0308"
            && d["compiler"]["target"] == "host"
            && d["compiler"]["positions"][0]["line"] == 1
            && d["compiler"]["positions"][0]["file"] == "src/bin/spelter.rs"),
        "{stderr}"
    );
    assert_eq!(diagnostics.last().unwrap()["error"]["kind"], "launcher");
    fs::write(root.join("spelter.rs"), "compile_error!(\"unexpected\");").unwrap();
    let error = run(root, &["deploy", "--yes"]);
    assert!(!error.status.success());
    assert!(String::from_utf8_lossy(&error.stderr).contains("two Spelter entry points"));
    assert!(run(root, &["--help"]).status.success());
}

#[test]
fn nested_repositories_cannot_pick_up_a_parent_stack() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("Cargo.toml"), "").unwrap();
    fs::write(root.join("spelter.rs"), "compile_error!(\"unexpected\");").unwrap();
    let nested = root.join("child");
    fs::create_dir_all(nested.join(".git")).unwrap();
    let error = run(&nested, &["deploy", "--yes"]);
    assert!(!error.status.success());
    let message = String::from_utf8_lossy(&error.stderr);
    assert!(message.contains("no stack found"), "{message}");
    assert!(
        message.contains("src/main.rs") && message.contains("cargo spelter new"),
        "{message}"
    );
    assert!(run(&nested, &["--help"]).status.success());
    assert!(!root.join("target").exists());
}

#[test]
fn shared_cargo_caches_cannot_substitute_another_projects_stack_or_conformance_tests() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["one", "two"] {
        let project = root.join(name);
        fs::create_dir_all(project.join("src/bin")).unwrap();
        fs::write(
            project.join("Cargo.toml"),
            "[workspace]\n[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n",
        )
        .unwrap();
        fs::write(
            project.join("Cargo.lock"),
            "version = 4\n[[package]]\nname='app'\nversion='1.0.0'\n",
        )
        .unwrap();
        fs::write(
            project.join("src/bin/spelter.rs"),
            format!("fn main() {{ println!({name:?}); }}"),
        )
        .unwrap();
        fs::create_dir(project.join("tests")).unwrap();
        fs::write(
            project.join("tests/conformance.rs"),
            format!("#[test] fn from_{name}() {{}}"),
        )
        .unwrap();
    }
    for expected in ["one", "two", "one"] {
        let run = |arg: &str| {
            let result = cli(&root.join(expected))
                .env("CARGO_TARGET_DIR", root.join("shared-target"))
                .env("CARGO_BUILD_BUILD_DIR", root.join("shared-build"))
                .arg(arg)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap()
        };
        assert_eq!(run("document").trim(), expected);
        let suite = run("test-provider");
        assert!(
            suite.contains(&format!("from_{expected} ... ok")),
            "{suite}"
        );
    }
}

#[test]
fn root_bin_uses_the_application_crate_and_its_required_features() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"
[workspace]
[package]
name = "app"
version = "1.0.0"
edition = "2024"
[features]
deploy = []
[[bin]]
name = "spelter"
path = "spelter.rs"
required-features = ["deploy"]
"#,
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname='app'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "#[cfg(feature=\"deploy\")] pub const ID: &str = \"app\";",
    )
    .unwrap();
    fs::write(
        root.join("spelter.rs"),
        r#"fn main() { println!("{}", app::ID); }"#,
    )
    .unwrap();
    let result = run(root, &["document"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "app");
    assert!(!root.join("target/spelter/Cargo.toml").exists());
}

#[test]
fn an_existing_binary_is_an_explicit_entry_without_a_second_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    let manifest = root.join("Cargo.toml");
    let source = r#"
[workspace]
[package]
name = "app"
version = "1.0.0"
edition = "2024"
[package.metadata.spelter]
bin = "app"
[features]
deploy = []
[[bin]]
name = "app"
path = "src/main.rs"
required-features = ["deploy"]
"#;
    fs::write(&manifest, source).unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname='app'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(root.join("src/main.rs"), r#"fn main() { println!("{} {}",env!("CARGO_BIN_NAME"),std::env::args().nth(1).unwrap()); }"#).unwrap();
    let result = run(&root.join("src"), &["plan"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "app plan");
    fs::write(
        &manifest,
        source.replace("bin = \"app\"", "bin = \"--help\""),
    )
    .unwrap();
    assert!(!run(root, &["plan"]).status.success());
    fs::write(&manifest, source).unwrap();
    fs::write(root.join("spelter.rs"), "fn main(){}").unwrap();
    assert!(!run(root, &["plan"]).status.success());
}

#[cfg(target_os = "linux")]
#[test]
fn replacing_the_launcher_during_the_first_build_keeps_dev_reentry_working() {
    use std::os::unix::fs::MetadataExt;

    let installed = Path::new(env!("CARGO_BIN_EXE_cargo-spelter"));
    let dir = tempfile::tempdir_in(installed.parent().unwrap()).unwrap();
    let root = dir.path();
    let launcher = root.join("cargo-spelter");
    fs::hard_link(installed, &launcher).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"
[workspace]
[package]
name = "app"
version = "1.0.0"
edition = "2024"
[[bin]]
name = "spelter"
path = "spelter.rs"
"#,
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname='app'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("build.rs"),
        r#"fn main() {
        std::fs::copy("cargo-spelter", "update").unwrap();
        std::fs::rename("update", "cargo-spelter").unwrap();
    }"#,
    )
    .unwrap();
    fs::write(
        root.join("spelter.rs"),
        r#"fn main() {
        let path = std::env::var_os("SPELTER_CARGO_LAUNCHER").unwrap();
        assert!(std::path::Path::new(&path).is_file(), "{path:?}");
    }"#,
    )
    .unwrap();
    let result = Command::new(&launcher)
        .current_dir(root)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .arg("dev")
        .output()
        .unwrap();
    assert_ne!(
        launcher.metadata().unwrap().ino(),
        installed.metadata().unwrap().ino(),
        "the build script must actually replace the launcher"
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn dev_builds_keep_every_debug_and_flag_setting_the_user_made() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let app = root.join("group/app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    let workspace = "[workspace]\nmembers=['group/app']\nresolver='3'\n";
    fs::write(
        root.join("Cargo.toml"),
        format!("{workspace}[profile.dev]\ndebug=2\n"),
    )
    .unwrap();
    fs::write(app.join("Cargo.toml"), "[package]\nname='tiny'\nversion='1.0.0'\nedition='2024'\n[package.metadata.spelter]\nbin='tiny'\n").unwrap();
    fs::write(app.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(
        app.join("build.rs"),
        r#"fn main() {
        let debug = std::env::var("DEBUG").unwrap();
        let flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap().replace('\x1f', " ");
        std::fs::write("options",format!("debug={debug} flags={flags}")).unwrap();
    }"#,
    )
    .unwrap();
    let run = |envs: &[(&str, &str)]| {
        let mut c = cli(&app);
        c.env_remove("CI")
            .env_remove("CARGO_BUILD_TARGET")
            .env_remove("CARGO_PROFILE_DEV_DEBUG")
            .env_remove("CARGO_BUILD_RUSTFLAGS")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env("SPELTER_BUILD_ONLY", "1")
            .envs(envs.iter().copied())
            .arg("dev");
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::read_to_string(app.join("options")).unwrap()
    };
    assert_eq!(run(&[]), "debug=true flags=");
    fs::create_dir(root.join("group/.git")).unwrap();
    assert_eq!(run(&[]), "debug=true flags=");
    assert_eq!(
        run(&[
            ("CARGO_PROFILE_DEV_DEBUG", "1"),
            ("RUSTFLAGS", "--cfg mine")
        ]),
        "debug=true flags=--cfg mine"
    );
    fs::write(root.join("Cargo.toml"), workspace).unwrap();
    let config = root.join(".cargo/config.toml");
    fs::write(
        root.join(".cargo/extra.toml"),
        "[profile.dev]\ndebug=2\n[build]\nrustflags=['--cfg','included']\n",
    )
    .unwrap();
    fs::write(&config, "include=['extra.toml']\n").unwrap();
    assert_eq!(run(&[]), "debug=true flags=--cfg included");
    fs::remove_file(config).unwrap();
    assert_eq!(run(&[]), "debug=false flags=");
}
