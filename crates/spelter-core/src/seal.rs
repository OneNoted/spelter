//! Sealing: what state holds in place of a secret.
//!
//! Inputs and stack outputs hold salted fingerprints for detecting changes.
//! Generated private attributes live in a separate encrypted record.

use pbkdf2::pbkdf2_hmac;
use serde_json::{Value, json};
use sha2::Sha256;

use crate::data::Hidden;
use crate::error::{Error, Result};
use crate::tree::{Marked, Tree, Written};

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// How many PBKDF2 rounds a fingerprint costs. It makes guessing a
/// low-entropy secret from leaked state this many times slower, and each
/// secret costs a few milliseconds per plan.
const ROUNDS: u32 = 10_000;

/// A salted v1 fingerprint, or its authenticated v3 ciphertext. Only
/// the stage runtime can compare a v3 fingerprint with a supplied value.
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

    /// A marker for conversion. Never compare an unauthenticated old digest.
    /// The engine authenticates this marker at the same address as a digest.
    pub fn unconfirmed() -> Self {
        Self("unconfirmed".into())
    }

    pub fn legacy(encoded: String) -> Result<Self> {
        if !encoded.starts_with("v1:") {
            return Err(Error::invalid("invalid salted fingerprint"));
        }
        Ok(Self(encoded))
    }

    /// The fingerprint of `value` under `salt`.
    pub fn of(salt: &str, value: &Value) -> Seal {
        let mut hash = [0u8; 32];
        pbkdf2_hmac::<Sha256>(
            value.to_string().as_bytes(),
            salt.as_bytes(),
            ROUNDS,
            &mut hash,
        );
        Seal(format!("v1:{salt}:{}", hex(&hash)))
    }

    /// Compare a v1 fingerprint. Protected fingerprints always return false.
    pub fn matches(&self, value: &Value) -> bool {
        let salt = self
            .0
            .strip_prefix("v1:")
            .and_then(|rest| rest.split_once(':'))
            .map(|(salt, _)| salt);
        salt.is_some_and(|salt| Seal::of(salt, value) == *self)
    }
}

impl Written for Seal {
    fn write(&self) -> (&'static str, Value) {
        ("$sealed", json!(self.0))
    }

    fn read(key: &str, value: &Value) -> Result<Self> {
        match (key, value.as_str()) {
            ("$sealed", Some(seal)) => Ok(Seal(seal.to_string())),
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
    /// A salted, comparable fingerprint of a private input.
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
