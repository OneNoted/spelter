//! Sealing: what state holds in place of a secret.

use serde_json::{Value, json};

use crate::data::Hidden;
use crate::error::{Error, Result};
use crate::tree::{Marked, Tree, Written};

#[derive(Clone, PartialEq, Eq)]
pub struct Seal(String);

impl std::fmt::Debug for Seal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Seal(<sealed>)")
    }
}

impl Seal {
    pub fn encoded(&self) -> &str {
        &self.0
    }

    pub fn protected(ciphertext: &str) -> Self {
        Self(format!("v3:{ciphertext}"))
    }
}

impl Written for Seal {
    fn write(&self) -> (&'static str, Value) {
        ("$sealed", json!(self.0))
    }

    fn read(key: &str, value: &Value) -> Result<Self> {
        match (key, value.as_str()) {
            ("$sealed", Some(seal)) if seal.starts_with("v3:") => Ok(Seal(seal.to_string())),
            ("$sealed", Some(_)) => Err(Error::invalid(
                "invalid fingerprint. Restore a complete protected backup",
            )),
            ("$sealed", None) => Err(Error::invalid("a sealed secret holds text")),
            _ => Err(Error::invalid(format!("unknown expression `{key}`"))),
        }
    }
}

impl Marked for Seal {
    const MARKER: &'static str = "$spelter::Sealed";
    const ACCEPTS_PLAIN: bool = false;
    const MISPLACED: &'static str =
        "state holds a secret here, and a secret cannot be read back from state";

    fn reveal(self) -> Value {
        Value::Null
    }
}

/// A value as state records it: secrets are fingerprints.
pub type Sealed = Tree<Seal>;

/// The only non-public inputs a provider can see while forecasting. This
/// type cannot carry credential material, even inside a low-level provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Veil {
    Seal(Seal),
    /// An output that is only known at apply time.
    Unknown,
}

/// A transient leaf while the engine resolves and seals inputs.
#[derive(Clone, Debug, PartialEq)]
pub enum Opaque {
    /// A secret.
    Secret(Hidden),
    /// Not known until something else has been deployed.
    Unknown,
}

/// A value as far as it is known before a deploy.
pub type Partial = Tree<Opaque>;
