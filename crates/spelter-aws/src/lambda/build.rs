//! Building the program into the `bootstrap` binary Lambda runs.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spelter::{Error, Result, ResultExt};
use tokio::process::Command;
use tokio::sync::Mutex;
use zip::write::SimpleFileOptions;

use super::Architecture;

/// The glibc of Amazon Linux 2023, which `provided.al2023` functions run on.
const GLIBC: &str = "2.34";

/// The tool that compiles the function for Lambda's Linux.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tool {
    /// Use `cargo lambda` if it is installed, otherwise `cargo zigbuild`.
    #[default]
    Auto,
    /// `cargo lambda build`, the tool the AWS documentation uses.
    CargoLambda,
    /// `cargo zigbuild`, which links against Amazon Linux's glibc from any
    /// host.
    Zigbuild,
    /// Plain `cargo build --target`. Only right when the host's C library
    /// is no newer than Amazon Linux's, as in a matching build container.
    Cargo,
}

/// How to produce a function's code.
///
/// The default builds the binary that is running, which is what makes a
/// function's handler and its infrastructure one program: the package in
/// `$CARGO_MANIFEST_DIR` (set by `cargo run`), the binary named like the
/// current executable.
#[derive(Clone, Debug, Default)]
pub struct Build {
    pub(crate) manifest_dir: Option<PathBuf>,
    pub(crate) bin: Option<String>,
    pub(crate) tool: Tool,
    pub(crate) prebuilt: Option<PathBuf>,
}

impl Build {
    /// Build the running binary with the tool found on this machine.
    pub fn new() -> Self {
        Build::default()
    }

    /// The directory of the package to build, instead of
    /// `$CARGO_MANIFEST_DIR`.
    pub fn manifest_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.manifest_dir = Some(directory.into());
        self
    }

    /// The binary target to build, instead of the running executable's name.
    pub fn bin(mut self, name: impl Into<String>) -> Self {
        self.bin = Some(name.into());
        self
    }

    /// The tool to compile with.
    pub fn tool(mut self, tool: Tool) -> Self {
        self.tool = tool;
        self
    }

    /// Skip the build and deploy this file: a Linux executable for the
    /// function's architecture, built from this same program.
    pub fn prebuilt(mut self, executable: impl Into<PathBuf>) -> Self {
        self.prebuilt = Some(executable.into());
        self
    }
}

/// A built function: a zip in the artifact directory, named by its hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeArtifact {
    /// The SHA-256 of the zip, in hex.
    pub sha256: String,
    /// The size of the zip in bytes.
    pub size: u64,
}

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
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let bits = u32::from(group[0]) << 16 | u32::from(group[1]) << 8 | u32::from(group[2]);
        for position in 0..4 {
            if position <= chunk.len() {
                text.push(ALPHABET[(bits >> (18 - 6 * position) & 63) as usize] as char);
            } else {
                text.push('=');
            }
        }
    }
    text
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

type Cache = Mutex<HashMap<(PathBuf, String, Architecture), CodeArtifact>>;

/// Functions of one stack usually share one binary. Build it once.
fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Build the function's code and store the zip in the artifact directory.
pub(crate) async fn build(build: &Build, architecture: Architecture) -> Result<CodeArtifact> {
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
            let artifact = package(&executable).await?;
            cache.insert(key, artifact.clone());
            return Ok(artifact);
        }
    };
    package(&executable).await
}

/// Zip an executable into the artifact directory.
async fn package(executable: &Path) -> Result<CodeArtifact> {
    let bytes = tokio::fs::read(executable)
        .await
        .with_context(|| format!("reading the built function {}", executable.display()))?;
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
    if !path.exists() {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let temporary = path.with_extension("zip.tmp");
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
