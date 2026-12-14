//! Find one entry point. The stack itself is always a normal Rust executable.
//! In particular, this command never scans the application for resources.
use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

mod sdk;

const BIN: &str = "spelter";

enum Entry {
    Standalone,
    Cargo,
}

fn project(start: &Path) -> io::Result<Option<(&Path, Entry)>> {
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
        match (standalone.is_file(), cargo.is_file()) {
            (true, true) => {
                return Err(io::Error::other(format!(
                    "two Spelter entry points in {}. Keep either spelter.rs or src/bin/spelter.rs",
                    dir.display()
                )));
            }
            (true, false) => return Ok(Some((dir, Entry::Standalone))),
            (false, true) => return Ok(Some((dir, Entry::Cargo))),
            _ if dir.join(".git").exists() => break,
            _ => {}
        }
    }
    Ok(None)
}

// A root spelter.rs may be a Cargo target when it imports application code.
// Read only the explicit target. Standalone stacks remain independent of
// the application lockfile and target toolchain.
fn cargo_features(dir: &Path, entry: &Entry) -> io::Result<Option<Vec<String>>> {
    let source = std::fs::read_to_string(dir.join("Cargo.toml"))?;
    let Some(table) = source.parse::<toml::Table>().ok() else {
        return Ok(None);
    };
    let bins = table.get("bin").and_then(toml::Value::as_array);
    for bin in bins.into_iter().flatten() {
        if bin.get("name").and_then(toml::Value::as_str) != Some(BIN) {
            continue;
        }
        let expected = match entry {
            Entry::Standalone => "spelter.rs",
            Entry::Cargo => "src/bin/spelter.rs",
        };
        let path = bin
            .get("path")
            .and_then(toml::Value::as_str)
            .unwrap_or("src/bin/spelter.rs");
        if dir.join(path) != dir.join(expected) {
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

fn build(dir: &Path, manifest: &Path, features: &[String]) -> io::Result<PathBuf> {
    // Two checkouts can have identical Cargo identities and different
    // declarations. Isolate both the binary and Cargo's freshness records.
    let target = dir.join("target/spelter/host");
    let mut cargo = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cargo
        .current_dir(dir)
        .env("CARGO_BUILD_BUILD_DIR", &target)
        .args([
            "build",
            "--quiet",
            "--locked",
            "--target",
            "host-tuple",
            "--bin",
            BIN,
            "--manifest-path",
        ])
        .arg(manifest)
        .arg("--target-dir")
        .arg(&target)
        .arg("--message-format=json-render-diagnostics")
        .stdout(Stdio::piped());
    // The deployer itself, never a build script, needs provider credentials.
    for feature in features {
        cargo.arg("--features").arg(feature);
    }
    sdk::build_env(&mut cargo);
    let mut child = cargo.spawn()?;
    let mut executable = None;
    for line in io::BufReader::new(child.stdout.take().unwrap()).lines() {
        let message: serde_json::Value = serde_json::from_str(&line?)?;
        if message["reason"] == "compiler-artifact"
            && message["target"]["name"] == BIN
            && let Some(path) = message["executable"].as_str()
        {
            executable = Some(PathBuf::from(path));
        }
    }
    if !child.wait()?.success() {
        return Err(io::Error::other("could not compile the stack"));
    }
    executable.ok_or_else(|| io::Error::other("Cargo did not produce the spelter binary"))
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
    let cwd = env::current_dir()?;
    let Some((dir, entry)) = project(&cwd)? else {
        if args.as_slice() == ["--help"] || args.as_slice() == ["-h"] {
            println!(
                "Usage: cargo spelter <COMMAND> [OPTIONS]\n\nRun a stack from spelter.rs or src/bin/spelter.rs next to Cargo.toml.\nUse cargo spelter --help inside the project to see its commands."
            );
            return Ok(ExitCode::SUCCESS);
        }
        return Err(io::Error::other(
            "no stack found. Add spelter.rs at the project root or a Cargo binary at src/bin/spelter.rs",
        ));
    };
    let features = cargo_features(dir, &entry)?;
    let manifest = match entry {
        Entry::Standalone if features.is_none() => sdk::prepare(dir)?,
        _ => dir.join("Cargo.toml"),
    };
    let mut stack = Command::new(build(dir, &manifest, &features.unwrap_or_default())?);
    stack
        .current_dir(dir)
        .args(args)
        // Dev can rebuild this exact stack, including its features and SDK.
        .env("SPELTER_CARGO_LAUNCHER", env::current_exe()?)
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
        eprintln!("cargo spelter: {err}");
        ExitCode::FAILURE
    })
}
