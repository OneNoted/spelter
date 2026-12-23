//! Builds a binary of a Cargo workspace for Linux and packs it into an OCI
//! image: the executable alone, with the system roots and users it needs. The
//! feature `push` uploads an image to a registry, and `dockerfile` has Docker
//! or Podman build one.

mod binary;
#[cfg(feature = "dockerfile")]
mod context;
#[cfg(feature = "dockerfile")]
mod engine;
mod image;
#[cfg(feature = "push")]
mod push;
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing;

pub use binary::{Binary, UNFLAGGED, executable, inspect};
#[cfg(feature = "dockerfile")]
pub use context::Context;
#[cfg(feature = "dockerfile")]
pub use engine::Engine;
pub use image::{Blob, Content, Image, Runs};
#[cfg(feature = "push")]
pub use push::Registry;

/// A processor an image can be built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    Amd64,
    Arm64,
}

impl Architecture {
    /// By the name an image, a Kubernetes node or Rust gives it.
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "x86_64" | "amd64" => Some(Self::Amd64),
            "aarch64" | "arm64" => Some(Self::Arm64),
            _ => None,
        }
    }

    /// As an image names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Amd64 => "amd64",
            Self::Arm64 => "arm64",
        }
    }

    /// The Rust target of a static executable.
    pub fn target(self) -> &'static str {
        match self {
            Self::Amd64 => "x86_64-unknown-linux-musl",
            Self::Arm64 => "aarch64-unknown-linux-musl",
        }
    }
}
