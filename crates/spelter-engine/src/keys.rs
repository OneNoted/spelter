//! Local envelope sources and independent per-stage working keys.
use crate::seal::Location;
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
use zeroize::Zeroizing;

pub(crate) fn invalid() -> Error {
    Error::invalid(
        "could not authenticate stage data. Check the state key, stack and stage or restore a complete trusted backup",
    )
}

#[cfg(test)]
thread_local! {
    static LAST_OS_NONCE: std::cell::Cell<Option<[u8; 12]>> = const { std::cell::Cell::new(None) };
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| Error::msg("state encryption needs OS randomness"))?;
    #[cfg(test)]
    if let Ok(nonce) = bytes.as_slice().try_into() {
        LAST_OS_NONCE.set(Some(nonce));
    }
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
        let mut bytes = Zeroizing::new([0; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(passphrase.as_bytes(), &self.salt, &mut bytes[..])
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
            (Backing::Passphrase(read), Some(kdf)) => {
                kdf.key(&Zeroizing::new(read().map_err(|_| invalid())?))
            }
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
            let bytes = Zeroizing::new(bytes);
            Ok(DataKey::new(
                bytes.as_slice().try_into().map_err(|_| invalid())?,
            ))
        })
    }
}

pub(crate) struct Keys {
    pub stack: String,
    pub stage: String,
    pub attrs: LessSafeKey,
    fingerprint: Zeroizing<[u8; 64]>,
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
        let mut attrs = Zeroizing::new([0; 32]);
        let mut fingerprint = [0; 64];
        derive("attributes", &mut attrs[..])?;
        derive("fingerprints", &mut fingerprint)?;
        Ok(Self {
            stack: stack.into(),
            stage: stage.into(),
            attrs: aes(&attrs),
            fingerprint: Zeroizing::new(fingerprint),
            data,
        })
    }

    // RFC 5297 §§2.6, 4 and RFC 5116 §3.3: deterministic SIV over a
    // randomly salted digest, with an unambiguous tuple as associated data.
    fn binding(&self, location: Location<'_>, path: &[Value]) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "fingerprint-v3",
            &self.stack,
            &self.stage,
            location,
            path,
        ))?)
    }

    pub fn protect(&self, seal: &Seal, location: Location<'_>, path: &[Value]) -> Result<Seal> {
        let bytes = Aes256Siv::new((&*self.fingerprint).into())
            .encrypt([self.binding(location, path)?], seal.encoded().as_bytes())
            .map_err(|_| invalid())?;
        Ok(Seal::protected(&STANDARD.encode(bytes)))
    }

    pub fn open(&self, seal: &Seal, location: Location<'_>, path: &[Value]) -> Result<Seal> {
        let text = seal.encoded().strip_prefix("v3:").ok_or_else(invalid)?;
        let bytes = STANDARD.decode(text).map_err(|_| invalid())?;
        let plain = Aes256Siv::new((&*self.fingerprint).into())
            .decrypt([self.binding(location, path)?], &bytes)
            .map_err(|_| invalid())?;
        if plain == Seal::unconfirmed().encoded().as_bytes() {
            return Ok(Seal::unconfirmed());
        }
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
                let seal = keys.protect(&digest, Location::Outputs, &[]).unwrap();
                assert!(!seal.matches(&value));
                assert!(
                    keys.open(&seal, Location::Outputs, &[])
                        .unwrap()
                        .matches(&value)
                );
                assert!(wrong.open(&seal, Location::Outputs, &[]).is_err());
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

    #[test]
    fn only_the_published_profile_and_nonempty_passphrases_are_accepted() {
        let profile = Derivation::new().unwrap();
        assert!(profile.key("").is_err());
        for (field, other) in [
            ("algorithm", json!("argon2i")),
            ("version", json!(16)),
            ("memory_kib", json!(8192)),
            ("passes", json!(1)),
            ("lanes", json!(1)),
        ] {
            // Each alternative is individually valid for the underlying KDF.
            let mut altered = json!(profile);
            altered[field] = other;
            assert!(
                serde_json::from_value::<Derivation>(altered)
                    .unwrap()
                    .key("pass")
                    .is_err(),
                "{field}"
            );
        }
        let source = LocalKey::passphrase(|| Ok(String::new()));
        assert!(block_on(source.generate("shop", "prod")).is_err());
    }

    #[test]
    fn envelope_authenticates_the_source_and_the_complete_profile() {
        // Check the wire AAD independently. A round trip alone would miss
        // dropping the same field on both sides.
        let source = LocalKey::passphrase(|| Ok("pass".into()));
        let kdf = Derivation::new().unwrap();
        let aad = source.binding("shop", "prod", Some(&kdf)).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(aad.as_ref()).unwrap(),
            json!(["stage-key-v1", "passphrase", "shop", "prod", kdf])
        );
    }

    #[test]
    fn repeated_gcm_writes_use_fresh_os_nonces() {
        let key = aes(&[3; 32]);
        let write = || encrypt(&key, Aad::from(vec![]), vec![4; 32]).unwrap();
        let a = write();
        assert_eq!(a[..12], LAST_OS_NONCE.take().unwrap());
        let b = write();
        assert_eq!(b[..12], LAST_OS_NONCE.take().unwrap());
        assert_ne!(&a[..12], &b[..12]);
        assert_ne!(&a[12..], &b[12..]);
        assert_eq!(decrypt(&key, Aad::from(vec![]), &a).unwrap(), [4; 32]);
    }

    #[test]
    fn working_keys_and_fingerprint_addresses_separate_domains() {
        let derive = |stack, stage| Keys::derive(DataKey::new([1; 32]), stack, stage).unwrap();
        let keys = derive("app", "prod");
        let attrs = encrypt(&keys.attrs, Aad::from(vec![]), vec![3]).unwrap();
        for other in [derive("web", "prod"), derive("app", "test")] {
            assert_ne!(keys.fingerprint, other.fingerprint);
            assert!(decrypt(&other.attrs, Aad::from(vec![]), &attrs).is_err());
        }
        let loc = Location::Inputs("Site", "a");
        let path = [json!("props"), json!("a/b"), json!(0)];
        let aad = keys.binding(loc, &path).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&aad).unwrap(),
            json!(["fingerprint-v3","app","prod",{"Inputs":["Site","a"]},path])
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&keys.binding(Location::Source("token"), &[]).unwrap())
                .unwrap(),
            json!(["fingerprint-v3","app","prod",{"Source":"token"},[]])
        );
        let digest = Seal::of("salt", &json!("value"));
        let seal = keys.protect(&digest, loc, &path).unwrap();
        for other in [
            Location::Inputs("Site", "b"),
            Location::Inputs("Other", "a"),
            Location::Outputs,
            Location::Source("a"),
        ] {
            assert!(keys.open(&seal, other, &path).is_err());
        }
        assert!(
            keys.open(&seal, loc, &[json!("props"), json!("a/b"), json!("0")])
                .is_err()
        );
        assert!(
            keys.open(
                &seal,
                loc,
                &[json!("props"), json!("a"), json!("b"), json!(0)]
            )
            .is_err()
        );
        let nested = keys.protect(&seal, loc, &path).unwrap();
        assert!(keys.open(&nested, loc, &path).is_err());
    }
}
