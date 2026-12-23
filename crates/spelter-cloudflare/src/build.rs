use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;
use spelter::{Artifact, BindingContract, Bindings, Error, Output, Result, ResultExt};

use crate::worker::Worker;

const SECTION: &str = "spelter.bindings.v1";

tokio::task_local! {
    pub(crate) static LOCAL: bool;
}

pub(crate) fn assets(path: PathBuf) -> Output<Artifact> {
    Output::compute(move || {
        let path = path.clone();
        async move {
            let package = crate::local::package();
            tokio::task::spawn_blocking(move || pin_assets(&package, &path)).await?
        }
    })
}

fn pin_assets(package: &Path, dir: &Path) -> Result<Artifact> {
    let path = package.join(dir);
    let cache = workspace(package)?.target_directory();
    let fixtures = crate::local::fixtures_in(package)?;
    crate::remote::check_assets(&cache, &path, fixtures.as_deref())?;
    Artifact::from_path(path)
}

pub(crate) fn module<B: Bindings<Worker>>() -> Output<Artifact> {
    let contract = B::CONTRACT;
    Output::shared(Module).try_map(move |module: Artifact| {
        check(&module, &contract)?;
        Ok(module)
    })
}

#[derive(PartialEq, Eq)]
struct Module;

#[cfg(any(test, feature = "testing"))]
tokio::task_local! {
    pub(crate) static PREBUILT: Artifact;
}

impl spelter::Computation for Module {
    type Output = Artifact;

    async fn run(&self) -> Result<Artifact> {
        #[cfg(any(test, feature = "testing"))]
        if let Ok(module) = PREBUILT.try_with(Clone::clone) {
            return Ok(module);
        }
        let local = LOCAL.try_with(|local| *local).unwrap_or(false);
        tokio::task::spawn_blocking(move || build_program(local)).await?
    }
}

pub(crate) const PREBUILT_WASM: &str = "SPELTER_PREBUILT_WASM";
pub(crate) const PREBUILT_MODULE: &str = "SPELTER_PREBUILT_MODULE";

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

const WASM_BINDGEN_VERSION: &str = "0.2.130";

/// Environment variable Cargo reads for `wasm32-unknown-unknown` [target flags](https://doc.rust-lang.org/cargo/reference/config.html#buildrustflags)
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

fn colour() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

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
    // RUSTFLAGS is set.
    // https://doc.rust-lang.org/cargo/reference/config.html#buildrustflags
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

fn carries_the_deployer(module: &[u8]) -> bool {
    let needle = spelter::DEPLOYER.as_bytes();
    module.windows(needle.len()).any(|window| window == needle)
}

fn reindenting_bindgen_cli() -> Option<&'static Path> {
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

fn package_with_cli(cli: &Path, wasm: &Path, dir: &Path) -> Result<()> {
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
    // The CLI writes the glue re-indented, `Output::js` as generated, so a module the CLI packs has another digest.
    // https://docs.rs/crate/wasm-bindgen-cli-support/0.2.130/source/src/lib.rs#950
    match reindenting_bindgen_cli().filter(|_| local) {
        Some(cli) => package_with_cli(cli, wasm, dir)?,
        None => package_in_process(bytes, dir, local)?,
    }
    fs::write(dir.join("index.js"), include_str!("build/entry.mjs"))?;
    pin(staging, cache)
}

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

#[cfg(any(test, feature = "testing"))]
fn custom_section(wasm: &mut Vec<u8>, name: &str, data: &[u8]) {
    use wasm_encoder::{CustomSection, Encode, Section};
    let section = CustomSection {
        name: name.into(),
        data: data.into(),
    };
    wasm.push(section.id());
    section.encode(wasm);
}

// A cache of `target` can delete the files of an entry and keep its directory.
// https://github.com/Swatinem/rust-cache/blob/v2.9.3/src/cleanup.ts#L11-L38
pub(crate) fn pin(staging: tempfile::TempDir, cache: &Path) -> Result<Artifact> {
    let digest = Artifact::from_path(staging.path())?.digest;
    let path = std::path::absolute(cache.join(&digest))?;
    let lock = fs::File::options()
        .create(true)
        .append(true)
        .open(cache.join("pin.lock"))?;
    lock.lock()?;
    let whole = || Artifact::from_path(&path).is_ok_and(|entry| entry.digest == digest);
    if !whole() {
        let damaged = tempfile::tempdir_in(cache)?;
        let _ = fs::rename(&path, damaged.path().join("entry"));
        fs::rename(staging.path(), &path)?;
    }
    Ok(Artifact { path, digest })
}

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

