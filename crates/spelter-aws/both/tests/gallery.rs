mod common;

use std::path::Path;

use common::module;
use serde_json::json;

#[test]
#[ignore = "scripts/check edge"]
fn a_worker_uses_s3_sqs_lambda_and_a_model_in_workerd() {
    let gallery = module(env!("CARGO_BIN_EXE_gallery"));
    let front = module(env!("CARGO_BIN_EXE_front-alone"));
    let (with, without) = (gallery.len(), front.len());
    assert!(
        with < without + 340_000,
        "{with} bytes with seven fields in AWS, {without} without"
    );
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("gallery");
    let modules = ["index.js", "bindings.js"].map(|name| {
        let name = json!(name);
        format!("(name = {name}, esModule = embed {name})")
    });
    let snippets = std::fs::read_dir(dir.join("snippets")).unwrap();
    let snippets = snippets.flat_map(|crates| {
        let path = crates.unwrap().path();
        std::fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
    });
    let mut files = Vec::new();
    let mut waiting: Vec<_> = snippets.collect();
    while let Some(path) = waiting.pop() {
        if path.is_dir() {
            waiting.extend(
                std::fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        } else {
            let name = json!(path.strip_prefix(&dir).unwrap().to_str().unwrap());
            files.push(format!("(name = {name}, esModule = embed {name})"));
        }
    }
    let variables = [
        ("SPELTER_FUNCTION", "Gallery"),
        ("SPELTER_STAGE", "prod"),
        ("AWS_REGION", "eu-north-1"),
        ("NOVA_MODEL", "eu.amazon.nova-micro-v1:0"),
        ("PHOTOS_BUCKET", "photos"),
        (
            "UPLOADED_QUEUE",
            "https://sqs.eu-north-1.amazonaws.com/1/uploaded",
        ),
        (
            "RESIZE_FUNCTION",
            "arn:aws:lambda:eu-north-1:1:function:resize:live",
        ),
    ];
    let variables =
        variables.map(|(name, text)| format!("(name = {}, text = {})", json!(name), json!(text)));
    let config = format!(
        r#"using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (services = [
  (name = "gallery", worker = (
    modules = [{}, {}, (name = "index_bg.wasm", wasm = embed "index_bg.wasm")],
    compatibilityDate = "2026-10-01",
    bindings = [(name = "AWS", service = (name = "test", entrypoint = "aws")), {}],
  )),
  (name = "test", worker = (
    modules = [(name = "gallery.js", esModule = embed "gallery.js")],
    compatibilityDate = "2026-10-01",
    compatibilityFlags = ["nodejs_compat"],
    bindings = [(name = "GALLERY", service = "gallery")],
  )),
]);
"#,
        modules.join(", "),
        files.join(", "),
        variables.join(", "),
    );
    std::fs::write(dir.join("gallery.js"), include_str!("gallery.js")).unwrap();
    std::fs::write(dir.join("test.capnp"), config).unwrap();
    let ran = std::process::Command::new("workerd")
        .args(["test", "test.capnp"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{said}");
    assert!(said.contains("[ PASS ]"), "{said}");
}
