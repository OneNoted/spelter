//! Find one entry point. The stack itself is always a normal Rust executable.
//! In particular, this command never scans the application for resources.
use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

mod commands;
mod doctor;
mod scaffold;
mod sdk;

const BIN: &str = "spelter";
const WASM_RUSTFLAGS: &str = "CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS";

fn configure_wasm_flags(cargo: &mut Command) {
    // The same flag the module build sets. See `spelter::RUNTIME_FLAGS`.
    let flag = "--cfg spelter_function";
    if let Ok(encoded) = env::var("CARGO_ENCODED_RUSTFLAGS") {
        let mut all: Vec<String> = encoded
            .split('\x1f')
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect();
        all.extend(["--cfg", "spelter_function"].map(str::to_owned));
        cargo.env("CARGO_ENCODED_RUSTFLAGS", all.join("\x1f"));
    } else if let Ok(plain) = env::var("RUSTFLAGS") {
        cargo.env("RUSTFLAGS", format!("{plain} {flag}"));
    } else {
        let existing = env::var(WASM_RUSTFLAGS).unwrap_or_default();
        cargo.env(WASM_RUSTFLAGS, format!("{existing} {flag}").trim());
    }
}

fn configure_runtime_flags(cargo: &mut Command) {
    let flag = "--cfg spelter_function";
    if let Ok(encoded) = env::var("CARGO_ENCODED_RUSTFLAGS") {
        let mut all: Vec<String> = encoded
            .split('\x1f')
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect();
        all.extend(["--cfg", "spelter_function"].map(str::to_owned));
        cargo.env("CARGO_ENCODED_RUSTFLAGS", all.join("\x1f"));
    } else if let Ok(plain) = env::var("RUSTFLAGS") {
        cargo.env("RUSTFLAGS", format!("{plain} {flag}"));
    } else {
        let existing = env::var("CARGO_BUILD_RUSTFLAGS").unwrap_or_default();
        cargo.env("CARGO_BUILD_RUSTFLAGS", format!("{existing} {flag}").trim());
    }
}

enum Entry {
    Standalone,
    Cargo,
    Application(String),
}

impl Entry {
    fn binary(&self) -> &str {
        match self {
            Self::Application(name) => name,
            Self::Standalone | Self::Cargo => BIN,
        }
    }
}

struct Project<'a> {
    dir: &'a Path,
    entry: Entry,
    features: Option<Vec<String>>,
    /// The program declares Cloudflare Workers: it depends on
    /// `spelter-cloudflare`, and its binary is also built for WebAssembly.
    worker: bool,
    /// The program declares Kubernetes workloads: it depends on
    /// `spelter-kubernetes`, and its binary is also built for Linux musl.
    kubernetes: bool,
}

fn configured_bin(table: &toml::Table) -> io::Result<Option<String>> {
    let Some(value) = table
        .get("package")
        .and_then(|v| v.get("metadata"))
        .and_then(|v| v.get("spelter"))
        .and_then(|v| v.get("bin"))
    else {
        return Ok(None);
    };
    let name = value
        .as_str()
        .filter(|name| {
            !name.is_empty()
                && !name.starts_with('-')
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        })
        .ok_or_else(|| {
            io::Error::other("expected a Cargo binary name in package.metadata.spelter.bin")
        })?;
    Ok(Some(name.into()))
}

