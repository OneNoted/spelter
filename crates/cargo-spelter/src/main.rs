//! Find one entry point. The stack itself is always a normal Rust executable.
//! In particular, this command never scans the application for resources.
use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

mod commands;
mod doctor;
mod scaffold;
mod sdk;

const BIN: &str = "spelter";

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
    worker: bool,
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
            let worker = match table
                .get("package")
                .and_then(|v| v.get("metadata"))
                .and_then(|v| v.get("spelter"))
                .and_then(|v| v.get("worker"))
            {
                None => false,
                Some(toml::Value::Boolean(value)) => *value,
                _ => {
                    return Err(io::Error::other(
                        "expected a boolean in package.metadata.spelter.worker",
                    ));
                }
            };
            Ok(Some(Project {
                dir,
                entry,
                features,
                worker,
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
            _ if dir.join(".git").exists() => break,
            _ => {}
        }
    }
    Ok(None)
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
        cargo.args([operation, "--quiet"]);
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
            "no stack found. Add spelter.rs, src/bin/spelter.rs or package.metadata.spelter.bin",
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
        let mut wasm = spelter_worker::build::dev_check(project.dir)
            .map_err(|error| io::Error::other(error.to_string()))?;
        wasm.arg("--quiet");
        inspect(wasm, "wasm32-unknown-unknown")?;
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

fn build(project: &Project<'_>, worker: bool) -> io::Result<PathBuf> {
    let mut cargo = project.host("build")?;
    let wasm = if worker {
        start_worker(project.dir, &mut cargo)?
    } else {
        None
    };
    let native = compile(cargo, project.entry.binary(), "bin");
    // Let Cargo reap its compiler processes even if the native build failed.
    if let Some((mut worker, mut diagnostics)) = wasm
        && !worker.wait()?.success()
        && native.is_ok()
    {
        diagnostics.rewind()?;
        io::copy(&mut diagnostics, &mut io::stderr().lock())?;
        return Err(io::Error::other("could not compile the Worker library"));
    }
    native
}

// Separate invocations keep native networking features out of the Wasm
// target. The provider asks Cargo for the current artifact and checks the
// final binding contract even if files change during this build.
fn start_worker(
    dir: &Path,
    host: &mut Command,
) -> io::Result<Option<(std::process::Child, std::fs::File)>> {
    let jobs = match env::var("CARGO_BUILD_JOBS") {
        Ok(n) => n.parse::<usize>().unwrap_or(1),
        Err(_) => std::thread::available_parallelism().map_or(1, usize::from),
    };
    if jobs < 2 || spelter_worker::build::bindgen_version(dir).is_none() {
        return Ok(None);
    }
    // Avoid racing two Cargo processes creating Cargo.lock on a brand-new project.
    if !sdk::is_ci() && !dir.join("Cargo.lock").is_file() {
        return Ok(None);
    }
    let mut wasm = spelter_worker::build::dev_compile(dir)
        .map_err(|error| io::Error::other(error.to_string()))?;
    // Report the native error once if both compilers reject the same file.
    // A file lets Cargo finish without waiting for us to drain a pipe.
    let diagnostics = tempfile::tempfile()?;
    let child = wasm
        .env("CARGO_BUILD_JOBS", (jobs / 2).to_string())
        .arg("--quiet")
        .stdout(Stdio::null())
        .stderr(diagnostics.try_clone()?)
        .spawn()?;
    host.env("CARGO_BUILD_JOBS", (jobs - jobs / 2).to_string());
    Ok(Some((child, diagnostics)))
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
    // Cargo may replace this executable during a long first build. Linux
    // reports a deleted inode as "/path (deleted)" once that happens.
    let launcher = env::current_exe()?;
    // Overlap builds on first use and during the watcher's dev --prepare.
    // On a warm start the extra Cargo invocation only repeats a freshness check.
    let mut flags = args.iter().take_while(|arg| *arg != "--");
    let compile_worker = project.worker
        && args.first().is_some_and(|arg| arg == "dev")
        && !flags.clone().any(|arg| arg == "-h" || arg == "--help")
        && (!sdk::worker_warm(project.dir) || flags.any(|arg| arg == "--prepare"));
    let mut stack = Command::new(build(&project, compile_worker)?);
    stack
        .current_dir(project.dir)
        .args(args)
        // Dev can rebuild this exact stack, including its features and SDK.
        .env("SPELTER_CARGO_LAUNCHER", launcher)
        .env_remove("SPELTER_FUNCTION");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(stack.arg0("cargo spelter").exec())
    }
    #[cfg(not(unix))]
    Ok(ExitCode::from(stack.status()?.code().unwrap_or(1) as u8))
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
