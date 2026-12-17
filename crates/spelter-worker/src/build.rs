//! Shared by the Cargo launcher and the Worker provider. Only the provider
//! consumes the result, after Cargo has checked freshness in the project.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;
use spelter_core::{Error, Result, cargo_output_directory, tool_environment};

fn tool(dir: &Path, name: &str) -> Command {
    let mut command = Command::new(name);
    tool_environment(&mut command);
    command.current_dir(dir).stdin(Stdio::null());
    command
}

pub fn bindgen_version(dir: &Path) -> Option<String> {
    let output = tool(dir, "wasm-bindgen").arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    Some(
        text.strip_prefix("wasm-bindgen ")?
            .split_whitespace()
            .next()?
            .to_owned(),
    )
}

// Use one prefix for every package. Changing it invalidates all dependencies
// and unremapped panic locations can ship the developer's paths in Wasm.
pub fn configure(command: &mut Command, dir: &Path, target: Target) -> Result<()> {
    #[derive(Deserialize)]
    struct Workspace {
        root: PathBuf,
    }
    let output = tool(dir, "cargo")
        .args(["locate-project", "--workspace"])
        .output()?;
    if !output.status.success() {
        return Err(Error::invalid(
            "could not locate the Cargo workspace for the Worker",
        ));
    }
    let workspace: Workspace = serde_json::from_slice(&output.stdout)?;
    let root = workspace
        .root
        .parent()
        .ok_or_else(|| Error::invalid("Cargo returned an invalid workspace path"))?
        .canonicalize()?;
    let output = match target {
        Target::Browser => dir.canonicalize()?.join("target"),
        Target::Worker => root.join("target/spelter/wasm"),
    };
    cargo_output_directory(command, &output);
    let mut flags = vec![format!("--remap-path-prefix={}=/app", root.display())];
    if let Some(home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
    {
        flags.push(format!("--remap-path-prefix={}=/cargo", home.display()));
    }
    command.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));
    Ok(())
}

pub enum Target {
    Worker,
    Browser,
}

pub fn dev_compile(dir: &Path) -> Result<Command> {
    let mut command = dev(dir, "build")?;
    command.arg("--message-format=json-render-diagnostics");
    Ok(command)
}

/// Check the same library, features and target without linking or bundling.
pub fn dev_check(dir: &Path) -> Result<Command> {
    dev(dir, "check")
}

fn dev(dir: &Path, operation: &str) -> Result<Command> {
    let mut command = tool(dir, "cargo");
    configure(&mut command, dir, Target::Worker)?;
    command
        .env("CARGO_PROFILE_DEV_DEBUG", "0")
        .env("WASM_BINDGEN_USE_JS_SYS", "1")
        .arg(operation);
    if std::env::var_os("CI").is_some_and(|value| {
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    }) {
        command.arg("--locked");
    }
    command.args(["--lib", "--target", "wasm32-unknown-unknown"]);
    Ok(command)
}
