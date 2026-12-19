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

fn parse_toml(path: &Path) -> Option<toml::Table> {
    fs::read_to_string(path).ok()?.parse().ok()
}

fn cargo_configs(dir: &Path) -> Vec<toml::Table> {
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")));
    let paths = dir
        .ancestors()
        .flat_map(|a| [a.join(".cargo/config.toml"), a.join(".cargo/config")])
        .chain(
            home.into_iter()
                .flat_map(|h| [h.join("config.toml"), h.join("config")]),
        );
    paths.filter_map(|p| parse_toml(&p)).collect()
}

pub fn has_dev_debug_config(dir: &Path) -> bool {
    let sets_debug = |t: &toml::Table| {
        t.get("profile")
            .and_then(|p| p.get("dev"))
            .and_then(|d| d.get("debug"))
            .is_some()
    };
    std::env::var_os("CARGO_PROFILE_DEV_DEBUG").is_some()
        || std::env::var_os("CARGO_PROFILE_DEV_STRIP").is_some()
        || dir
            .ancestors()
            .take_while(|a| *a == dir || !a.join(".git").exists() || a.join("Cargo.toml").is_file())
            .filter_map(|a| parse_toml(&a.join("Cargo.toml")))
            .any(|t| sets_debug(&t))
        || cargo_configs(dir).iter().any(sets_debug)
}

pub fn has_linker_config(dir: &Path) -> bool {
    std::env::vars_os().any(|(k, _)| {
        let k = k.to_string_lossy();
        matches!(
            k.as_ref(),
            "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS" | "CARGO_BUILD_RUSTFLAGS"
        ) || (k.starts_with("CARGO_TARGET_")
            && (k.ends_with("_RUSTFLAGS") || k.ends_with("_LINKER")))
    }) || cargo_configs(dir).iter().any(|t| {
        t.get("build").and_then(|b| b.get("rustflags")).is_some()
            || t.get("target")
                .and_then(toml::Value::as_table)
                .is_some_and(|m| {
                    m.values()
                        .any(|v| v.get("linker").is_some() || v.get("rustflags").is_some())
                })
    })
}

pub fn has_lld() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("lld").is_file()))
}

pub fn needs_host_target_flag(dir: &Path) -> bool {
    std::env::var_os("CARGO_BUILD_TARGET").is_some_and(|v| !v.is_empty())
        || cargo_configs(dir)
            .iter()
            .any(|t| t.get("build").and_then(|b| b.get("target")).is_some())
}

/// The host and conformance suite both run code from the current project.
/// Pinning the project's workspace target directory overrides any shared
/// `CARGO_TARGET_DIR` / `CARGO_BUILD_BUILD_DIR` while still sharing build
/// artifacts with the user's own `cargo build` and `cargo test`.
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

/// A generated project never builds the SDK's own tests, whose fixtures
/// the launcher does not carry.
fn without_dev_dependencies(manifest: &str) -> String {
    let Some((head, rest)) = manifest.split_once("\n[dev-dependencies]\n") else {
        return manifest.to_owned();
    };
    let tail = rest.find("\n[").map_or("\n", |next| &rest[next..]);
    format!("{head}{tail}")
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
    let status = cargo_in(dir, &standalone_target(dir))
        .args(["tree", "--target", "host-tuple", "--depth", "0", "--quiet"])
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("could not prepare the Spelter SDK"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_host_defaults_respect_user_profile_and_linker_config() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname=\"a\"\n[profile.dev.package.\"*\"]\ndebug = 0\n",
        )
        .unwrap();
        assert!(!has_dev_debug_config(root));
        assert!(!has_linker_config(root));

        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname=\"a\"\n[profile.dev]\ndebug = true\n",
        )
        .unwrap();
        assert!(has_dev_debug_config(root));

        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            "[target.x86_64-unknown-linux-gnu]\nlinker = \"mold\"\n",
        )
        .unwrap();
        assert!(has_linker_config(root));
    }
}