#[cfg(any(test, feature = "testing"))]
pub(crate) fn record_module(text: &str) -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    custom_section(&mut wasm, SECTION, text.as_bytes());
    wasm
}

#[cfg(any(test, feature = "testing"))]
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
    record_module(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_with_member(target_dir: Option<&str>) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let write = |file: &str, text: &str| {
            let file = path.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"site\"]\nresolver = \"3\"\n",
        );
        write(
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"site\"\nversion = \"0.1.0\"\n",
        );
        write(
            "site/Cargo.toml",
            "[package]\nname = \"site\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write("site/src/main.rs", "fn main() {}\n");
        write("site/public/index.html", "<p>home</p>");
        write("site/ai.fixtures.json", "{}");
        if let Some(target) = target_dir {
            write(
                ".cargo/config.toml",
                &format!("[build]\ntarget-dir = \"{target}\"\n"),
            );
        }
        root
    }

    #[test]
    fn assets_are_kept_apart_from_the_build_cache_and_fixtures_in_any_layout() {
        for target_dir in [None, Some("built")] {
            let root = workspace_with_member(target_dir);
            let site = root.path().join("site");
            assert!(!site.join("target").exists());
            let cache = workspace(&site).unwrap().target_directory();
            assert!(!cache.exists());
            let pinned = |dir: &Path| pin_assets(&site, dir).map_err(|e| e.to_string());
            assert!(pinned(Path::new("public")).is_ok());
            assert_eq!(
                pinned(Path::new(".")).unwrap_err(),
                "keep local AI fixtures outside public assets"
            );
            if cache.starts_with(root.path()) {
                fs::remove_file(site.join("ai.fixtures.json")).unwrap();
                fs::create_dir_all(&cache).unwrap();
                assert_eq!(
                    pinned(cache.parent().unwrap()).unwrap_err(),
                    "public assets must be separate from the Worker build cache"
                );
            }
        }
    }

    #[test]
    fn a_build_replaces_a_cache_entry_that_no_longer_holds_what_it_is_named_after() {
        let cache = tempfile::tempdir().unwrap();
        let build = || {
            let staging = tempfile::tempdir_in(cache.path()).unwrap();
            fs::create_dir(staging.path().join("snippets")).unwrap();
            fs::write(staging.path().join("index.js"), "export default {};").unwrap();
            fs::write(staging.path().join("snippets/inline0.js"), "1;").unwrap();
            pin(staging, cache.path())
        };
        let first = build().unwrap();
        let whole = first.read_dir().unwrap();
        let emptied = |entry: &Path| {
            fs::remove_file(entry.join("index.js")).unwrap();
            fs::remove_file(entry.join("snippets/inline0.js")).unwrap();
        };
        let edited = |entry: &Path| fs::write(entry.join("index.js"), "changed").unwrap();
        let removed = |entry: &Path| fs::remove_dir_all(entry).unwrap();
        let untouched = |_: &Path| {};
        for damage in [&emptied as &dyn Fn(&Path), &edited, &removed, &untouched] {
            damage(&first.path);
            let again = build().unwrap();
            assert_eq!((&again.path, &again.digest), (&first.path, &first.digest));
            assert_eq!(again.read_dir().unwrap(), whole);
            let kept = fs::read_dir(cache.path()).unwrap();
            assert_eq!(
                kept.filter(|e| e.as_ref().unwrap().path().is_dir()).count(),
                1
            );
        }
    }

    #[test]
    fn a_build_never_takes_away_the_entry_another_just_made() {
        let cache = tempfile::tempdir().unwrap();
        for round in 0..100 {
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        let staging = tempfile::tempdir_in(cache.path()).unwrap();
                        fs::write(staging.path().join("index.js"), format!("{round};")).unwrap();
                        let made = pin(staging, cache.path()).unwrap();
                        for _ in 0..20 {
                            made.read_dir().unwrap();
                        }
                    });
                }
            });
        }
    }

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
            "app::Outer\nnotes=kv :: Store < Notes >\ninner=Inner\nextra=u8\n\0app::Inner\nflag=Var < Flag >\n\0",
            "app::Outer\nnotes=kv :: Store < Notes >\ninner=Inner\n\0app::Inner\n\0",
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
