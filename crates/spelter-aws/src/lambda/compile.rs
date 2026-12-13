//! Building the program into the `bootstrap` binary Lambda runs.
//!
//! Only a deploy builds. A program built to run as a function is compiled
//! without this file.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use sha2::{Digest, Sha256};
use spelter::{Error, Result, ResultExt};
use tokio::process::Command;
use tokio::sync::Mutex;
use zip::write::SimpleFileOptions;

use super::build::{Build, CodeArtifact, Tool};
use super::function::Architecture;

/// The glibc of Amazon Linux 2023, which `provided.al2023` functions run on.
const GLIBC: &str = "2.34";

fn spelter_dir() -> PathBuf {
    std::env::var_os("SPELTER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".spelter"))
}

impl CodeArtifact {
    /// Where the zip is kept between the plan that built it and the apply
    /// that uploads it.
    pub(crate) fn path(&self) -> PathBuf {
        spelter_dir()
            .join("artifacts")
            .join(format!("{}.zip", self.sha256))
    }

    /// The hash the way Lambda reports it: base64 instead of hex.
    pub(crate) fn sha256_base64(&self) -> String {
        let bytes: Vec<u8> = (0..self.sha256.len() / 2)
            .filter_map(|i| u8::from_str_radix(&self.sha256[i * 2..i * 2 + 2], 16).ok())
            .collect();
        base64(&bytes)
    }
}

fn base64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Zip an executable as `bootstrap`, the name `provided.al2023` runs. The
/// entry has a fixed timestamp and mode, so the same executable always
/// gives the same zip and an unchanged function is not uploaded again.
fn zip_bootstrap(executable: &[u8]) -> Result<Vec<u8>> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o755);
    writer.start_file("bootstrap", options)?;
    writer.write_all(executable)?;
    Ok(writer.finish()?.into_inner())
}

