//! Local envelope sources and independent per-stage working keys.
use aes_siv::{KeyInit, siv::Aes256Siv};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    hkdf,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use spelter_core::{BoxFuture, DataKey, Error, KeySource, Result, Seal};
use std::sync::Arc;

pub(crate) fn invalid() -> Error {
    Error::invalid("could not authenticate stage data. Check the state key, stack and stage")
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| Error::msg("state encryption needs OS randomness"))?;
    Ok(bytes)
}

pub(crate) fn aes(bytes: &[u8; 32]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, bytes).expect("AES-256 uses a 32-byte key"))
}

pub(crate) fn encrypt(key: &LessSafeKey, aad: Aad<Vec<u8>>, mut data: Vec<u8>) -> Result<Vec<u8>> {
    // Independent 96-bit OS randomness, including across process restarts.
    // NIST SP 800-38D §§8.2.2, 8.3: rotate before 2^32 uses of one key.
    // https://doi.org/10.6028/NIST.SP.800-38D
    let nonce = random::<12>()?;
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), aad, &mut data)
        .map_err(|_| invalid())?;
    let mut result = nonce.to_vec();
    result.extend(data);
    Ok(result)
}

pub(crate) fn decrypt(key: &LessSafeKey, aad: Aad<Vec<u8>>, record: &[u8]) -> Result<Vec<u8>> {
    let (nonce, data) = record.split_at_checked(12).ok_or_else(invalid)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| invalid())?;
    let mut data = data.to_vec();
    let len = key
        .open_in_place(nonce, aad, &mut data)
        .map_err(|_| invalid())?
        .len();
    data.truncate(len);
    Ok(data)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Derivation {
    algorithm: String,
    version: u32,
    memory_kib: u32,
    passes: u32,
    lanes: u32,
    salt: [u8; 16],
}

impl Derivation {
    fn new() -> Result<Self> {
        // RFC 9106 §4, second recommended profile for memory-constrained
        // hosts: https://www.rfc-editor.org/rfc/rfc9106.html#section-4
        Ok(Self {
            algorithm: "argon2id".into(),
            version: 19,
            memory_kib: 65536,
            passes: 3,
            lanes: 4,
            salt: random()?,
        })
    }

    fn key(&self, passphrase: &str) -> Result<LessSafeKey> {
        // Allow known profiles only. Never allocate an amount chosen by a store.
        if (
            self.algorithm.as_str(),
            self.version,
            self.memory_kib,
            self.passes,
            self.lanes,
        ) != ("argon2id", 19, 65536, 3, 4)
            || passphrase.is_empty()
        {
            return Err(invalid());
        }
        let params = Params::new(self.memory_kib, self.passes, self.lanes, Some(32))
            .map_err(|_| invalid())?;
        let mut bytes = [0; 32];
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(passphrase.as_bytes(), &self.salt, &mut bytes)
            .map_err(|_| invalid())?;
        Ok(aes(&bytes))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    #[serde(skip_serializing_if = "Option::is_none")]
    kdf: Option<Derivation>,
    ciphertext: String,
}

/// Local AES-256-GCM wrapping with a random key or a lazily read passphrase.
pub struct LocalKey(Backing);
enum Backing {
    Raw(DataKey),
    Passphrase(Arc<dyn Fn() -> Result<String> + Send + Sync>),
}

impl LocalKey {
    pub fn raw(bytes: [u8; 32]) -> Self {
        Self(Backing::Raw(DataKey::new(bytes)))
    }

    pub fn passphrase(read: impl Fn() -> Result<String> + Send + Sync + 'static) -> Self {
        Self(Backing::Passphrase(Arc::new(read)))
    }

    fn wrapping_key(&self, kdf: Option<&Derivation>) -> Result<LessSafeKey> {
        match (&self.0, kdf) {
            (Backing::Raw(key), None) => Ok(aes(key.expose())),
            (Backing::Passphrase(read), Some(kdf)) => kdf.key(&read().map_err(|_| invalid())?),
            _ => Err(invalid()),
        }
    }

    fn binding(&self, stack: &str, stage: &str, kdf: Option<&Derivation>) -> Result<Aad<Vec<u8>>> {
        // RFC 5116 §3.3: the JSON tuple unambiguously authenticates the
        // envelope domain, source, location and KDF parameters as associated data.
        Ok(Aad::from(serde_json::to_vec(&(
            "stage-key-v1",
            self.id(),
            stack,
            stage,
            kdf,
        ))?))
    }
}

impl std::fmt::Debug for LocalKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

impl KeySource for LocalKey {
    fn id(&self) -> &str {
        match self.0 {
            Backing::Raw(_) => "raw",
            Backing::Passphrase(_) => "passphrase",
        }
    }

    fn generate<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<(DataKey, Value)>> {
        Box::pin(async move {
            let key = DataKey::new(random()?);
            let payload = self.wrap(stack, stage, &key).await?;
            Ok((key, payload))
        })
    }

