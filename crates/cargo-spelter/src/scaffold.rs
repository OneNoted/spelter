//! Create independent Cargo projects. Use the local SDK where available or
//! vendor the SDK from the installed launcher.
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(clap::Args)]
pub struct Project {
    /// Lowercase project name, such as support-desk.
    name: String,
    /// Path to a checkout, or "bundled" to copy the SDK sources into the project.
    #[arg(long, value_name = "PATH")]
    sdk: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
pub enum Template {
    /// Create a private Rust Worker.
    Worker {
        #[command(flatten)]
        project: Project,
        /// Include Workers AI and local inference fixtures.
        #[arg(long)]
        ai: bool,
    },
    /// Create a provider crate with lifecycle and approval tests.
    Provider(Project),
    /// Create a Rust HTTP service with a typed ConfigMap binding.
    Kubernetes(Project),
}

pub fn new(template: Template) -> io::Result<ExitCode> {
    let (project, extra): (&Project, &[&str]) = match &template {
        Template::Worker { project, .. } => (project, &["spelter-cloudflare"]),
        Template::Provider(project) => (project, &[]),
        Template::Kubernetes(project) => (project, &["spelter-kubernetes"]),
    };
    let name = project.name.as_str();
    let source = project.sdk.as_deref();
    if !name.starts_with(|c: char| c.is_ascii_lowercase())
        || name.ends_with('-')
        || name.contains("--")
        || name.len() > 48
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(invalid(
            "choose a short lowercase name such as linear or my-cloud",
        ));
    }
    let package = if matches!(template, Template::Provider(_)) {
        format!("spelter-{name}")
    } else {
        name.to_owned()
    };
    let out = PathBuf::from(&package);
    let default_sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../spelter");
    let bundled = source == Some(Path::new("bundled"))
        || (source.is_none() && !default_sdk.join("Cargo.toml").is_file());
    let sdk = if bundled {
        PathBuf::from("vendor/crates/spelter")
    } else {
        let path = source.unwrap_or(&default_sdk);
        let sdk = if path.join("crates/spelter/Cargo.toml").is_file() {
            path.join("crates/spelter")
        } else {
            path.to_owned()
        };
        let sdk = sdk
            .canonicalize()
            .map_err(|_| invalid("cannot find the SDK, pass --sdk /path/to/spelter"))?;
        let manifest = fs::read_to_string(sdk.join("Cargo.toml")).unwrap_or_default();
        let package = toml::from_str::<toml::Table>(&manifest).unwrap_or_default();
        if !sdk.join("src/lib.rs").is_file()
            || package
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                != Some("spelter")
        {
            return Err(invalid(
                "expected a Spelter checkout or the spelter library crate",
            ));
        }
        sdk
    };
    let dependency = toml_path(&sdk)?;
    for package in extra {
        if !bundled && !sdk.with_file_name(package).join("Cargo.toml").is_file() {
            return Err(invalid(&format!(
                "expected a checkout with the {package} crate"
            )));
        }
    }
    // Let Cargo validate the generated manifest before claiming the name.
    // Moving the prepared files keeps the SDK's relative paths intact.
    if out.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{package} already exists"),
        ));
    }
    let staging = tempfile::Builder::new()
        .prefix(".spelter-")
        .tempdir_in(".")?;
    let root = staging.path();
    if bundled {
        super::sdk::vendor(root, extra)?;
    }
    fs::create_dir(root.join("src"))?;
    fs::write(root.join(".gitignore"), "/target\n/.spelter\n.env\n")?;
    let commands = if let Template::Worker { ai, .. } = template {
        new_worker(root, &package, &sdk, ai)?;
        "cargo spelter permissions --json\n  cargo spelter dev"
    } else if matches!(template, Template::Kubernetes(_)) {
        new_kubernetes(
            root,
            &package,
            &dependency,
            &toml_path(&sdk.with_file_name("spelter-kubernetes"))?,
        )?;
        "cargo spelter graph\n  cargo spelter dev"
    } else {
        new_provider(root, name, &package, &dependency)?;
        "cargo spelter test-provider\n  cargo run --example site -- plan"
    };
    super::sdk::prepare_lock(root)?;
    // Exclusive creation even when another process raced the check above.
    fs::create_dir(&out)?;
    for item in fs::read_dir(root)? {
        let item = item?;
        fs::rename(item.path(), out.join(item.file_name()))?;
    }
    println!(
        "Created {package} using {}\n  cd {package}\n  {commands}",
        sdk.display()
    );
    Ok(ExitCode::SUCCESS)
}

fn new_worker(out: &Path, package: &str, sdk: &Path, ai: bool) -> io::Result<()> {
    let spelter = toml_path(sdk)?;
    let cloud = toml_path(&sdk.with_file_name("spelter-cloudflare"))?;
    // A queue's messages are serde types, and a handler's unit test uses
    // the capabilities in memory.
    let tests = format!(
        "\n[dev-dependencies]\nspelter-cloudflare = {{ path = {cloud}, features = [\"testing\"] }}\ntokio = {{ version = \"1\", features = [\"macros\", \"rt\"] }}\n"
    );
    // One `main`, the same for the deployer and the Worker. No target
    // tables, no crate type, no metadata.
    let manifest = format!(
        r#"[package]
name = "{package}"
version = "0.1.0"
edition = "2024"
publish = false

[workspace]
exclude = ["vendor"]

[profile.dev.package."*"]
debug = 0

[dependencies]
serde = {{ version = "1", features = ["derive"] }}
spelter = {{ path = {spelter} }}
spelter-cloudflare = {{ path = {cloud} }}
{tests}"#
    );
    fs::write(out.join("Cargo.toml"), manifest)?;
    let library = package.replace('-', "_");
    let main = include_str!("../templates/worker-main.rs")
        .replace("__APP__", package)
        .replace("__LIB__", &library);
    let lib = if ai {
        fs::write(
            out.join("ai.fixtures.json"),
            include_str!("../../../examples/triage/ai.fixtures.json"),
        )?;
        fs::create_dir(out.join("tests"))?;
        fs::write(
            out.join("tests/route.rs"),
            include_str!("../../../examples/triage/tests/route.rs")
                .replace("triage::", &format!("{library}::")),
        )?;
        include_str!("../../../examples/triage/src/lib.rs")
    } else {
        include_str!("../templates/worker.rs")
    };
    fs::write(out.join("src/main.rs"), main)?;
    fs::write(out.join("src/lib.rs"), lib)
}