fn project(start: &Path) -> io::Result<Option<Project<'_>>> {
    for dir in start.ancestors() {
        // A module called src/spelter.rs (or the bin itself when the user
        // is in src/bin) is not a standalone stack.
        if !dir.join("Cargo.toml").is_file() {
            if dir.join(".git").exists() {
                break;
            }
            continue;
        }
        let standalone = dir.join("spelter.rs");
        let cargo = dir.join("src/bin/spelter.rs");
        // Standalone stacks do not require a valid host Cargo manifest.
        let source = std::fs::read_to_string(dir.join("Cargo.toml"))?;
        let table = source.parse::<toml::Table>().unwrap_or_default();
        let found = |entry| {
            let features = cargo_features(&table, dir, &entry)?;
            Ok(Some(Project {
                dir,
                entry,
                features,
                worker: declares_workers(&table),
                kubernetes: depends_on(&table, "spelter-kubernetes"),
            }))
        };
        if let Some(name) = configured_bin(&table)? {
            if standalone.is_file() || cargo.is_file() {
                return Err(io::Error::other(
                    "two Spelter entry points. Remove package.metadata.spelter.bin or the separate stack file",
                ));
            }
            return found(Entry::Application(name));
        }
        match (standalone.is_file(), cargo.is_file()) {
            (true, true) => {
                return Err(io::Error::other(format!(
                    "two Spelter entry points in {}. Keep either spelter.rs or src/bin/spelter.rs",
                    dir.display()
                )));
            }
            (true, false) => return found(Entry::Standalone),
            (false, true) => return found(Entry::Cargo),
            _ => {}
        }
        // A package whose own `main` is the stack: `fn main() -> App`.
        if let Some(name) = main_binary(&table, dir) {
            return found(Entry::Application(name));
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    Ok(None)
}

/// The binary built from `src/main.rs`, for a package that uses Spelter:
/// the package's name unless a `[[bin]]` entry names that file.
fn main_binary(table: &toml::Table, dir: &Path) -> Option<String> {
    if !dir.join("src/main.rs").is_file() || !depends_on(table, "spelter") {
        return None;
    }
    let bins = table.get("bin").and_then(toml::Value::as_array);
    for bin in bins.into_iter().flatten() {
        if bin.get("path").and_then(toml::Value::as_str) == Some("src/main.rs") {
            return bin.get("name")?.as_str().map(str::to_owned);
        }
    }
    let name = table.get("package")?.get("name")?.as_str()?;
    Some(name.to_owned())
}

/// The manifest lists `package` as a normal dependency, under its own
/// name or renamed.
fn depends_on(table: &toml::Table, package: &str) -> bool {
    table
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .is_some_and(|deps| {
            deps.iter().any(|(name, spec)| {
                name == package
                    || spec.get("package").and_then(toml::Value::as_str) == Some(package)
            })
        })
}

fn declares_workers(table: &toml::Table) -> bool {
    depends_on(table, "spelter-cloudflare")
}

// A root spelter.rs may be a Cargo target when it imports application code.
// Read only the explicit target. Standalone stacks remain independent of
// the application lockfile and target toolchain.
fn cargo_features(
    table: &toml::Table,
    dir: &Path,
    entry: &Entry,
) -> io::Result<Option<Vec<String>>> {
    let bins = table.get("bin").and_then(toml::Value::as_array);
    for bin in bins.into_iter().flatten() {
        if bin.get("name").and_then(toml::Value::as_str) != Some(entry.binary()) {
            continue;
        }
        let expected = match entry {
            Entry::Standalone => Some("spelter.rs"),
            Entry::Cargo => Some("src/bin/spelter.rs"),
            Entry::Application(_) => None,
        };
        let path = bin
            .get("path")
            .and_then(toml::Value::as_str)
            .unwrap_or("src/bin/spelter.rs");
        if expected.is_some_and(|expected| dir.join(path) != dir.join(expected)) {
            return Err(io::Error::other(
                "Cargo's spelter bin must point to the stack entry point",
            ));
        }
        let features = bin
            .get("required-features")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
            .map(str::to_owned)
            .collect();
        return Ok(Some(features));
    }
    Ok(None)
}

impl Project<'_> {
    /// Build the stack's binary for WebAssembly in local dev mode, to run
    /// beside the native host build on `cargo spelter dev`.
    fn worker_build(&self) -> io::Result<Command> {
        let target_dir = sdk::workspace_target(self.dir).join("spelter/worker");
        let mut cargo = sdk::cargo_in(self.dir, &target_dir);
        configure_wasm_flags(&mut cargo);
        if let Ok(jobs) = env::var("CARGO_BUILD_JOBS")
            && let Ok(n) = jobs.parse::<usize>()
        {
            cargo.env("CARGO_BUILD_JOBS", (n / 2).max(2).to_string());
        }
        cargo
            .env("CARGO_PROFILE_DEV_DEBUG", "0")
            .args([
                "build",
                "--quiet",
                "--target",
                "wasm32-unknown-unknown",
                "--message-format=json",
            ])
            .args(["--bin", self.entry.binary(), "--manifest-path"])
            .arg(self.dir.join("Cargo.toml"));
        if sdk::is_ci() {
            cargo.arg("--locked");
        }
        for feature in self.features.iter().flatten() {
            cargo.arg("--features").arg(feature);
        }
        Ok(cargo)
    }

    /// Build the stack's binary for Linux musl in local dev mode, to run
    /// beside the native host build on `cargo spelter dev`.
    fn kubernetes_build(&self) -> io::Result<Option<Command>> {
        let target = match env::consts::ARCH {
            "x86_64" => "x86_64-unknown-linux-musl",
            "aarch64" => "aarch64-unknown-linux-musl",
            _ => return Ok(None),
        };
        let target_dir = sdk::workspace_target(self.dir).join("spelter/kubernetes");
        let mut cargo = sdk::cargo_in(self.dir, &target_dir);
        configure_runtime_flags(&mut cargo);
        if let Ok(jobs) = env::var("CARGO_BUILD_JOBS")
            && let Ok(n) = jobs.parse::<usize>()
        {
            cargo.env("CARGO_BUILD_JOBS", (n / 2).max(2).to_string());
        }
        let linker_var = format!(
            "CARGO_TARGET_{}_LINKER",
            target.to_ascii_uppercase().replace('-', "_")
        );
        if env::var_os(&linker_var).is_none() {
            cargo.env(linker_var, "rust-lld");
        }
        cargo
            .args([
                "build",
                "--quiet",
                "--no-default-features",
                "--target",
                target,
                "--message-format=json",
                "--config",
                "profile.dev.debug=0",
                "--config",
                "profile.dev.strip=\"debuginfo\"",
            ])
            .args(["--bin", self.entry.binary(), "--manifest-path"])
            .arg(self.dir.join("Cargo.toml"));
        if sdk::is_ci() {
            cargo.arg("--locked");
        }
        for feature in self.features.iter().flatten() {
            cargo.arg("--features").arg(feature);
        }
        Ok(Some(cargo))
    }

    /// Type-check the stack's binary as its Workers are built: for
    /// WebAssembly, without the deployer. Uses the same target directory,
    /// target-scoped rustflags and debug setting as local `dev` so the two
    /// share host and Wasm units.
    fn worker_check(&self) -> io::Result<Command> {
        let target_dir = sdk::workspace_target(self.dir).join("spelter/worker");
        let mut cargo = sdk::cargo_in(self.dir, &target_dir);
        configure_wasm_flags(&mut cargo);
        cargo
            .env("CARGO_PROFILE_DEV_DEBUG", "0")
            .args(["check", "--target", "wasm32-unknown-unknown"])
            .args(["--bin", self.entry.binary(), "--manifest-path"])
            .arg(self.dir.join("Cargo.toml"));
        if machine_output() {
            cargo.arg("--quiet");
        }
        if sdk::is_ci() {
            cargo.arg("--locked");
        }
        for feature in self.features.iter().flatten() {
            cargo.arg("--features").arg(feature);
        }
        Ok(cargo)
    }

    fn host(&self, operation: &str) -> io::Result<Command> {
        let standalone = matches!(self.entry, Entry::Standalone if self.features.is_none());
        let manifest = if standalone {
            sdk::prepare(self.dir)?
        } else {
            self.dir.join("Cargo.toml")
        };
        let target_dir = if standalone {
            sdk::standalone_target(self.dir)
        } else {
            sdk::workspace_target(self.dir)
        };
        let mut cargo = sdk::cargo_in(self.dir, &target_dir);
        cargo.arg(operation);
        if machine_output() || env::var_os("SPELTER_BUILD_ONLY").is_some() {
            cargo.arg("--quiet");
        }
        if standalone || sdk::is_ci() {
            cargo.arg("--locked");
        }
        if sdk::needs_host_target_flag(self.dir) {
            cargo.args(["--target", "host-tuple"]);
        }
        cargo
            .args(["--bin", self.entry.binary(), "--manifest-path"])
            .arg(manifest);
        for feature in self.features.iter().flatten() {
            cargo.arg("--features").arg(feature);
        }
        Ok(cargo)
    }
}

