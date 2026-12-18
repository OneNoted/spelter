//! Client-side envelopes. A store handles only the public key record.
use crate::{BoxFuture, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A random, 256-bit stage key. Never serialize or log the exposed bytes.
pub struct DataKey([u8; 32]);

impl Drop for DataKey {
    fn drop(&mut self) {
        // zeroize uses volatile writes and a compiler fence. This clears
        // this allocation only, not copies made by the compiler or callers.
        zeroize::Zeroize::zeroize(&mut self.0);
        #[cfg(test)]
        assert!(self.0 == [0; 32]);
    }
}

impl DataKey {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn expose(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for DataKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DataKey(<secret>)")
    }
}

/// A stage's public envelope. The payload must contain only ciphertext
/// and public parameters. The wrapping time is Unix time in seconds.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WrappedKey {
    pub source: String,
    pub wrapped_at: u64,
    pub payload: Value,
}

impl std::fmt::Debug for WrappedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WrappedKey")
            .field("source", &self.source)
            .field("wrapped_at", &self.wrapped_at)
            .finish_non_exhaustive()
    }
}

/// A trusted client-side key service. Use a stable, public identity.
/// Authenticate both names on every operation. Return only public
/// parameters and authenticated ciphertext in the JSON payload.
pub trait KeySource: Send + Sync + 'static {
    fn id(&self) -> &str;

    /// Only a source that sanitizes every error may expose more detail.
    fn public_error(&self, _error: crate::Error) -> crate::Error {
        crate::Error::invalid(format!(
            "could not authenticate the stage key with {}. Check the key, passphrase or service permissions or restore a complete trusted backup",
            self.id()
        ))
    }

    /// Generate a fresh random key and its envelope in one operation.
    fn generate<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<(DataKey, Value)>>;

    /// Wrap an existing key without changing the stage's data.
    fn wrap<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        key: &'a DataKey,
    ) -> BoxFuture<'a, Result<Value>>;

    fn unwrap<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        payload: &'a Value,
    ) -> BoxFuture<'a, Result<DataKey>>;
}

#[test]
fn data_keys_run_cleanup_on_drop() {
    assert!(std::mem::needs_drop::<DataKey>());
    drop(DataKey::new([1; 32]));
}
