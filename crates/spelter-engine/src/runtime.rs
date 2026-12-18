//! What the engine needs from its surroundings: time and randomness.
//!
//! Both are passed in, so a test can run thousands of deploys without
//! waiting and get the same instance IDs every time.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use spelter_core::{Error, Result};

type Sleep = dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync;
type Entropy = dyn Fn(&mut [u8]) -> Result<()> + Send + Sync;

/// How the engine waits and where it gets random bytes.
#[derive(Clone)]
pub struct Runtime {
    pub(crate) source: Option<Arc<dyn spelter_core::KeySource>>,
    pub(crate) legacy: Option<Arc<ring::aead::LessSafeKey>>,
    pub(crate) keys: Option<Arc<crate::keys::Keys>>,
    pub(crate) record: Option<spelter_core::WrappedKey>,
    pub(crate) installing: bool,
    pub(crate) conversion: Option<(String, String)>,
    sleep: Arc<Sleep>,
    entropy: Arc<Entropy>,
}

impl Runtime {
    /// Wait with `sleep`, and take random bytes from the operating system.
    pub fn new(sleep: impl Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync + 'static) -> Self {
        Runtime {
            source: None,
            legacy: None,
            keys: None,
            record: None,
            installing: false,
            conversion: None,
            sleep: Arc::new(sleep),
            entropy: Arc::new(|bytes| {
                getrandom::fill(bytes)
                    .map_err(|error| Error::msg(format!("could not read random bytes: {error}")))
            }),
        }
    }

    /// Enable authenticated storage for generated secret attributes. Use
    /// the same independent random key for every deploy of this state.
    pub fn state_key(mut self, bytes: [u8; 32]) -> Self {
        self.source = Some(Arc::new(crate::LocalKey::raw(bytes)));
        self.legacy = Some(Arc::new(crate::keys::aes(&bytes)));
        self
    }

    /// Use a client-side stage key service.
    pub fn key_source(mut self, source: Arc<dyn spelter_core::KeySource>) -> Self {
        self.source = Some(source);
        self.legacy = None;
        self
    }

    /// Permit explicit conversion of verified, never-protected stages.
    pub fn temporarily_allow_state_protection(mut self, stage: String, digest: String) -> Self {
        self.conversion = Some((stage, digest));
        self
    }

    /// Never wait. For tests, where a retry should happen at once.
    pub fn instant() -> Self {
        Runtime::new(|_| Box::pin(async {}))
    }

    /// Take random bytes from `entropy` instead of the operating system.
    pub fn entropy(
        mut self,
        entropy: impl Fn(&mut [u8]) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.entropy = Arc::new(entropy);
        self
    }

    pub(crate) async fn sleep(&self, duration: Duration) {
        (self.sleep)(duration).await;
    }

    pub(crate) fn random(&self, bytes: &mut [u8]) -> Result<()> {
        (self.entropy)(bytes)
    }

    /// Random bytes as lowercase hex.
    pub(crate) fn random_hex(&self, length: usize) -> Result<String> {
        let mut bytes = vec![0u8; length];
        self.random(&mut bytes)?;
        Ok(hex(&bytes))
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
