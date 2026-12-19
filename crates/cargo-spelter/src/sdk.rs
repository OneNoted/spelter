use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SOURCES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/sdk.rs"));
const WORKSPACE: &str = include_str!("../../../Cargo.toml");
const LOCK: &[u8] = include_bytes!("../../../Cargo.lock");

pub fn workspace_target(dir: &Path) -> PathBuf {
    let has_workspace = |manifest: &Path| {
        fs::read_to_string(manifest)
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .is_some_and(|table| table.contains_key("workspace"))
    };
    if has_workspace(&dir.join("Cargo.toml")) {
        return dir.join("target");
    }
    for ancestor in dir.ancestors().skip(1) {
        let manifest = ancestor.join("Cargo.toml");
        if manifest.is_file() && has_workspace(&manifest) {
            return ancestor.join("target");
        }
        if ancestor.join(".git").exists() {
            break;
        }
    }
    dir.join("target")
}

pub fn standalone_target(dir: &Path) -> PathBuf {
    dir.join("target/spelter/host")
}

pub fn is_ci() -> bool {
    std::env::var_os("CI").is_some_and(|value| {
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    })
}

pub fn needs_host_target_flag(dir: &Path) -> bool {
    if std::env::var_os("CARGO_BUILD_TARGET").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    let sets_target = |path: &Path| {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .and_then(|table| table.get("build")?.get("target").cloned())
            .is_some()
    };
    for ancestor in dir.ancestors() {
        for name in [".cargo/config.toml", ".cargo/config"] {
            if sets_target(&ancestor.join(name)) {
                return true;
            }
        }
    }
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
    {
        for name in ["config.toml", "config"] {
            if sets_target(&cargo_home.join(name)) {
                return true;
            }
        }
    }
    false
}

pub fn cargo_in(dir: &Path, target_dir: &Path) -> Command {
    let mut cargo = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    spelter_core::cargo_environment(&mut cargo);
    spelter_core::cargo_output_directory(&mut cargo, target_dir);
    cargo.current_dir(dir);
    cargo
}

pub fn cargo(dir: &Path) -> Command {
    cargo_in(dir, &workspace_target(dir))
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
            match std::str::from_utf8(contents) {
                Ok(manifest) if name.ends_with("Cargo.toml") => install(
                    &dir.join(name),
                    without_dev_dependencies(manifest).as_bytes(),
                )?,
                _ => install(&dir.join(name), contents)?,
            };
        }
    }
    Ok(())
}

fn without_dev_dependencies(manifest: &str) -> String {
    let Some((head, rest)) = manifest.split_once("\n[dev-dependencies]\n") else {
        return manifest.to_owned();
    };
    let tail = rest.find("\n[").map_or("\n", |next| &rest[next..]);
    format!("{head}{tail}")
}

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
    let seed = dir.join("sdk.lock");
    if changed || !dir.join("Cargo.lock").exists() || !fs::read(&seed).is_ok_and(|s| s == LOCK) {
        eprintln!("Preparing the Spelter SDK for this project…");
        prepare_lock(&dir)?;
        install(&seed, LOCK)?;
    }
    Ok(manifest)
}

pub fn prepare_lock(dir: &Path) -> io::Result<()> {
    install(&dir.join("Cargo.lock"), LOCK)?;
    let status = cargo_in(dir, &standalone_target(dir))
        .args(["tree", "--target", "host-tuple", "--depth", "0", "--quiet"])
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("could not prepare the Spelter SDK"));
    }
    Ok(())
}