    fn wrap<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        key: &'a DataKey,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let kdf = matches!(self.0, Backing::Passphrase(_))
                .then(Derivation::new)
                .transpose()?;
            let wrapped = encrypt(
                &self.wrapping_key(kdf.as_ref())?,
                self.binding(stack, stage, kdf.as_ref())?,
                key.expose().to_vec(),
            )?;
            Ok(serde_json::to_value(Envelope {
                kdf,
                ciphertext: STANDARD.encode(wrapped),
            })?)
        })
    }

    fn unwrap<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        payload: &'a Value,
    ) -> BoxFuture<'a, Result<DataKey>> {
        Box::pin(async move {
            let envelope: Envelope =
                serde_json::from_value(payload.clone()).map_err(|_| invalid())?;
            let kdf = envelope.kdf.as_ref();
            let bytes = decrypt(
                &self.wrapping_key(kdf)?,
                self.binding(stack, stage, kdf)?,
                &STANDARD
                    .decode(envelope.ciphertext)
                    .map_err(|_| invalid())?,
            )?;
            Ok(DataKey::new(bytes.try_into().map_err(|_| invalid())?))
        })
    }
}

pub(crate) struct Keys {
    pub attrs: LessSafeKey,
    fingerprint: [u8; 64],
    pub data: DataKey,
}

struct Length(usize);
impl hkdf::KeyType for Length {
    fn len(&self) -> usize {
        self.0
    }
}

impl Keys {
    pub fn derive(data: DataKey, stack: &str, stage: &str) -> Result<Self> {
        // RFC 5869 §§2, 3.2: independent info labels bind each derived
        // key to its purpose and stage even if a source repeats a data key.
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, b"stage-v1").extract(data.expose());
        let derive = |purpose: &str, out: &mut [u8]| -> Result<()> {
            let info = serde_json::to_vec(&(purpose, stack, stage))?;
            prk.expand(&[&info], Length(out.len()))
                .map_err(|_| invalid())?
                .fill(out)
                .map_err(|_| invalid())
        };
        let mut attrs = [0; 32];
        let mut fingerprint = [0; 64];
        derive("attributes", &mut attrs)?;
        derive("fingerprints", &mut fingerprint)?;
        Ok(Self {
            attrs: aes(&attrs),
            fingerprint,
            data,
        })
    }

    // RFC 5297 §4: deterministic authenticated encryption needs no nonce.
    // The input is a randomly salted fingerprint, never the secret. Keeping
    // this reversible lets rotation rekey even retired rows, and makes a
    // projected v1 upgrade identical when replaying a saved approval.
    pub fn protect(&self, seal: &Seal) -> Result<Seal> {
        let bytes = Aes256Siv::new(&self.fingerprint.into())
            .encrypt([b"fingerprint-v2"], seal.encoded().as_bytes())
            .map_err(|_| invalid())?;
        Ok(Seal::protected(&STANDARD.encode(bytes)))
    }

    pub fn open(&self, seal: &Seal) -> Result<Seal> {
        let text = seal.encoded().strip_prefix("v2:").ok_or_else(invalid)?;
        let bytes = STANDARD.decode(text).map_err(|_| invalid())?;
        let plain = Aes256Siv::new(&self.fingerprint.into())
            .decrypt([b"fingerprint-v2"], &bytes)
            .map_err(|_| invalid())?;
        Seal::legacy(String::from_utf8(plain).map_err(|_| invalid())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use serde_json::json;

    #[test]
    fn local_sources_bind_the_stage_and_keep_the_two_keys_separate() {
        block_on(async {
            let raw = LocalKey::raw([4; 32]);
            let password = LocalKey::passphrase(|| Ok("local-canary-password".into()));
            for source in [&raw, &password] {
                let (data, payload) = source.generate("one", "prod").await.unwrap();
                let (other, _) = source.generate("one", "prod").await.unwrap();
                assert_ne!(data.expose(), other.expose());
                assert!(
                    !format!("{source:?} {payload} {data:?}").contains("local-canary-password")
                );
                let decoded = source.unwrap("one", "prod", &payload).await.unwrap();
                assert_eq!(decoded.expose(), data.expose());
                for (stack, stage) in [("two", "prod"), ("one", "test")] {
                    assert!(source.unwrap(stack, stage, &payload).await.is_err());
                }
                let keys = Keys::derive(data, "one", "prod").unwrap();
                let wrong = Keys::derive(other, "one", "prod").unwrap();
                let value = json!("local-canary-value");
                let digest = Seal::of("random-salt", &value);
                let seal = keys.protect(&digest).unwrap();
                assert!(!seal.matches(&value));
                assert!(keys.open(&seal).unwrap().matches(&value));
                assert!(wrong.open(&seal).is_err());
                let encrypted = encrypt(&keys.attrs, Aad::from(vec![]), vec![1]).unwrap();
                let prefix: &[u8; 32] = keys.fingerprint[..32].try_into().unwrap();
                assert!(decrypt(&aes(prefix), Aad::from(vec![]), &encrypted).is_err());
            }
            let (_, mut envelope) = password.generate("one", "prod").await.unwrap();
            envelope["kdf"]["memory_kib"] = json!(1);
            assert!(password.unwrap("one", "prod", &envelope).await.is_err());
            let broken = LocalKey::passphrase(|| Err(Error::msg("local-canary-password")));
            let error = broken.generate("one", "prod").await.unwrap_err();
            assert!(!format!("{error} {error:?}").contains("local-canary-password"));
        });
    }
}
