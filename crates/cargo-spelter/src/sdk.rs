use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SOURCES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/sdk.rs"));
const WORKSPACE: &str = include_str!("../../../Cargo.toml");
const LOCK: &[u8] = include_bytes!("../../../Cargo.lock");

pub fn build_env(cmd: &mut Command) {
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy();
        if [
            "CLOUDFLARE_",
            "CF_",
            "AWS_",
            "ACTIONS_ID_TOKEN_",
            "SPELTER_STATE_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
        ]
        .iter()
        .any(|prefix| key.starts_with(prefix))
        {
            cmd.env_remove(name);
        }
    }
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
        changed |= install(&dir.join(name), contents)? && name.ends_with("Cargo.toml");
    }
    // Let Cargo prune the SDK lock to the linked providers, retaining the
    // versions installed with this command. Every build then uses --locked.
    let seed = dir.join("sdk.lock");
    if changed || !dir.join("Cargo.lock").exists() || !fs::read(&seed).is_ok_and(|s| s == LOCK) {
        eprintln!("Preparing the Spelter SDK for this project…");
        install(&dir.join("Cargo.lock"), LOCK)?;
        let mut cargo = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        build_env(&mut cargo);
        let status = cargo
            .current_dir(&dir)
            .args(["tree", "--target", "host-tuple", "--depth", "0", "--quiet"])
            .stdout(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(io::Error::other("could not prepare the Spelter SDK"));
        }
        install(&seed, LOCK)?;
    }
    Ok(manifest)
}
