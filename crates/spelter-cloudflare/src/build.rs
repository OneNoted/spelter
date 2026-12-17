//! Build the program into the module every Worker of the stack runs.
//!
//! The module is the program's own binary, compiled for WebAssembly with
//! `--cfg spelter_function` so that it carries no deployer. wasm-bindgen
//! runs its `main` when the module starts, and `main` returns the `App`;
//! the module's entry points then serve whichever Worker Cloudflare says
//! it is. A user's crate needs no library target, no `crate-type` and no
//! second `main` for this.
//!
//! The module is built once per plan and shared by every Worker. Each
//! Worker then checks it: the module records, for every struct of
//! bindings it was compiled with, the fields it has, and those must be
//! the fields the deployer declared.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Deserialize;
use spelter::{Artifact, BindingContract, Bindings, Error, Output, Result, ResultExt};

use crate::worker::Worker;

/// The custom section `#[derive(Bindings)]` writes in a WebAssembly build.
const SECTION: &str = "spelter.bindings.v1";

tokio::task_local! {
    /// Set while a local development session deploys: build quickly, for
    /// debugging, instead of optimized for upload.
    pub(crate) static LOCAL: bool;
}

/// The module of the Worker whose handlers are given `B`, checked against
/// what `B` declares.
pub(crate) fn module<B: Bindings<Worker>>() -> Output<Artifact> {
    let contract = B::CONTRACT;
    Output::shared(Module).try_map(move |module: Artifact| {
        check(&module, &contract)?;
        Ok(module)
    })
}

/// Every Worker of a stack runs the same module, so the build is shared.
#[derive(PartialEq, Eq)]
struct Module;

#[cfg(test)]
tokio::task_local! {
    /// A module built beforehand, for tests whose binary is not a stack.
    pub(crate) static PREBUILT: Artifact;
}

impl spelter::Computation for Module {
    type Output = Artifact;

    async fn run(&self) -> Result<Artifact> {
        #[cfg(test)]
        if let Ok(module) = PREBUILT.try_with(Clone::clone) {
            return Ok(module);
        }
        let local = LOCAL.try_with(|local| *local).unwrap_or(false);
        tokio::task::spawn_blocking(move || build_program(local)).await?
    }
}

/// Build the running program's binary into a Worker module. `local`
/// builds for debugging instead of for upload. This blocks.
pub(crate) fn build_program(local: bool) -> Result<Artifact> {
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| Error::msg("could not determine which package to build"))?;
    // The binary that is running is the stack, unless a test deploys a
    // stack's program from elsewhere and names it.
    let bin = std::env::var("SPELTER_WORKER_BIN")
        .ok()
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|path| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
        })
        .ok_or_else(|| Error::msg("could not determine the name of the running binary"))?;
    let workspace = workspace(&manifest_dir)?;
    let wasm = compile(&workspace, &manifest_dir, &bin, local)?;
    // A development session keeps what its reloads build apart, so that
    // a reload never replaces the module a prepared configuration names.
    let cache = std::env::var_os(crate::dev::RELOAD_DIR)
        .filter(|_| local)
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.target_directory().join("spelter/workers"));
    package(&wasm, &cache, local)
}

