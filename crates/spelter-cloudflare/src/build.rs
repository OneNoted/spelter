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
use std::sync::{Mutex, OnceLock};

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

/// Pre-built local Wasm binary from a parallel `cargo spelter dev` startup.
pub(crate) const PREBUILT_WASM: &str = "SPELTER_PREBUILT_WASM";
/// Pre-packaged local Worker module from a parallel `dev` reload.
pub(crate) const PREBUILT_MODULE: &str = "SPELTER_PREBUILT_MODULE";

/// Build the running program's binary into a Worker module. `local`
/// builds for debugging instead of for upload. This blocks.
pub(crate) fn build_program(local: bool) -> Result<Artifact> {
    if local
        && let Some(dir) = std::env::var_os(PREBUILT_MODULE)
        && Path::new(&dir).join("index.js").is_file()
    {
        return Artifact::from_path(dir);
    }
    let manifest_dir = manifest_dir()?;
    let bin = worker_bin()?;
    let workspace = workspace(&manifest_dir)?;
    let wasm = match std::env::var_os(PREBUILT_WASM)
        .filter(|_| local)
        .map(PathBuf::from)
        .filter(|path| path.is_file())
    {
        Some(path) => path,
        None => compile(&workspace, &manifest_dir, &bin, local)?,
    };
    // A development session keeps what its reloads build apart, so that
    // a reload never replaces the module a prepared configuration names.
    let cache = std::env::var_os(crate::dev::RELOAD_DIR)
        .filter(|_| local)
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.target_directory().join("spelter/workers"));
    package(&wasm, &cache, local)
}

fn manifest_dir() -> Result<PathBuf> {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| Error::msg("could not determine which package to build"))
}

fn worker_bin() -> Result<String> {
    // The binary that is running is the stack, unless a test deploys a
    // stack's program from elsewhere and names it.
    std::env::var("SPELTER_WORKER_BIN")
        .ok()
        .or_else(|| {
            std::env::current_exe().ok().and_then(|path| {
                let stem = path.file_stem()?.to_string_lossy();
                Some(stem.strip_suffix(" (deleted)").unwrap_or(&stem).to_owned())
            })
        })
        .ok_or_else(|| Error::msg("could not determine the name of the running binary"))
}

/// Compile and package the local Worker module asynchronously so `dev` can
/// run it in parallel with the native stack rebuild and cancel it on drop.
pub(crate) async fn build_local_module(
    workspace: &spelter::CargoWorkspace,
    cache: &Path,
) -> std::result::Result<Artifact, Unbuilt> {
    let manifest_dir = manifest_dir()?;
    let bin = worker_bin()?;
    let wasm = compile_async(workspace, &manifest_dir, &bin).await?;
    let cache = cache.to_path_buf();
    let packaged = tokio::task::spawn_blocking(move || package(&wasm, &cache, true))
        .await
        .map_err(Error::from)?;
    Ok(packaged?)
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

/// Pinned `wasm-bindgen` version matching `Cargo.toml`.
const WASM_BINDGEN_VERSION: &str = "0.2.130";

/// Environment variable Cargo reads for `wasm32-unknown-unknown` target flags
/// without applying them to host proc-macros or build scripts.
const WASM_RUSTFLAGS: &str = "CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS";

fn compile_command(
    workspace: &spelter::CargoWorkspace,
    manifest_dir: &Path,
    bin: &str,
    local: bool,
) -> std::process::Command {
    let mut command = std::process::Command::new("cargo");
    spelter::cargo_environment(&mut command);
    // Keep Worker Wasm artifacts in their own target directory so `dev` can
    // compile host and Wasm in parallel without contending on `.cargo-lock`,
    // while `dev`, `check`, `plan`, and `build` share the same host units.
    spelter::cargo_output_directory(
        &mut command,
        &workspace.target_directory().join("spelter/worker"),
    );
    configure_wasm_flags(&mut command, workspace.workspace_root(), local);
    command.args([
        "build",
        "--bin",
        bin,
        "--target",
        "wasm32-unknown-unknown",
        // Diagnostics come as JSON, so a failure can name the crate; each
        // is printed as the compiler rendered it, in colour only where
        // colour will be shown.
        if colour() {
            "--message-format=json-diagnostic-rendered-ansi"
        } else {
            "--message-format=json"
        },
    ]);
    if !local {
        command.arg("--release");
    } else {
        command.env("CARGO_PROFILE_DEV_DEBUG", "0");
    }
    if is_ci() {
        command.arg("--locked");
    }
    let json = std::env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--json");
    if json {
        command.arg("--quiet");
    }
    command
        .current_dir(manifest_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if json {
            Stdio::null()
        } else {
            Stdio::inherit()
        });
    command
}

/// Whether diagnostics should carry colour: the terminal shows it and the
/// user has not asked for none (<https://no-color.org>).
fn colour() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

/// A module that did not build: what the compiler said, not yet printed,
/// and the error. Local dev builds the native program beside the module
/// from the same source, and the native build prints as it goes, so what
/// both would say is printed once.
pub(crate) struct Unbuilt {
    pub said: String,
    pub error: Error,
}

impl From<Error> for Unbuilt {
    fn from(error: Error) -> Self {
        Unbuilt {
            said: String::new(),
            error,
        }
    }
}

/// The module Cargo built, and everything the compiler said on the way.
fn parse_compile_output(bin: &str, output: &std::process::Output) -> (Result<PathBuf>, String) {
    let mut module = None;
    let mut failed = Vec::new();
    let mut said = String::new();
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
                said.push_str(rendered);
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
        return (Err(Error::msg(failure(bin, &failed))), said);
    }
    let module =
        module.ok_or_else(|| Error::msg(format!("Cargo did not report a module for `{bin}`")));
    (module, said)
}

