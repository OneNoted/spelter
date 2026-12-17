//! Run before project discovery. A broken or missing host must be diagnosable.
use clap::ValueEnum;
use std::ffi::OsStr;
use std::process::{Command, ExitCode, Stdio};
use std::{env, fs, io};

use serde_json::json;

#[derive(Copy, Clone, ValueEnum)]
pub enum Target {
    Worker,
    Kubernetes,
    Aws,
}

const WORKSPACE: &str = include_str!("../../../Cargo.toml");

fn probe(program: impl AsRef<OsStr>, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    spelter_core::tool_environment(&mut command);
    let result = command
        .args(args)
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_HIDE_BANNER", "true")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    result
        .status
        .success()
        .then(|| String::from_utf8_lossy(&result.stdout).into_owned())
}

// Only report the version. Diagnostics from external commands may include
// configuration paths, URLs or arbitrary output.
fn version(text: &str) -> Option<String> {
    text.split_whitespace().find_map(|token| {
        let v = token.trim_start_matches('v').split(['-', '+']).next()?;
        let parts = v
            .split('.')
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        (parts.len() == 3).then(|| v.to_string())
    })
}

fn installed(target: &str) -> bool {
    probe("rustc", &["--print", "target-libdir", "--target", target])
        .and_then(|path| fs::read_dir(path.trim()).ok())
        .is_some_and(|files| {
            files.flatten().any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("libstd-") && name.ends_with(".rlib")
            })
        })
}

struct Check {
    tool: String,
    ok: bool,
    version: Option<String>,
    hint: String,
    required: bool,
}

impl Check {
    fn new(tool: &str, ok: bool, hint: &str) -> Self {
        Self {
            tool: tool.into(),
            ok,
            version: None,
            hint: hint.into(),
            required: true,
        }
    }

    fn program(tool: &str, args: &[&str], hint: &str) -> Self {
        let output = probe(tool, args);
        Self {
            version: output.as_deref().and_then(version),
            ..Self::new(tool, output.is_some(), hint)
        }
    }

    fn target(name: &str) -> Self {
        Self::new(name, installed(name), &format!("rustup target add {name}"))
    }

    fn optional(mut self) -> Self {
        self.required = false;
        self
    }
}

