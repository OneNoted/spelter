//! A standalone stack uses exactly the Rust SDK this command was built with.
//! Embed the SDK, its Worker policy and the manifests. Keep application state
//! and compiler-specific artifacts out of the executable.
use std::fmt::Write;
use std::path::Path;
use std::{env, fs, io};

fn sources(dir: &Path, files: &mut Vec<std::path::PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sources(&entry.path(), files)?;
        } else if entry.file_type()?.is_file()
            && (entry
                .path()
                .extension()
                .is_some_and(|s| s == "rs" || s == "mjs")
                || entry.file_name() == "queries.json")
        {
            files.push(entry.path());
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let mut files = Vec::new();
    for name in [
        "spelter",
        "spelter-cli",
        "spelter-core",
        "spelter-engine",
        "spelter-macros",
        "spelter-kubernetes",
        "spelter-cloudflare",
        "spelter-worker",
    ] {
        let dir = root.join("crates").join(name);
        println!("cargo:rerun-if-changed={}/src", dir.display());
        files.push(dir.join("Cargo.toml"));
        sources(&dir.join("src"), &mut files)?;
    }
    let examples = root.join("crates/spelter-kubernetes/examples");
    println!("cargo:rerun-if-changed={}", examples.display());
    sources(&examples, &mut files)?;
    let proof = root.join("crates/spelter-cloudflare/proof");
    files.push(proof.join("Worker.lean"));
    files.push(proof.join("lean-toolchain"));
    let common = root.join("crates/spelter-engine/proof");
    files.push(common.join("Approval.lean"));
    files.push(common.join("Grants.lean"));
    files.push(common.join("Report.lean"));
    files.push(common.join("lean-toolchain"));
    files.sort();
    let mut list = String::from("&[\n");
    for path in files {
        println!("cargo:rerun-if-changed={}", path.display());
        let name = path.strip_prefix(root).unwrap();
        writeln!(list, "({name:?}, include_bytes!({path:?}).as_slice()),").unwrap();
    }
    list.push(']');
    fs::write(
        Path::new(&env::var_os("OUT_DIR").unwrap()).join("sdk.rs"),
        list,
    )
}