fn toml_path(path: &Path) -> io::Result<String> {
    Ok(serde_json::to_string(
        path.to_str()
            .ok_or_else(|| invalid("SDK path is not UTF-8"))?,
    )?)
}

fn new_kubernetes(out: &Path, package: &str, dependency: &str, kube: &str) -> io::Result<()> {
    let manifest = format!(
        r#"[package]
name = "{package}"
version = "0.1.0"
edition = "2024"
publish = false

[package.metadata.spelter]
bin = "{package}"

[workspace]
exclude = ["vendor"]

[profile.dev.package."*"]
debug = 0

[features]
default = ["deploy"]
deploy = ["spelter-kubernetes/deploy"]

[dependencies]
axum = "0.8"
spelter = {{ path = {dependency} }}
spelter-kubernetes = {{ path = {kube}, default-features = false }}
tokio = {{ version = "1", features = ["macros", "rt-multi-thread", "net"] }}
"#
    );
    fs::write(out.join("Cargo.toml"), manifest)?;
    fs::write(
        out.join("src/main.rs"),
        include_str!("../templates/kubernetes.rs").replace("__APP__", package),
    )
}

fn new_provider(out: &Path, name: &str, package: &str, dependency: &str) -> io::Result<()> {
    let service = name
        .split('-')
        .map(|s| s[..1].to_uppercase() + &s[1..])
        .collect::<String>();
    let package_id = package.replace('-', "_");
    let manifest = format!(
        r#"[package]
name = "{package}"
version = "0.1.0"
edition = "2024"

[workspace]
exclude = ["vendor"]

[profile.dev.package."*"]
debug = 0

[dependencies]
spelter = {{ path = {dependency} }}

[dev-dependencies]
tokio = {{ version = "1", features = ["macros", "rt"] }}
"#
    );
    fs::create_dir(out.join("tests"))?;
    fs::create_dir(out.join("examples"))?;
    fs::write(out.join("Cargo.toml"), manifest)?;
    fs::write(
        out.join("src/lib.rs"),
        include_str!("../templates/provider.rs").replace("__SERVICE__", &service),
    )?;
    fs::write(
        out.join("tests/conformance.rs"),
        include_str!("../templates/conformance.rs").replace("__CRATE__", &package_id),
    )?;
    fs::write(
        out.join("examples/site.rs"),
        include_str!("../templates/site.rs").replace("__CRATE__", &package_id),
    )
}

#[derive(clap::Args)]
pub struct TestProvider {
    /// Forward only this service variable to the test process. Repeat as needed.
    #[arg(long, value_name = "NAME")]
    env: Vec<String>,
    #[arg(long)]
    features: Vec<OsString>,
    #[arg(long)]
    release: bool,
    #[arg(long)]
    locked: bool,
    #[arg(long)]
    no_default_features: bool,
    #[arg(long)]
    all_features: bool,
    /// Arguments forwarded to the conformance test harness.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TEST-ARGS"
    )]
    args: Vec<OsString>,
}

pub fn test(test: TestProvider) -> io::Result<ExitCode> {
    let dir = std::env::current_dir()?;
    let mut cargo = super::sdk::cargo(&dir);
    cargo.args(["test", "--no-run", "--color", "never"]);
    if super::sdk::needs_host_target_flag(&dir) {
        cargo.args(["--target", "host-tuple"]);
    }
    cargo.args(["--test", "conformance"]);
    for (enabled, flag) in [
        (test.release, "--release"),
        (test.locked, "--locked"),
        (test.no_default_features, "--no-default-features"),
        (test.all_features, "--all-features"),
    ] {
        if enabled {
            cargo.arg(flag);
        }
    }
    for features in test.features {
        cargo.arg("--features").arg(features);
    }
    let mut forwarded = Vec::new();
    for name in test.env {
        if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
            return Err(invalid(
                "pass an environment variable name, never its value",
            ));
        }
        let value = std::env::var_os(&name)
            .ok_or_else(|| invalid(&format!("set {name:?} for the provider test")))?;
        forwarded.push((name, value));
    }
    let exe = super::compile(cargo, "conformance", "test")?;
    let mut harness = Command::new(exe);
    spelter_core::tool_environment(&mut harness);
    let mut child = harness
        .envs(forwarded)
        .args(test.args)
        .arg("--color=never")
        .stdout(Stdio::piped())
        .spawn()?;
    // Cargo succeeds even when the suite is empty, ignored or filtered out.
    let mut passed = false;
    for line in io::BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line?;
        writeln!(io::stdout(), "{line}")?;
        if let Some(result) = line.strip_prefix("test result: ok. ") {
            passed |= result
                .split_once(" passed;")
                .and_then(|(count, _)| count.parse::<usize>().ok())
                .is_some_and(|count| count > 0);
        }
    }
    if !child.wait()?.success() {
        return Ok(ExitCode::FAILURE);
    }
    if !passed {
        return Err(invalid(
            "no passing conformance tests. Check tests/conformance.rs and test filters",
        ));
    }
    Ok(ExitCode::SUCCESS)
}