fn stack(start: &Path) -> io::Result<Project<'_>> {
    project(start)?.ok_or_else(|| {
        io::Error::other(
            "no stack found here. A stack is the `main` in src/main.rs of a package that depends on spelter; spelter.rs, src/bin/spelter.rs or package.metadata.spelter.bin name another. Start one with `cargo spelter new worker my-app`",
        )
    })
}

fn check(worker: bool, json: bool) -> io::Result<ExitCode> {
    let cwd = env::current_dir()?;
    let project = stack(&cwd)?;
    let mut checked = Vec::new();
    let mut inspect = |cargo: Command, target| {
        if !messages(cargo, target, |_| {})? {
            return Err(io::Error::other(format!("could not type-check {target}")));
        }
        checked.push(target);
        Ok(())
    };
    inspect(project.host("check")?, "host")?;
    if worker || project.worker {
        inspect(project.worker_check()?, "wasm32-unknown-unknown")?;
    }
    if json {
        writeln!(
            io::stdout().lock(),
            "{}",
            serde_json::json!({"checked": checked})
        )?;
    } else {
        eprintln!("Checked {}", checked.join(", "));
    }
    Ok(ExitCode::SUCCESS)
}

fn build(project: &Project<'_>) -> io::Result<PathBuf> {
    compile(project.host("build")?, project.entry.binary(), "bin")
}

