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

fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
}

fn cargo_configs(dir: &Path, home: Option<&Path>) -> Option<Vec<toml::Table>> {
    let mut tables = Vec::new();
    for dir in dir
        .ancestors()
        .map(|a| a.join(".cargo"))
        .chain(home.map(Path::to_owned))
    {
        if let Some(file) = ["config", "config.toml"]
            .map(|name| dir.join(name))
            .into_iter()
            .find(|file| file.exists())
        {
            read_config(&file, &mut tables, 0)?;
        }
    }
    Some(tables)
}

fn read_config(path: &Path, tables: &mut Vec<toml::Table>, depth: usize) -> Option<()> {
    let table = parse_toml(path).filter(|_| depth < 16)?;
    let includes = match table.get("include") {
        None => &Vec::new(),
        Some(toml::Value::Array(includes)) => includes,
        Some(_) => return None,
    };
    for include in includes {
        let (file, optional) = match include {
            toml::Value::String(file) => (file.as_str(), false),
            toml::Value::Table(t) => (
                t.get("path")?.as_str()?,
                t.get("optional").and_then(toml::Value::as_bool) == Some(true),
            ),
            _ => return None,
        };
        let file = path.parent()?.join(file);
        if !optional || file.exists() {
            read_config(&file, tables, depth + 1)?;
        }
    }
    tables.push(table);
    Some(())
}

pub fn has_dev_debug_config(dir: &Path) -> bool {
    ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_DEV_STRIP"]
        .into_iter()
        .any(|name| std::env::var_os(name).is_some())
        || sets_dev_debug(dir, cargo_home().as_deref())
}

fn sets_dev_debug(dir: &Path, home: Option<&Path>) -> bool {
    let sets = |t: &toml::Table| {
        t.get("profile")
            .and_then(|p| p.get("dev"))
            .is_some_and(|d| d.get("debug").is_some() || d.get("strip").is_some())
    };
    dir.ancestors()
        .map(|a| a.join("Cargo.toml"))
        .filter(|manifest| manifest.is_file())
        .any(|manifest| parse_toml(&manifest).is_none_or(|t| sets(&t)))
        || cargo_configs(dir, home).is_none_or(|tables| tables.iter().any(sets))
}

pub fn needs_host_target_flag(dir: &Path) -> bool {
    std::env::var_os("CARGO_BUILD_TARGET").is_some_and(|v| !v.is_empty())
        || cargo_configs(dir, cargo_home().as_deref()).is_none_or(|tables| {
            tables
                .iter()
                .any(|t| t.get("build").and_then(|b| b.get("target")).is_some())
        })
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

fn write_if_changed(path: &Path, data: &[u8]) -> io::Result<bool> {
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
    write_if_changed(&dir.join("Cargo.toml"), manifest.as_bytes())?;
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
                Ok(manifest) if name.ends_with("Cargo.toml") => write_if_changed(
                    &dir.join(name),
                    without_dev_dependencies(manifest).as_bytes(),
                )?,
                _ => write_if_changed(&dir.join(name), contents)?,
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
    let mut changed = write_if_changed(
        &manifest,
        format!(
            "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n\n[workspace.package]{}\n{}",
            WORKSPACE.split_once("[workspace.package]").unwrap().1,
            include_str!("stack.toml")
        )
        .as_bytes(),
    )?;
    for (name, contents) in SOURCES {
        let kubernetes = ["crates/spelter-image/", "crates/spelter-kubernetes/"];
        if !kubernetes.iter().any(|only| name.starts_with(only)) {
            changed |= write_if_changed(&dir.join(name), contents)? && name.ends_with("Cargo.toml");
        }
    }
    let seed = dir.join("sdk.lock");
    if changed || !dir.join("Cargo.lock").exists() || !fs::read(&seed).is_ok_and(|s| s == LOCK) {
        eprintln!("Preparing the Spelter SDK for this project…");
        prepare_lock(&dir)?;
        write_if_changed(&seed, LOCK)?;
    }
    Ok(manifest)
}

pub fn prepare_lock(dir: &Path) -> io::Result<()> {
    write_if_changed(&dir.join("Cargo.lock"), LOCK)?;
    let status = cargo_in(dir, &standalone_target(dir))
        .args(["tree", "--target", "host-tuple", "--depth", "0", "--quiet"])
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("could not prepare the Spelter SDK"));
    }
    Ok(())
}