fn checks(target: Option<Target>) -> Vec<Check> {
    let manifest = toml::from_str::<toml::Table>(WORKSPACE).expect("workspace manifest");
    let minimum = manifest["workspace"]["package"]["rust-version"]
        .as_str()
        .unwrap();
    let mut rust = Check::program(
        "rustc",
        &["--version"],
        &format!("Install Rust {minimum} or newer"),
    );
    let parts = |v: &str| {
        v.split('.')
            .filter_map(|n| n.parse::<u32>().ok())
            .collect::<Vec<_>>()
    };
    rust.ok = rust
        .version
        .as_ref()
        .is_some_and(|v| parts(v) >= parts(minimum));
    let mut checks = vec![
        rust,
        Check::program("cargo", &["--version"], "Install Cargo with rustup"),
    ];
    match target {
        None => (),
        Some(Target::Worker) => {
            checks.push(Check::target("wasm32-unknown-unknown"));
            checks.push(Check::program("node", &["--version"], "Install Node.js 24"));
            checks.push(Check::program(
                "wrangler",
                &["--version"],
                "npm install -g wrangler@4",
            ));
            // The module is built by Spelter itself, with the wasm-bindgen
            // library pinned to the version the module links. Local
            // development runs it in workerd through Wrangler.
            checks.push(
                Check::program("workerd", &["--version"], "npm install -g wrangler@4").optional(),
            );
        }
        Some(Target::Kubernetes) => {
            checks.push(Check::target(&format!(
                "{}-unknown-linux-musl",
                env::consts::ARCH
            )));
            checks.push(Check::program("kind", &["version"], "Install kind"));
            checks.push(Check::program(
                "kubectl",
                &["version", "--client"],
                "Install kubectl",
            ));
            let runtime = env::var_os("KIND_EXPERIMENTAL_PROVIDER");
            let found = ["docker", "podman"].iter().any(|&name| {
                runtime.as_ref().is_none_or(|v| v == name) && probe(name, &["--version"]).is_some()
            });
            checks.push(Check::new(
                "container runtime",
                found,
                "Install Docker or Podman and check KIND_EXPERIMENTAL_PROVIDER",
            ));
            checks.push(
                Check::program(
                    "helm",
                    &["version", "--short"],
                    "Install Helm to render charts",
                )
                .optional(),
            );
            checks.push(
                Check::program(
                    "skopeo",
                    &["--version"],
                    "Install skopeo to publish OCI images",
                )
                .optional(),
            );
        }
        Some(Target::Aws) => {
            let cli = probe("aws", &["--version"]).and_then(|line| {
                version(
                    line.trim()
                        .strip_prefix("aws-cli/")?
                        .split_whitespace()
                        .next()?,
                )
            });
            let supported = cli.as_deref().is_some_and(|v| v.starts_with("2."));
            checks.push(Check {
                version: cli,
                ..Check::new(
                    "aws",
                    supported,
                    "Put AWS CLI v2 first on PATH for profile login and scripts/check lambda",
                )
                .optional()
            });
            let program = env::var_os("AWS_EMULATOR_BIN").unwrap_or_else(|| "aws-emulator".into());
            let emulator = probe(program, &["--version"]);
            checks.push(Check {
                version: emulator.as_deref().and_then(version),
                ..Check::new(
                    "aws-emulator",
                    emulator.is_some(),
                    "Install AWS Emulator or set AWS_EMULATOR_BIN",
                )
            });
            let build = probe("cargo", &["lambda", "--help"]).is_some()
                || (probe("cargo", &["zigbuild", "--help"]).is_some()
                    && probe("zig", &["version"]).is_some());
            checks.push(
                Check::new(
                    "Lambda build",
                    build,
                    "For deployment install Cargo Lambda or cargo-zigbuild and Zig",
                )
                .optional(),
            );
        }
    }
    checks
}

/// The kind of project in the current directory or above, by the provider
/// crate its manifest depends on. A broken or missing manifest is no
/// project: doctor still checks the toolchain.
fn detect() -> Option<Target> {
    let mut dir = env::current_dir().ok()?;
    loop {
        if let Ok(text) = fs::read_to_string(dir.join("Cargo.toml"))
            && let Ok(manifest) = toml::from_str::<toml::Table>(&text)
            && manifest.contains_key("package")
        {
            let depends = |name: &str| {
                ["dependencies", "dev-dependencies", "build-dependencies"]
                    .iter()
                    .filter_map(|table| manifest.get(*table)?.as_table())
                    .any(|table| table.contains_key(name))
            };
            return [
                ("spelter-cloudflare", Target::Worker),
                ("spelter-kubernetes", Target::Kubernetes),
                ("spelter-aws", Target::Aws),
            ]
            .into_iter()
            .find(|(name, _)| depends(name))
            .map(|(_, target)| target);
        }
        if !dir.pop() {
            return None;
        }
    }
}

pub fn run(target: Option<Target>, json: bool) -> io::Result<ExitCode> {
    // In a project, check what it deploys with: a Worker project needs the
    // WebAssembly target and Wrangler.
    let target = target.or_else(detect);
    let checks = checks(target);
    let ready = checks.iter().all(|c| c.ok || !c.required);
    if json {
        let tools: Vec<_> = checks
            .iter()
            .map(|c| {
                json!({
                    "tool":c.tool, "ok":c.ok, "version":c.version, "required":c.required,
                    "hint":(!c.ok).then_some(&c.hint),
                })
            })
            .collect();
        let target = target.and_then(|t| t.to_possible_value());
        println!(
            "{}",
            json!({"target":target.as_ref().map_or("rust", |t| t.get_name()), "ready":ready, "checks":tools})
        );
    } else {
        for c in checks {
            let status = if c.ok {
                "ok"
            } else if c.required {
                "missing"
            } else {
                "optional"
            };
            let detail = if c.ok {
                c.version.unwrap_or_default()
            } else {
                c.hint
            };
            println!("{status:<9} {:<28} {detail}", c.tool);
        }
    }
    Ok(if ready {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
