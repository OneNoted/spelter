use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// What compiles the function for Lambda's Linux.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tool {
    /// Use `cargo lambda` if it is installed, otherwise `cargo zigbuild`.
    #[default]
    Auto,
    /// `cargo lambda build`.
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
/// The default builds the running binary: the package in `$CARGO_MANIFEST_DIR`
/// (set by `cargo run`) and the binary named like the current executable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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

    /// Instead of `$CARGO_MANIFEST_DIR`.
    pub fn manifest_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.manifest_dir = Some(directory.into());
        self
    }

    /// Instead of the running executable's name.
    pub fn bin(mut self, name: impl Into<String>) -> Self {
        self.bin = Some(name.into());
        self
    }

    pub fn tool(mut self, tool: Tool) -> Self {
        self.tool = tool;
        self
    }

    /// Skip the build and deploy this Linux executable for the function's
    /// architecture, built from this same program.
    pub fn prebuilt(mut self, executable: impl Into<PathBuf>) -> Self {
        self.prebuilt = Some(executable.into());
        self
    }
}

/// A built function: a zip in the artifact directory, named by its hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeArtifact {
    /// Of the zip, in hex.
    pub sha256: String,
    /// Of the zip, in bytes.
    pub size: u64,
}
