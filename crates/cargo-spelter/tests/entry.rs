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
        // Projects targeting Workers often have a cross target by default.
        // The deployment entry point must always run on the host.
        .env("CARGO_BUILD_TARGET", "wasm32-unknown-unknown")
        .env("CARGO_PROFILE_DEV_DEBUG", "0")
        .env("CLOUDFLARE_API_TOKEN", "test-token")
        .env("SPELTER_FUNCTION", "not-a-deployment");
    command
}

fn run(dir: &Path, args: &[&str]) -> Output {
    cli(dir).args(args).output().unwrap()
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
    // The host may not have the application's build toolchain or its credentials.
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
            let cloud = Cloudflare::with_wrangler();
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

    // A module edit is picked up by Cargo on the next invocation.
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
            assert!(std::env::var_os("SPELTER_FUNCTION").is_none());
            assert_eq!(std::env::args().skip(1).collect::<Vec<_>>(), ["drift", "--json"]);
            std::process::exit(2);
        }
    "#,
    )
    .unwrap();
    let result = run(&nested, &["drift", "--json"]);
    assert_eq!(
        result.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!root.join("target/spelter/Cargo.toml").exists());
    fs::write(root.join("spelter.rs"), "compile_error!(\"unexpected\");").unwrap();
    let error = run(root, &["deploy", "--yes"]);
    assert!(!error.status.success());
    assert!(String::from_utf8_lossy(&error.stderr).contains("two Spelter entry points"));
    assert!(!run(root, &["--help"]).status.success());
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
    assert!(String::from_utf8_lossy(&error.stderr).contains("no stack found"));
    assert!(run(&nested, &["--help"]).status.success());
    assert!(!root.join("target").exists());
}

#[test]
fn shared_cargo_caches_cannot_substitute_another_projects_stack() {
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
    }
    for expected in ["one", "two", "one"] {
        let result = cli(&root.join(expected))
            .env("CARGO_TARGET_DIR", root.join("shared-target"))
            .env("CARGO_BUILD_BUILD_DIR", root.join("shared-build"))
            .arg("document")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), expected);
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