/// The Cargo workspace of the package, as `cargo metadata` reports it.
fn workspace(manifest_dir: &Path) -> Result<spelter::CargoWorkspace> {
    let mut cargo = std::process::Command::new("cargo");
    spelter::cargo_environment(&mut cargo);
    let output = cargo
        .current_dir(manifest_dir)
        .args(["metadata", "--locked", "--no-deps", "--format-version=1"])
        .stdin(Stdio::null())
        .output()
        .context("running cargo metadata")?;
    if !output.status.success() {
        return Err(Error::invalid(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[derive(Deserialize)]
struct Message {
    reason: String,
    #[serde(default)]
    filenames: Vec<PathBuf>,
    #[serde(default)]
    target: Option<Target>,
    #[serde(default)]
    message: Option<Diagnostic>,
}

#[derive(Deserialize)]
struct Diagnostic {
    level: String,
    #[serde(default)]
    rendered: Option<String>,
}

/// Why building `bin` for WebAssembly failed, from the crates the compiler
/// reported errors in.
fn failure(bin: &str, failed: &[String]) -> String {
    let theirs: Vec<&String> = failed.iter().filter(|name| *name != bin).collect();
    if theirs.is_empty() {
        return format!(
            "building `{bin}` for WebAssembly failed in its own code; the compiler output is above. The program is also built for wasm32-unknown-unknown to run as its Workers, so it must compile there as well"
        );
    }
    let names = theirs
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "building `{bin}` for WebAssembly failed in {names}, which the program links; the compiler output is above. A Worker's module is the program built for wasm32-unknown-unknown, so everything the program links must build there, without threads, files, sockets or native libraries. Remove the dependency, or use one that supports wasm32"
    )
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
}

/// Compile `bin` for WebAssembly and return the path of the module.
fn compile(
    workspace: &spelter::CargoWorkspace,
    manifest_dir: &Path,
    bin: &str,
    local: bool,
) -> Result<PathBuf> {
    let mut command = std::process::Command::new("cargo");
    workspace.runtime_build(&mut command);
    // Its own directory, so that this build and a plain `cargo check
    // --target wasm32-unknown-unknown` do not keep invalidating each other.
    spelter::cargo_output_directory(
        &mut command,
        &workspace.target_directory().join("spelter/worker"),
    );
    remap_paths(&mut command, workspace.workspace_root());
    command.args([
        "build",
        "--bin",
        bin,
        "--target",
        "wasm32-unknown-unknown",
        // Diagnostics come as JSON, so a failure can name the crate; each
        // is printed as the compiler rendered it.
        "--message-format=json-diagnostic-rendered-ansi",
    ]);
    if !local {
        command.arg("--release");
    } else {
        command.env("CARGO_PROFILE_DEV_DEBUG", "0");
    }
    if is_ci() {
        command.arg("--locked");
    }
    let output = command
        .current_dir(manifest_dir)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("running cargo")?;
    let mut module = None;
    let mut failed = Vec::new();
    for line in output
        .stdout
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
    {
        let Ok(message) = serde_json::from_slice::<Message>(line) else {
            continue;
        };
        if message.reason == "compiler-message"
            && let Some(diagnostic) = &message.message
        {
            if let Some(rendered) = &diagnostic.rendered {
                eprint!("{rendered}");
            }
            if diagnostic.level == "error"
                && let Some(target) = &message.target
                && !failed.contains(&target.name)
            {
                failed.push(target.name.clone());
            }
        }
        if message.reason == "compiler-artifact"
            && let Some(target) = &message.target
            && target.name == bin
            && target.kind.iter().any(|k| k == "bin")
        {
            module = message
                .filenames
                .into_iter()
                .find(|path| path.extension().is_some_and(|e| e == "wasm"));
        }
    }
    if !output.status.success() {
        return Err(Error::msg(failure(bin, &failed)));
    }
    module.ok_or_else(|| Error::msg(format!("Cargo did not report a module for `{bin}`")))
}

fn is_ci() -> bool {
    std::env::var_os("CI").is_some_and(|value| {
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    })
}

/// Keep the developer's paths out of the module: panic locations name
/// files by a prefix that is the same on every machine.
fn remap_paths(command: &mut std::process::Command, root: &Path) {
    let mut flags = vec![format!("--remap-path-prefix={}=/app", root.display())];
    if let Some(home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
    {
        flags.push(format!("--remap-path-prefix={}=/cargo", home.display()));
    }
    // `runtime_build` put its flag in whichever variable cargo reads;
    // these go beside it.
    let set: BTreeMap<String, Option<String>> = command
        .get_envs()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect();
    if let Some(Some(encoded)) = set.get("CARGO_ENCODED_RUSTFLAGS") {
        let mut all: Vec<&str> = encoded.split('\x1f').filter(|f| !f.is_empty()).collect();
        all.extend(flags.iter().map(String::as_str));
        command.env("CARGO_ENCODED_RUSTFLAGS", all.join("\x1f"));
    } else if let Some(Some(plain)) = set.get("RUSTFLAGS") {
        command.env("RUSTFLAGS", format!("{plain} {}", flags.join(" ")));
    } else {
        let existing = set
            .get("CARGO_BUILD_RUSTFLAGS")
            .cloned()
            .flatten()
            .unwrap_or_default();
        command.env(
            "CARGO_BUILD_RUSTFLAGS",
            format!("{existing} {}", flags.join(" ")).trim(),
        );
    }
}

/// Only a program that can deploy contains this text. See
/// `spelter::DEPLOYER`.
fn carries_the_deployer(module: &[u8]) -> bool {
    let needle = spelter::DEPLOYER.as_bytes();
    module.windows(needle.len()).any(|window| window == needle)
}

/// Turn the compiled module into what a Worker uploads: wasm-bindgen's
/// glue as `bindings.js`, the module as `index_bg.wasm`, any JavaScript
/// snippets, and `index.js`, the entry that hands Cloudflare's events to
/// the module. The directory is named by its content.
fn package(wasm: &Path, cache: &Path, local: bool) -> Result<Artifact> {
    let bytes = fs::read(wasm).with_context(|| format!("reading {}", wasm.display()))?;
    if carries_the_deployer(&bytes) {
        return Err(Error::msg(format!(
            "{} was built with the deployer inside it, so `{}` did not reach the compiler. cargo takes compiler flags from one place only: if you set `target.wasm32-unknown-unknown.rustflags`, add the flag there",
            wasm.display(),
            spelter::RUNTIME_FLAGS.join(" ")
        )));
    }
    let mut bindgen = wasm_bindgen_cli_support::Bindgen::new();
    bindgen
        .input_bytes("index", bytes)
        .out_name("index")
        .typescript(false)
        .reset_state_function(true)
        .force_enable_abort_handler(true)
        .remove_producers_section(true);
    bindgen
        .module(true)
        .map_err(|error| Error::msg(format!("wasm-bindgen: {error}")))?;
    if !local {
        bindgen.remove_name_section(true);
    }
    let mut output = bindgen
        .generate_output()
        .map_err(|error| Error::msg(format!("wasm-bindgen: {error:#}")))?;
    fs::create_dir_all(cache)?;
    let staging = tempfile::tempdir_in(cache)?;
    let dir = staging.path();
    fs::write(dir.join("bindings.js"), output.js())?;
    fs::write(dir.join("index_bg.wasm"), output.wasm_mut().emit_wasm())?;
    for (identifier, list) in output.snippets() {
        for (i, js) in list.iter().enumerate() {
            let path = dir
                .join("snippets")
                .join(identifier)
                .join(format!("inline{i}.js"));
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, js)?;
        }
    }
    for (path, contents) in output.local_modules() {
        let path = dir.join("snippets").join(path);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, contents)?;
    }
    fs::write(dir.join("index.js"), include_str!("build/entry.mjs"))?;
    pin(staging, cache)
}

/// The module as one JavaScript file and the WebAssembly, the two files
/// a `Website` release holds. The WebAssembly keeps the record of its
/// bindings that the derive wrote, which the publisher checks.
pub(crate) fn single_file(module: &Artifact, into: &Path) -> Result<()> {
    let files = module.read_dir()?;
    let glue = std::str::from_utf8(
        files
            .get(Path::new("bindings.js"))
            .ok_or_else(|| Error::invalid("the module has no bindings.js"))?,
    )
    .map_err(|_| Error::invalid("bindings.js is not UTF-8"))?;
    let snippets: BTreeMap<String, String> = files
        .iter()
        .filter(|(path, _)| path.starts_with("snippets"))
        .map(|(path, bytes)| {
            let path = path.to_string_lossy().replace('\\', "/");
            let text = String::from_utf8(bytes.clone())
                .map_err(|_| Error::invalid(format!("{path} is not UTF-8")))?;
            Ok((path, text))
        })
        .collect::<Result<_>>()?;
    fs::write(
        into.join("index.js"),
        format!(
            "{}\n{}",
            inline_snippets(glue, &snippets)?,
            include_str!("build/single.mjs")
        ),
    )?;
    fs::copy(
        module.path.join("index_bg.wasm"),
        into.join("index_bg.wasm"),
    )?;
    Ok(())
}

/// wasm-bindgen's glue with its JavaScript snippets inlined, for a release
/// that holds one JavaScript file. A snippet is a small module of its own
/// whose exports the glue imports; each becomes an object the glue reads
/// them from. Only the shapes wasm-bindgen writes are accepted: named
/// `export const`, `function`, `class` or `let`, and imports from the
/// runtime's own `cloudflare:` modules.
fn inline_snippets(glue: &str, snippets: &BTreeMap<String, String>) -> Result<String> {
    let mut imports: Vec<String> = Vec::new();
    let mut objects = String::new();
    let mut names = BTreeMap::new();
    for (index, (path, source)) in snippets.iter().enumerate() {
        let object = format!("__spelterSnippet{index}");
        let mut exported = Vec::new();
        let mut body = String::new();
        for line in source.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("import ") {
                if !trimmed.contains("from 'cloudflare:") && !trimmed.contains("from \"cloudflare:")
                {
                    return Err(Error::invalid(format!(
                        "{path} imports a module a single-file release cannot carry"
                    )));
                }
                let import = trimmed.trim_end_matches(';').to_owned() + ";";
                if !glue.contains(&import) && !imports.contains(&import) {
                    imports.push(import);
                }
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("export ") {
                let name = ["const ", "let ", "function ", "class ", "async function "]
                    .iter()
                    .find_map(|keyword| rest.strip_prefix(keyword))
                    .and_then(|rest| {
                        let end = rest
                            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                            .unwrap_or(rest.len());
                        (end > 0).then(|| rest[..end].to_owned())
                    })
                    .ok_or_else(|| {
                        Error::invalid(format!(
                            "{path} exports in a form a single-file release cannot inline"
                        ))
                    })?;
                exported.push(name);
                body.push_str(rest);
            } else {
                body.push_str(line);
            }
            body.push('\n');
        }
        objects.push_str(&format!(
            "const {object} = (() => {{\n{body}return {{ {} }};\n}})();\n",
            exported.join(", ")
        ));
        names.insert(format!("./{path}"), object);
    }
    let mut out = String::new();
    for line in glue.lines() {
        let trimmed = line.trim();
        let from = trimmed
            .rsplit_once(" from ")
            .map(|(_, from)| from.trim_end_matches(';').trim_matches(['\'', '"']));
        match (
            trimmed.starts_with("import "),
            from.and_then(|from| names.get(from)),
        ) {
            (true, Some(object)) => {
                let what = trimmed["import ".len()..]
                    .rsplit_once(" from ")
                    .map(|(what, _)| what.trim())
                    .unwrap_or_default();
                if let Some(alias) = what.strip_prefix("* as ") {
                    out.push_str(&format!("const {} = {object};\n", alias.trim()));
                } else if what.starts_with('{') {
                    out.push_str(&format!(
                        "const {} = {object};\n",
                        what.replace(" as ", ": ")
                    ));
                } else {
                    return Err(Error::invalid(format!(
                        "the glue imports a snippet in a form a single-file release cannot inline: {trimmed}"
                    )));
                }
            }
            (true, None) if trimmed.contains("./snippets/") => {
                return Err(Error::invalid(format!(
                    "the glue imports a snippet that is missing: {trimmed}"
                )));
            }
            _ => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    Ok(format!("{}\n{objects}{out}", imports.join("\n")))
}

/// Append a custom section to a WebAssembly module.
#[cfg(test)]
fn custom_section(wasm: &mut Vec<u8>, name: &str, data: &[u8]) {
    fn leb(mut n: usize, out: &mut Vec<u8>) {
        loop {
            let byte = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }
    let mut payload = Vec::new();
    leb(name.len(), &mut payload);
    payload.extend_from_slice(name.as_bytes());
    payload.extend_from_slice(data);
    wasm.push(0);
    leb(payload.len(), wasm);
    wasm.extend_from_slice(&payload);
}

/// Keep the staged module under its digest. A module with the same
/// content is reused as it is.
fn pin(staging: tempfile::TempDir, cache: &Path) -> Result<Artifact> {
    let staged = Artifact::from_path(staging.path())?;
    let dest = cache.join(&staged.digest);
    if !dest.exists() {
        fs::rename(staging.path(), &dest)?;
    }
    let pinned = Artifact::from_path(dest)?;
    if pinned.digest != staged.digest {
        return Err(Error::conflict(format!(
            "the Worker module cache changed. Remove {} and plan again",
            cache.display()
        )));
    }
    Ok(pinned)
}

/// The structs of bindings the module was compiled with: by Rust path,
/// each field and the spelling of its type.
pub(crate) fn compiled_fields(wasm: &[u8]) -> Result<BTreeMap<String, Vec<(String, String)>>> {
    use wasmparser::{Parser, Payload};
    let mut structs = BTreeMap::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::CustomSection(section) =
            payload.map_err(|_| Error::invalid("the Worker module is not valid WebAssembly"))?
        else {
            continue;
        };
        if section.name() != SECTION {
            continue;
        }
        let text = std::str::from_utf8(section.data())
            .map_err(|_| Error::invalid("the module's binding contract is not UTF-8"))?;
        for entry in text.split('\0').filter(|entry| !entry.is_empty()) {
            let mut lines = entry.lines();
            let name = lines
                .next()
                .ok_or_else(|| Error::invalid("an empty binding contract in the module"))?;
            let fields = lines
                .map(|line| {
                    let (field, ty) = line
                        .split_once('=')
                        .ok_or_else(|| Error::invalid("a malformed binding contract"))?;
                    Ok((field.to_owned(), ty.to_owned()))
                })
                .collect::<Result<Vec<_>>>()?;
            // A struct compiled into two crates must have one shape.
            if let Some(previous) = structs.insert(name.to_owned(), fields.clone())
                && previous != fields
            {
                return Err(Error::invalid(format!(
                    "the module was compiled with two shapes of {name}"
                )));
            }
        }
    }
    Ok(structs)
}

/// The module must have been compiled with the bindings the deployer
/// declares: the same struct, the same fields, the same types, all the
/// way down. A field that only one of the two builds has, for example
/// behind `#[cfg(target_arch = "wasm32")]`, is caught here, before an
/// upload.
pub(crate) fn check(module: &Artifact, contract: &BindingContract) -> Result<()> {
    let wasm = fs::read(module.path.join("index_bg.wasm"))
        .with_context(|| format!("reading the module in {}", module.path.display()))?;
    let compiled = compiled_fields(&wasm)?;
    compare(&compiled, contract)
}

pub(crate) fn compare(
    compiled: &BTreeMap<String, Vec<(String, String)>>,
    contract: &BindingContract,
) -> Result<()> {
    let BindingContract::Fields(name, fields) = contract else {
        return Ok(());
    };
    let declared: Vec<(String, String)> = fields
        .iter()
        .map(|(field, ty, _)| ((*field).to_owned(), (*ty).to_owned()))
        .collect();
    let Some(built) = compiled.get(*name) else {
        // `()` and tuples have no derive. A struct of bindings always
        // records itself, so its absence means the module lacks it.
        if name.contains("::") {
            return Err(Error::invalid(format!(
                "the Worker module was not compiled with {name}; it declares different bindings than the deployer"
            )));
        }
        return Ok(());
    };
    if built != &declared {
        let describe = |fields: &[(String, String)]| {
            fields
                .iter()
                .map(|(field, ty)| format!("{field}: {ty}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(Error::invalid(format!(
            "Worker bindings differ for {name}. The module was compiled with [{}], the deployer declares [{}]",
            describe(built),
            describe(&declared)
        )));
    }
    for (_, _, child) in *fields {
        compare(compiled, child)?;
    }
    Ok(())
}

/// A module whose only content is this record of bindings, as
/// `#[derive(Bindings)]` writes it, for tests.
#[cfg(test)]
pub(crate) fn record_module(text: &str) -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    custom_section(&mut wasm, SECTION, text.as_bytes());
    wasm
}

/// A module carrying the record `#[derive(Bindings)]` would write for
/// `contract` and everything under it, for tests with a prebuilt module.
#[cfg(test)]
pub(crate) fn evidence(contract: &BindingContract) -> Vec<u8> {
    fn record(contract: &BindingContract, out: &mut String) {
        if let BindingContract::Fields(name, fields) = contract {
            out.push_str(name);
            out.push('\n');
            for (field, ty, _) in *fields {
                out.push_str(&format!("{field}={ty}\n"));
            }
            out.push('\0');
            for (_, _, child) in *fields {
                record(child, out);
            }
        }
    }
    let mut text = String::new();
    record(contract, &mut text);
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    custom_section(&mut wasm, SECTION, text.as_bytes());
    wasm
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(entries: &[&str]) -> Vec<u8> {
        let mut module = wasm_encoder::Module::new();
        for entry in entries {
            module.section(&wasm_encoder::CustomSection {
                name: SECTION.into(),
                data: entry.as_bytes().into(),
            });
        }
        module.finish()
    }

    const LEAF: BindingContract = BindingContract::Label("");
    const INNER: BindingContract =
        BindingContract::Fields("app::Inner", &[("flag", "Var < Flag >", LEAF)]);
    const OUTER: BindingContract = BindingContract::Fields(
        "app::Outer",
        &[
            ("notes", "kv :: Store < Notes >", LEAF),
            ("inner", "Inner", INNER),
        ],
    );

    #[test]
    fn the_module_must_carry_the_declared_fields_all_the_way_down() {
        let good = module(&[
            "app::Outer\nnotes=kv :: Store < Notes >\ninner=Inner\n\0app::Inner\nflag=Var < Flag >\n\0",
        ]);
        compare(&compiled_fields(&good).unwrap(), &OUTER).unwrap();
        for bad in [
            // A field that only the WebAssembly build has.
            "app::Outer\nnotes=kv :: Store < Notes >\ninner=Inner\nextra=u8\n\0app::Inner\nflag=Var < Flag >\n\0",
            // A nested struct that lost a field.
            "app::Outer\nnotes=kv :: Store < Notes >\ninner=Inner\n\0app::Inner\n\0",
            // The struct itself is missing.
            "app::Inner\nflag=Var < Flag >\n\0",
        ] {
            let compiled = compiled_fields(&module(&[bad])).unwrap();
            assert!(compare(&compiled, &OUTER).is_err(), "{bad:?}");
        }
        assert!(compiled_fields(&module(&["app::A\nx=u8\n\0", "app::A\ny=u8\n\0"])).is_err());
    }

    #[test]
    fn snippets_are_inlined_in_the_shapes_wasm_bindgen_writes() {
        let glue = "import { state } from './snippets/worker-1/inline0.js';\nimport { tracing } from 'cloudflare:workers';\nimport * as import1 from \"./snippets/worker-sys-2/inline0.js\"\nimport source wasmModule from \"./index_bg.wasm\";\nexport function fetch() { return import1.isActiveSpan(state); }\n";
        let snippets = BTreeMap::from([
            (
                "snippets/worker-1/inline0.js".to_owned(),
                "\nexport const state = globalThis.__worker_init_state = { criticalError: false, instanceId: 0 };\n".to_owned(),
            ),
            (
                "snippets/worker-sys-2/inline0.js".to_owned(),
                "\nimport { tracing } from 'cloudflare:workers';\nexport function isActiveSpan(span) {\n  try { return tracing.getActiveSpan() === span; } catch { return false; }\n}\n".to_owned(),
            ),
        ]);
        let single = inline_snippets(glue, &snippets).unwrap();
        assert!(!single.contains("./snippets/"));
        assert_eq!(
            single
                .matches("import { tracing } from 'cloudflare:workers';")
                .count(),
            1
        );
        assert!(single.contains("const { state } = __spelterSnippet0;"));
        assert!(single.contains("const import1 = __spelterSnippet1;"));
        assert!(single.contains("return { isActiveSpan };"));
        assert!(single.contains("import source wasmModule from \"./index_bg.wasm\";"));
        let foreign = BTreeMap::from([(
            "snippets/x/inline0.js".to_owned(),
            "import x from 'https://example.org/x.js';\nexport const y = x;\n".to_owned(),
        )]);
        assert!(
            inline_snippets("import { y } from './snippets/x/inline0.js';\n", &foreign).is_err()
        );
        let default = BTreeMap::from([(
            "snippets/x/inline0.js".to_owned(),
            "export default 1;\n".to_owned(),
        )]);
        assert!(inline_snippets("import x from './snippets/x/inline0.js';\n", &default).is_err());
    }

    #[test]
    fn an_appended_section_is_read_back() {
        let mut wasm = module(&[]);
        custom_section(&mut wasm, SECTION, b"app::A\nx=u8\n\0");
        assert_eq!(
            compiled_fields(&wasm).unwrap()["app::A"],
            [("x".to_owned(), "u8".to_owned())]
        );
    }

    #[test]
    fn a_failed_build_names_the_crate_that_does_not_build_for_wasm32() {
        let theirs = failure("edge", &["mio".into(), "edge".into()]);
        assert!(theirs.contains("failed in `mio`"), "{theirs}");
        assert!(theirs.contains("everything the program links must build there"));
        let own = failure("edge", &["edge".into()]);
        assert!(own.contains("in its own code"), "{own}");
    }

    #[test]
    fn a_module_that_can_deploy_is_refused() {
        let mut bytes = b"\0asm".to_vec();
        assert!(!carries_the_deployer(&bytes));
        bytes.extend_from_slice(spelter::DEPLOYER.as_bytes());
        assert!(carries_the_deployer(&bytes));
    }
}
