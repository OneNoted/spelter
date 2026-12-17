use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SOURCES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/sdk.rs"));
const WORKSPACE: &str = include_str!("../../../Cargo.toml");
const LOCK: &[u8] = include_bytes!("../../../Cargo.lock");

pub fn host_target(dir: &Path) -> PathBuf {
    dir.join("target/spelter/host")
}

/// The host and conformance suite both run code from the current project.
/// A shared target directory must never select another project's executable.
pub fn cargo(dir: &Path) -> Command {
    let mut cargo = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    spelter_core::cargo_environment(&mut cargo);
    spelter_core::cargo_output_directory(&mut cargo, &host_target(dir));
    cargo.current_dir(dir);
    cargo
}

// Keep file mtimes stable so Cargo can reuse the previous compilation.
fn install(path: &Path, data: &[u8]) -> io::Result<bool> {
    if fs::read(path).is_ok_and(|bytes| bytes == data) {
        return Ok(false);
    }
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, data)?;
    Ok(true)
}

/// A copied launcher has no installation checkout. Vendor the public SDK
/// and only the provider the new app actually uses.
pub fn vendor(root: &Path, extra: &[&str]) -> io::Result<()> {
    let dir = root.join("vendor");
    let package = WORKSPACE.split_once("[workspace.package]").unwrap().1;
    let manifest = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n\n[workspace.package]{package}"
    );
    install(&dir.join("Cargo.toml"), manifest.as_bytes())?;
    for (name, contents) in SOURCES {
        let package = name.split('/').nth(1);
        if package.is_some_and(|p| extra.contains(&p))
            || matches!(
                package,
                Some(
                    "spelter"
                        | "spelter-cli"
                        | "spelter-core"
                        | "spelter-engine"
                        | "spelter-macros"
                )
            )
        {
            install(&dir.join(name), contents)?;
        }
    }
    Ok(())
}

/// Keep deployment dependencies, including the native TLS stack, out of the
/// application's normal builds and lockfile. The entry and its modules are
/// compiled in place. The generated workspace is disposable.
pub fn prepare(root: &Path) -> io::Result<PathBuf> {
    let dir = root.join("target/spelter");
    fs::create_dir_all(&dir)?;
    let lock = File::options()
        .create(true)
        .append(true)
        .open(dir.join(".install"))?;
    lock.lock()?;
    let manifest = dir.join("Cargo.toml");
    let mut changed = install(
        &manifest,
        format!(
            "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n\n[workspace.package]{}\n{}",
            WORKSPACE.split_once("[workspace.package]").unwrap().1,
            include_str!("stack.toml")
        )
        .as_bytes(),
    )?;
    for (name, contents) in SOURCES {
        if !name.starts_with("crates/spelter-kubernetes/") {
            changed |= install(&dir.join(name), contents)? && name.ends_with("Cargo.toml");
        }
    }
    // Let Cargo prune the SDK lock to the linked providers, retaining the
    // versions installed with this command. Every build then uses --locked.
    let seed = dir.join("sdk.lock");
    if changed || !dir.join("Cargo.lock").exists() || !fs::read(&seed).is_ok_and(|s| s == LOCK) {
        eprintln!("Preparing the Spelter SDK for this project…");
        prepare_lock(&dir)?;
        install(&seed, LOCK)?;
    }
    Ok(manifest)
}

/// Seed new projects from the launcher's dependency versions. Cargo prunes
/// unlinked crates. All subsequent launcher builds run with --locked.
pub fn prepare_lock(dir: &Path) -> io::Result<()> {
    install(&dir.join("Cargo.lock"), LOCK)?;
    let status = cargo(dir)
        .args(["tree", "--target", "host-tuple", "--depth", "0", "--quiet"])
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("could not prepare the Spelter SDK"));
    }
    Ok(())
}