/// Compile `bin` for WebAssembly and return the path of the module.
fn compile(
    workspace: &spelter::CargoWorkspace,
    manifest_dir: &Path,
    bin: &str,
    local: bool,
) -> Result<PathBuf> {
    let output = compile_command(workspace, manifest_dir, bin, local)
        .spawn()
        .context("running cargo")?
        .wait_with_output()
        .context("waiting for cargo")?;
    let (module, said) = parse_compile_output(bin, &output);
    eprint!("{said}");
    module
}

async fn compile_async(
    workspace: &spelter::CargoWorkspace,
    manifest_dir: &Path,
    bin: &str,
) -> std::result::Result<PathBuf, Unbuilt> {
    let command =
        tokio::process::Command::from(compile_command(workspace, manifest_dir, bin, true));
    let output = spelter::Build::start(command)
        .context("running cargo")?
        .output()
        .await
        .context("waiting for cargo")?;
    let (module, said) = parse_compile_output(bin, &output);
    module.map_err(|error| Unbuilt { said, error })
}

fn is_ci() -> bool {
    std::env::var_os("CI").is_some_and(|value| {
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    })
}

/// Pass `--cfg spelter_function` (and `--remap-path-prefix` for uploads)
/// to the `wasm32-unknown-unknown` target without splitting host proc-macros
/// or build scripts. Local development omits path remapping so `dev` and
/// `cargo spelter check` share compiled Wasm units.
fn configure_wasm_flags(command: &mut std::process::Command, root: &Path, local: bool) {
    let mut flags: Vec<String> = spelter::RUNTIME_FLAGS
        .iter()
        .map(|flag| (*flag).to_owned())
        .collect();
    if !local {
        flags.push(format!("--remap-path-prefix={}=/app", root.display()));
        if let Some(home) = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
        {
            flags.push(format!("--remap-path-prefix={}=/cargo", home.display()));
        }
    }
    // Cargo ignores target-specific rustflags when CARGO_ENCODED_RUSTFLAGS or
    // RUSTFLAGS is set, so append there if present; otherwise target wasm32.
    if let Ok(encoded) = std::env::var("CARGO_ENCODED_RUSTFLAGS") {
        let mut all: Vec<String> = encoded
            .split('\x1f')
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect();
        all.extend(flags);
        command.env("CARGO_ENCODED_RUSTFLAGS", all.join("\x1f"));
    } else if let Ok(plain) = std::env::var("RUSTFLAGS") {
        command.env("RUSTFLAGS", format!("{plain} {}", flags.join(" ")));
    } else {
        let existing = std::env::var(WASM_RUSTFLAGS).unwrap_or_default();
        command.env(
            WASM_RUSTFLAGS,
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

/// The matching `wasm-bindgen` CLI on `PATH`, if installed, for local
/// modules. It runs compiled with optimizations, whereas the in-process
/// library runs at the stack's own dev optimization level.
fn bindgen_cli() -> Option<&'static Path> {
    static CLI: OnceLock<Option<PathBuf>> = OnceLock::new();
    CLI.get_or_init(|| {
        let mut command = std::process::Command::new("wasm-bindgen");
        spelter::tool_environment(&mut command);
        let output = command
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let version = String::from_utf8_lossy(&output.stdout);
        (version.trim() == format!("wasm-bindgen {WASM_BINDGEN_VERSION}"))
            .then(|| PathBuf::from("wasm-bindgen"))
    })
    .as_deref()
}

fn package_with_cli(cli: &Path, wasm: &Path, dir: &Path, local: bool) -> Result<()> {
    let mut command = std::process::Command::new(cli);
    spelter::tool_environment(&mut command);
    command
        .args([
            "--target",
            "module",
            "--out-name",
            "index",
            "--no-typescript",
            "--omit-default-module-path",
            "--experimental-reset-state-function",
            "--force-enable-abort-handler",
            "--remove-producers-section",
        ])
        .arg("--out-dir")
        .arg(dir);
    if !local {
        command.arg("--remove-name-section");
    }
    command.arg(wasm).stdin(Stdio::null()).stdout(Stdio::null());
    let output = command.output().context("running wasm-bindgen")?;
    if !output.status.success() {
        return Err(Error::msg(format!(
            "wasm-bindgen: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    fs::rename(dir.join("index.js"), dir.join("bindings.js"))?;
    Ok(())
}

fn package_in_process(bytes: Vec<u8>, dir: &Path, local: bool) -> Result<()> {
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
    Ok(())
}

/// Turn the compiled module into what a Worker uploads: wasm-bindgen's
/// glue as `bindings.js`, the module as `index_bg.wasm`, any JavaScript
/// snippets, and `index.js`, the entry that hands Cloudflare's events to
/// the module. The directory is named by its content.
fn package(wasm: &Path, cache: &Path, local: bool) -> Result<Artifact> {
    let bytes = fs::read(wasm).with_context(|| format!("reading {}", wasm.display()))?;
    if carries_the_deployer(&bytes) {
        return Err(Error::msg(format!(
            "{} was built with the deployer inside it, so `{}` did not reach the compiler. cargo takes compiler flags from one place only, and something set them elsewhere after Spelter did: check `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS` and any cargo wrapper for the wasm32 build",
            wasm.display(),
            spelter::RUNTIME_FLAGS.join(" ")
        )));
    }
    fs::create_dir_all(cache)?;
    let staging = tempfile::tempdir_in(cache)?;
    let dir = staging.path();
    // A module that is uploaded, pinned or written out must not depend on
    // what happens to be installed: the tool writes the same Wasm as the
    // library and lays its JavaScript out differently, which changes the
    // module's digest. Only a local module, which nothing records, takes
    // the faster tool.
    match bindgen_cli().filter(|_| local) {
        Some(cli) => package_with_cli(cli, wasm, dir, local)?,
        None => package_in_process(bytes, dir, local)?,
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
    if !dest.exists() && fs::rename(staging.path(), &dest).is_ok() {
        return Ok(Artifact {
            path: std::path::absolute(dest)?,
            digest: staged.digest,
        });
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

type CompiledContracts = BTreeMap<String, Vec<(String, String)>>;

/// The module must have been compiled with the bindings the deployer
/// declares: the same struct, the same fields, the same types, all the
/// way down. A field that only one of the two builds has, for example
/// behind `#[cfg(target_arch = "wasm32")]`, is caught here, before an
/// upload.
pub(crate) fn check(module: &Artifact, contract: &BindingContract) -> Result<()> {
    static CACHE: OnceLock<Mutex<Option<(String, CompiledContracts)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let compiled = {
        let guard = cache.lock().unwrap();
        guard
            .as_ref()
            .filter(|(digest, _)| digest == &module.digest)
            .map(|(_, fields)| fields.clone())
    };
    let compiled = match compiled {
        Some(fields) => fields,
        None => {
            let wasm = fs::read(module.path.join("index_bg.wasm"))
                .with_context(|| format!("reading the module in {}", module.path.display()))?;
            let fields = compiled_fields(&wasm)?;
            *cache.lock().unwrap() = Some((module.digest.clone(), fields.clone()));
            fields
        }
    };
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
