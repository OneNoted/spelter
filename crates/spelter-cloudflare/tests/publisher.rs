//! Exercise the real CLI with a valid format 3 release and no provider session.
use std::{fs, path::Path, process::Command};

use serde_json::json;
use spelter::Artifact;

fn release(path: &Path) {
    let contract = "demo::Worker\nTITLE=String\n";
    // The record the derive writes into the module for the handler's
    // struct of bindings, which the publisher compares with the review.
    let record = "demo::Worker\ntitle=vars :: Var < Title >\n\0";
    let mut wasm = wasm_encoder::Module::new();
    wasm.section(&wasm_encoder::CustomSection {
        name: "spelter.bindings.v1".into(),
        data: record.as_bytes().into(),
    });
    let modules = path.join("modules");
    fs::create_dir(&modules).unwrap();
    fs::write(modules.join("index.js"), "export default {};").unwrap();
    fs::write(modules.join("index_bg.wasm"), wasm.finish()).unwrap();
    let manifest = json!({
        "format": 3, "stage": "prod", "assets": null,
        "modules": Artifact::from_path(modules).unwrap().digest,
        "site": {
            "stack": "demo", "domain": "example.org",
            "compatibility_date": "2026-10-01", "contract": contract,
            "record": {"demo::Worker": [
                {"field": "title", "type": "vars :: Var < Title >", "binding": "TITLE", "kind": "String"}
            ]},
            "bindings": {"TITLE": {"type": "plain_text", "text": "never-echo-this-value"}}
        }
    });
    fs::write(path.join("release.json"), manifest.to_string()).unwrap();
}

#[test]
fn no_checker_stops_publication_before_requesting_a_state_session() {
    let dir = tempfile::tempdir().unwrap();
    release(dir.path());
    for offline in [true, false] {
        let output = Command::new(env!("CARGO_BIN_EXE_spelter-publish"))
            .env_clear()
            .env("SPELTER_STACK", "demo")
            .env("SPELTER_DOMAIN", "example.org")
            .env("PATH", dir.path())
            .args(offline.then_some("--check"))
            .arg(dir.path())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("cannot run the Worker policy"), "{error}");
        assert!(!error.contains("never-echo"));
    }
}