pub fn minimum_rust() -> &'static str {
    static MINIMUM: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    MINIMUM.get_or_init(|| {
        let manifest: toml::Table = WORKSPACE.parse().expect("workspace manifest");
        let rust = &manifest["workspace"]["package"]["rust-version"];
        rust.as_str().expect("rust-version").to_owned()
    })
}

pub fn older_rust(found: &str, minimum: &str) -> Option<String> {
    let parts = |v: &str| {
        (v.split('.').map(str::parse::<u32>))
            .collect::<Result<Vec<_>, _>>()
            .ok()
    };
    let version = found.strip_prefix("rustc ")?.split_whitespace().next()?;
    let release = version.split(['-', '+']).next()?;
    (parts(release)? < parts(minimum)?).then(|| release.to_owned())
}

pub fn too_old(found: &str) -> String {
    let minimum = minimum_rust();
    format!(
        "this project builds with Rust {found}, older than the {minimum} the Spelter SDK needs: run `rustup update`, or add rust-toolchain.toml with channel = \"{minimum}\""
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_rust_older_than_the_sdk_needs_is_named_with_the_way_on() {
        let minimum = super::minimum_rust();
        assert_eq!(minimum, "1.100.1");
        let older = |found| super::older_rust(found, minimum);
        assert_eq!(
            older("rustc 1.96.1 (17067e9ac 2026-02-01)\n").as_deref(),
            Some("1.96.1")
        );
        assert_eq!(older("rustc 1.100.1 (e408947bf 2026-11-01)\n"), None);
        assert_eq!(
            older("rustc 1.101.0-nightly (0d0d0d0d0 2026-12-01)\n"),
            None
        );
        assert_eq!(older("not rustc"), None);
        assert_eq!(
            super::too_old("1.96.1"),
            "this project builds with Rust 1.96.1, older than the 1.100.1 the Spelter SDK needs: run `rustup update`, or add rust-toolchain.toml with channel = \"1.100.1\""
        );
    }

    use super::*;

    #[test]
    fn dev_debug_is_left_alone_wherever_cargo_reads_a_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        let app = root.join("group/app");
        fs::create_dir_all(app.join(".git")).unwrap();
        fs::create_dir_all(root.join(".cargo")).unwrap();
        fs::write(
            app.join("Cargo.toml"),
            "[package]\nname=\"a\"\n[profile.dev.package.\"*\"]\ndebug = 0\n",
        )
        .unwrap();
        assert!(!sets_dev_debug(&app, None));
        fs::write(root.join("Cargo.toml"), "[profile.dev]\ndebug = true\n").unwrap();
        assert!(sets_dev_debug(&app, None));
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let config = root.join(".cargo/config.toml");
        fs::write(&config, "include = [\"extra.toml\"]\n").unwrap();
        assert!(sets_dev_debug(&app, None));
        fs::write(
            root.join(".cargo/extra.toml"),
            "[profile.dev]\nstrip = true\n",
        )
        .unwrap();
        assert!(sets_dev_debug(&app, None));
        fs::write(root.join(".cargo/extra.toml"), "[build]\njobs = 2\n").unwrap();
        assert!(!sets_dev_debug(&app, None));
        fs::write(
            &config,
            "include = [{ path = \"gone.toml\", optional = true }]\n",
        )
        .unwrap();
        assert!(!sets_dev_debug(&app, None));
        let home = tmp.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::write(home.join("config.toml"), "[profile.dev]\ndebug = 1\n").unwrap();
        assert!(sets_dev_debug(&app, Some(&home)));
    }
}