async fn succeeds(program: &str, arguments: &[&str]) -> bool {
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

async fn pick_tool(requested: Tool) -> Result<Tool> {
    if requested != Tool::Auto {
        return Ok(requested);
    }
    if succeeds("cargo", &["lambda", "--help"]).await {
        return Ok(Tool::CargoLambda);
    }
    if succeeds("cargo", &["zigbuild", "--help"]).await {
        return Ok(Tool::Zigbuild);
    }
    Err(Error::msg(
        "a Lambda function needs a Linux build of this program, and neither `cargo lambda` nor `cargo zigbuild` is installed. Install one (https://www.cargo-lambda.info or `cargo install cargo-zigbuild` plus zig), or point the function at a binary you built yourself with Build::prebuilt",
    ))
}

async fn target_directory(manifest_dir: &Path) -> Result<PathBuf> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(manifest_dir)
        .stdin(Stdio::null())
        .output()
        .await
        .context("running cargo metadata")?;
    if !output.status.success() {
        return Err(Error::msg(format!(
            "cargo metadata failed in {}: {}",
            manifest_dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    metadata["target_directory"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(|| Error::msg("cargo metadata did not report a target directory"))
}

/// Compile `bin` for Lambda and return the path of the executable.
async fn compile(
    manifest_dir: &Path,
    bin: &str,
    architecture: Architecture,
    tool: Tool,
) -> Result<PathBuf> {
    let triple = match architecture {
        Architecture::X86_64 => "x86_64-unknown-linux-gnu",
        Architecture::Arm64 => "aarch64-unknown-linux-gnu",
    };
    let target = target_directory(manifest_dir).await?;
    let mut command = Command::new("cargo");
    let executable = match tool {
        Tool::CargoLambda => {
            command.args(["lambda", "build", "--release", "--bin", bin]);
            command.arg(match architecture {
                Architecture::X86_64 => "--x86-64",
                Architecture::Arm64 => "--arm64",
            });
            target.join("lambda").join(bin).join("bootstrap")
        }
        Tool::Zigbuild => {
            command.args(["zigbuild", "--release", "--bin", bin, "--target"]);
            command.arg(format!("{triple}.{GLIBC}"));
            target.join(triple).join("release").join(bin)
        }
        Tool::Cargo | Tool::Auto => {
            command.args(["build", "--release", "--bin", bin, "--target", triple]);
            target.join(triple).join("release").join(bin)
        }
    };
    as_a_function(&mut command);
    // Cargo reports progress on stderr; pass it through so a long first
    // build is not silent.
    let status = command
        .current_dir(manifest_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .await
        .context("running cargo")?;
    if !status.success() {
        return Err(Error::msg(format!(
            "building `{bin}` for {triple} failed; the compiler output is above"
        )));
    }
    Ok(executable)
}

/// The flag that tells every spelter crate it is being built to run as a
/// function. They then leave out the engine, the command line, providers
/// and the cloud's control-plane clients: the function is its handlers and
/// the clients they use.
const FUNCTION_FLAG: [&str; 2] = ["--cfg", "spelter_function"];

/// Add [`FUNCTION_FLAG`] to whatever compiler flags the build already
/// has, in the place cargo will read them from.
fn as_a_function(command: &mut Command) {
    // cargo reads flags from the first of these that is set and ignores
    // the rest, so the flag goes where the others are.
    if let Ok(encoded) = std::env::var("CARGO_ENCODED_RUSTFLAGS") {
        let mut flags: Vec<&str> = encoded
            .split('\x1f')
            .filter(|flag| !flag.is_empty())
            .collect();
        flags.extend(FUNCTION_FLAG);
        command.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));
    } else if let Ok(flags) = std::env::var("RUSTFLAGS") {
        command.env("RUSTFLAGS", format!("{flags} {}", FUNCTION_FLAG.join(" ")));
    } else {
        // This one is added to the flags in cargo's config files.
        let existing = std::env::var("CARGO_BUILD_RUSTFLAGS").unwrap_or_default();
        command.env(
            "CARGO_BUILD_RUSTFLAGS",
            format!("{existing} {}", FUNCTION_FLAG.join(" ")).trim(),
        );
    }
}

/// Only a binary that can deploy contains this text. See `DEPLOYER` in
/// `spelter`.
const DEPLOYER: &[u8] = spelter::DEPLOYER.as_bytes();

/// True if an executable was built with the deployer inside.
fn carries_the_deployer(executable: &[u8]) -> bool {
    executable
        .windows(DEPLOYER.len())
        .any(|window| window == DEPLOYER)
}

type Cache = Mutex<HashMap<(PathBuf, String, Architecture), CodeArtifact>>;

/// Functions of one stack usually share one binary. Build it once.
fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

tokio::task_local! {
    /// Only the local HTTP server uses a placeholder. Real plans and
    /// deployments always build the Lambda executable.
    pub(super) static LOCAL_BOOTSTRAP: PathBuf;
}

/// Build the function's code and store the zip in the artifact directory.
pub(crate) async fn build(build: &Build, architecture: Architecture) -> Result<CodeArtifact> {
    if let Ok(path) = LOCAL_BOOTSTRAP.try_with(Clone::clone) {
        return package(&path, false).await;
    }
    let executable = match &build.prebuilt {
        Some(executable) => executable.clone(),
        None => {
            let manifest_dir = match &build.manifest_dir {
                Some(directory) => directory.clone(),
                None => std::env::var_os("CARGO_MANIFEST_DIR")
                    .map(PathBuf::from)
                    .or_else(|| std::env::current_dir().ok())
                    .ok_or_else(|| Error::msg("could not determine which package to build"))?,
            };
            let bin = match &build.bin {
                Some(bin) => bin.clone(),
                None => std::env::current_exe()
                    .ok()
                    .and_then(|path| {
                        path.file_stem()
                            .map(|stem| stem.to_string_lossy().into_owned())
                    })
                    .ok_or_else(|| {
                        Error::msg("could not determine the name of the running binary")
                    })?,
            };
            let key = (manifest_dir.clone(), bin.clone(), architecture);
            let mut cache = cache().lock().await;
            if let Some(artifact) = cache.get(&key) {
                return Ok(artifact.clone());
            }
            let tool = pick_tool(build.tool).await?;
            let executable = compile(&manifest_dir, &bin, architecture, tool).await?;
            let artifact = package(&executable, true).await?;
            cache.insert(key, artifact.clone());
            return Ok(artifact);
        }
    };
    // A binary the program was handed is the program's business.
    package(&executable, false).await
}

/// Zip an executable into the artifact directory. `built` says spelter
/// built it, and then it must have been built as a function.
async fn package(executable: &Path, built: bool) -> Result<CodeArtifact> {
    let bytes = tokio::fs::read(executable)
        .await
        .with_context(|| format!("reading the built function {}", executable.display()))?;
    if built && carries_the_deployer(&bytes) {
        return Err(Error::msg(format!(
            "{} was built with the deployer inside it, so `{}` did not reach the compiler. cargo takes compiler flags from one place only: if you set `target.<triple>.rustflags` for the function's target, add the flag there",
            executable.display(),
            FUNCTION_FLAG.join(" ")
        )));
    }
    let zipped = tokio::task::spawn_blocking(move || zip_bootstrap(&bytes))
        .await
        .map_err(|error| Error::msg(format!("zipping the function failed: {error}")))??;
    let artifact = CodeArtifact {
        sha256: Sha256::digest(&zipped)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        size: zipped.len() as u64,
    };
    let path = artifact.path();
    if tokio::fs::read(&path).await.as_deref().ok() != Some(zipped.as_slice()) {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Concurrent functions can have identical code. Each writer owns
        // its temporary file until it atomically publishes the same zip.
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let temporary = path.with_extension(format!(
            "zip.{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        tokio::fs::write(&temporary, &zipped).await?;
        tokio::fs::rename(&temporary, &path).await?;
    }
    Ok(artifact)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard_alphabet_with_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
    }

    #[test]
    fn a_binary_that_can_deploy_is_told_from_one_that_cannot() {
        let mut executable = b"\x7fELF some code ".to_vec();
        assert!(!carries_the_deployer(&executable));
        executable.extend_from_slice(spelter::DEPLOYER.as_bytes());
        executable.extend_from_slice(b" more code");
        assert!(carries_the_deployer(&executable));
        // This test binary can deploy, so it holds the text itself.
        let this = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(carries_the_deployer(&this));
    }

    #[test]
    fn the_same_executable_always_zips_to_the_same_bytes() {
        let first = zip_bootstrap(b"#!/bin/sh\necho hi\n").unwrap();
        let second = zip_bootstrap(b"#!/bin/sh\necho hi\n").unwrap();
        assert_eq!(first, second);
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(first)).unwrap();
        let entry = archive.by_index(0).unwrap();
        assert_eq!(entry.name().unwrap(), "bootstrap");
        assert_eq!(entry.unix_mode().map(|mode| mode & 0o777), Some(0o755));
    }
}