fn machine_output() -> bool {
    env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--json")
}

// Keep compilation separate from execution. Pass a test or deployment
// credential only to the executable that consumes it.
fn messages(
    mut cargo: Command,
    target: &str,
    mut artifact: impl FnMut(&serde_json::Value),
) -> io::Result<bool> {
    let json = machine_output();
    if json {
        // Cargo also writes a free-form summary, and build scripts may
        // print arbitrary text. Only forward typed diagnostics here.
        cargo.stderr(Stdio::null());
    }
    let mut reported = false;
    let mut child = cargo
        .arg(if json {
            "--message-format=json"
        } else {
            "--message-format=json-render-diagnostics"
        })
        .stdout(Stdio::piped())
        .spawn()?;
    for line in io::BufReader::new(child.stdout.take().unwrap()).lines() {
        let message: serde_json::Value = serde_json::from_str(&line?)?;
        if json && message["reason"] == "compiler-message" {
            let msg = &message["message"];
            reported |= msg["level"] == "error";
            // Preserve the compiler's code and positions without embedding the
            // source file or mixing build output with the command's stdout.
            let positions: Vec<_> = msg["spans"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| s["is_primary"] == true)
                .map(|s| {
                    serde_json::json!({
                        "file":s["file_name"], "line":s["line_start"], "column":s["column_start"],
                    })
                })
                .collect();
            let diagnostic = serde_json::json!({"compiler":{
                "target":target,
                "level":msg["level"], "message":msg["message"], "code":msg["code"]["code"],
                "positions":positions,
            }});
            let _ = writeln!(io::stderr().lock(), "{diagnostic}");
        }
        if message["reason"] == "compiler-artifact" {
            artifact(&message);
        }
    }
    let success = child.wait()?.success();
    if !success && json && !reported {
        return Err(io::Error::other(format!(
            "Cargo failed for {target} without a compiler diagnostic. Run again without --json for Cargo's output"
        )));
    }
    Ok(success)
}

fn compile(cargo: Command, binary: &str, kind: &str) -> io::Result<PathBuf> {
    let mut executable = None;
    let success = messages(cargo, "host", |message| {
        if message["target"]["name"] == binary
            && message["target"]["kind"][0] == kind
            && let Some(path) = message["executable"].as_str()
        {
            executable = Some(PathBuf::from(path));
        }
    })?;
    if !success {
        return Err(io::Error::other(format!(
            "could not compile {kind} {binary}"
        )));
    }
    executable.ok_or_else(|| io::Error::other(format!("Cargo did not produce the {binary} binary")))
}

fn run() -> io::Result<ExitCode> {
    let mut args = env::args_os().skip(1).peekable();
    // Cargo passes the subcommand name as argv[1].
    if args.peek().is_some_and(|a| a == BIN) {
        args.next();
    }
    let args: Vec<OsString> = args.collect();
    if args.as_slice() == ["--version"] || args.as_slice() == ["-V"] {
        println!("cargo-spelter {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(result) = commands::dispatch(&args)? {
        return Ok(result);
    }
    let cwd = env::current_dir()?;
    let project = stack(&cwd)?;
    let build_only = env::var_os("SPELTER_BUILD_ONLY").is_some();
    if build_only {
        let exe = build(&project)?;
        println!("{}", exe.display());
        return Ok(ExitCode::SUCCESS);
    }
    // Cargo may replace this executable during a long first build. Linux
    // reports a deleted inode as "/path (deleted)" once that happens.
    let launcher = env::current_exe()?;
    let is_dev = args.first().is_some_and(|a| a == "dev")
        && !args
            .iter()
            .take_while(|a| *a != "--")
            .any(|a| a == "--prepare" || a == "--help" || a == "-h");
    let (exe, prebuilt_wasm, prebuilt_kube) = if is_dev && project.worker {
        let (exe, wasm) = build_worker_dev(&project)?;
        (exe, wasm, None)
    } else if is_dev && project.kubernetes {
        let (exe, kube) = build_kubernetes_dev(&project)?;
        (exe, None, kube)
    } else {
        (build(&project)?, None, None)
    };
    let mut stack = Command::new(exe);
    stack
        .current_dir(project.dir)
        .args(args)
        // Dev can rebuild this exact stack, including its features and SDK.
        .env("SPELTER_CARGO_LAUNCHER", launcher)
        .env_remove("SPELTER_FUNCTION")
        .env_remove("SPELTER_PREBUILT_MODULE");
    if let Some(wasm) = prebuilt_wasm {
        stack.env("SPELTER_PREBUILT_WASM", wasm);
    } else {
        stack.env_remove("SPELTER_PREBUILT_WASM");
    }
    if let Some(kube) = prebuilt_kube {
        stack.env("SPELTER_PREBUILT_KUBE_BIN", kube);
    } else {
        stack.env_remove("SPELTER_PREBUILT_KUBE_BIN");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(stack.arg0("cargo spelter").exec())
    }
    #[cfg(not(unix))]
    Ok(ExitCode::from(stack.status()?.code().unwrap_or(1) as u8))
}

/// Compile the native stack binary and its Worker Wasm binary in parallel on
/// `cargo spelter dev`. Any Wasm failure is ignored here so the stack binary's
/// own builder re-runs and prints its crate-level diagnostic.
fn build_worker_dev(project: &Project<'_>) -> io::Result<(PathBuf, Option<PathBuf>)> {
    let bin = project.entry.binary().to_owned();
    let mut wasm_cmd = project.worker_build()?;
    let mut wasm_child = wasm_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok();
    let stdout = wasm_child.as_mut().and_then(|child| child.stdout.take());
    let reader = stdout.map(|out| {
        std::thread::spawn(move || {
            let mut module = None;
            for line in io::BufReader::new(out)
                .lines()
                .map_while(std::result::Result::ok)
            {
                let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                if message["reason"] == "compiler-artifact"
                    && message["target"]["name"] == bin.as_str()
                    && message["target"]["kind"][0] == "bin"
                    && let Some(files) = message["filenames"].as_array()
                {
                    module = files
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(PathBuf::from)
                        .find(|path| path.extension().is_some_and(|e| e == "wasm"));
                }
            }
            module
        })
    });
    let exe = match build(project) {
        Ok(exe) => exe,
        Err(err) => {
            if let Some(child) = wasm_child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let Some(handle) = reader {
                let _ = handle.join();
            }
            return Err(err);
        }
    };
    let wasm = match (wasm_child, reader) {
        (Some(mut child), Some(handle)) => {
            let ok = child.wait().is_ok_and(|status| status.success());
            let path = handle.join().ok().flatten();
            ok.then_some(path).flatten()
        }
        _ => None,
    };
    Ok((exe, wasm))
}

/// Compile the native stack binary and its Linux musl pod binary in parallel on
/// `cargo spelter dev`. Any musl failure is ignored here so the stack binary's
/// own builder re-runs and prints its crate-level diagnostic.
fn build_kubernetes_dev(project: &Project<'_>) -> io::Result<(PathBuf, Option<PathBuf>)> {
    let Some(mut kube_cmd) = project.kubernetes_build()? else {
        return Ok((build(project)?, None));
    };
    let bin = project.entry.binary().to_owned();
    let mut kube_child = kube_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok();
    let stdout = kube_child.as_mut().and_then(|child| child.stdout.take());
    let reader = stdout.map(|out| {
        std::thread::spawn(move || {
            let mut executable = None;
            for line in io::BufReader::new(out)
                .lines()
                .map_while(std::result::Result::ok)
            {
                let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                if message["reason"] == "compiler-artifact"
                    && message["target"]["name"] == bin.as_str()
                    && message["target"]["kind"][0] == "bin"
                    && let Some(path) = message["executable"].as_str()
                {
                    executable = Some(PathBuf::from(path));
                }
            }
            executable
        })
    });
    let exe = match build(project) {
        Ok(exe) => exe,
        Err(err) => {
            if let Some(child) = kube_child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let Some(handle) = reader {
                let _ = handle.join();
            }
            return Err(err);
        }
    };
    let kube = match (kube_child, reader) {
        (Some(mut child), Some(handle)) => {
            let ok = child.wait().is_ok_and(|status| status.success());
            let path = handle.join().ok().flatten();
            ok.then_some(path).flatten()
        }
        _ => None,
    };
    Ok((exe, kube))
}

fn main() -> ExitCode {
    run().unwrap_or_else(|err| {
        if machine_output() {
            let diagnostic = serde_json::json!({"error":{
                "kind":"launcher", "message":err.to_string(), "context":[],
            }});
            let _ = writeln!(io::stderr().lock(), "{diagnostic}");
        } else {
            let _ = writeln!(io::stderr().lock(), "cargo spelter: {err}");
        }
        ExitCode::FAILURE
    })
}
