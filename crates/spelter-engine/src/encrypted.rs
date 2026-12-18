//! Generated attributes need to be recoverable. Encrypt the typed tree as
//! one authenticated record so its secret markings survive serialization.
use crate::keys::{decrypt, encrypt, invalid};
use ring::aead::{Aad, LessSafeKey};
use serde_json::Value;
use spelter_core::{Data, Error, Generation, Hidden, Identity, Result, Tree, Written};

use crate::Runtime;

struct Leaf(Value);
impl Written for Leaf {
    fn write(&self) -> (&'static str, Value) {
        ("$private", self.0.clone())
    }
    fn read(key: &str, value: &Value) -> Result<Self> {
        if key != "$private" {
            return Err(invalid());
        }
        Ok(Self(value.clone()))
    }
}

fn binding(version: u8, id: Identity<'_>) -> Result<Aad<Vec<u8>>> {
    // RFC 5116 §3.3: an unambiguous tuple binds this record to one
    // generation. Its logical ID can change on rename, its instance cannot.
    Ok(Aad::from(serde_json::to_vec(&(
        format!("spelter-attributes-v{version}"),
        id.stack,
        id.stage,
        id.instance,
    ))?))
}

impl Runtime {
    pub(crate) fn require_key(&self) -> Result<&LessSafeKey> {
        self.keys.as_ref().map(|k| &k.attrs).ok_or_else(|| {
            Error::invalid(
                "generated secrets require an encryption key. Configure Stack::state_key or Stack::key_source",
            )
        })
    }

    pub(crate) fn encrypt(
        &self,
        id: Identity<'_>,
        data: &Data,
        private: bool,
    ) -> Result<Option<Vec<u8>>> {
        // Authenticate optional secret fields even when all are currently
        // absent. A missing record must be distinguishable from None.
        if !private && data.is_plain() {
            return Ok(None);
        }
        let key = self.require_key()?;
        let tree = data.map_leaves(&mut |secret| Tree::Leaf(Leaf(secret.expose().clone())));
        let mut record = vec![2];
        record.extend(encrypt(
            key,
            binding(2, id)?,
            serde_json::to_vec(&tree.write())?,
        )?);
        Ok(Some(record))
    }

    pub(crate) fn restore(&self, id: Identity<'_>, generation: &Generation) -> Result<Data> {
        let public = generation
            .attrs()
            .ok_or_else(|| Error::invalid("missing confirmed attributes"))?;
        let Some(record) = generation.encrypted_attrs() else {
            return Ok(Data::from(public.clone()));
        };
        let (&version, body) = record.split_first().ok_or_else(invalid)?;
        let key = match version {
            1 if self.installing || self.record.is_none() => {
                self.legacy.as_deref().ok_or_else(|| {
                    Error::invalid(
                        "legacy encrypted attributes require the original raw Stack::state_key",
                    )
                })?
            }
            2 => self.require_key()?,
            _ => return Err(invalid()),
        };
        let json = decrypt(key, binding(version, id)?, body)?;
        let tree = Tree::<Leaf>::read(&serde_json::from_slice(&json).map_err(|_| invalid())?)?;
        let data = tree.map_leaves(&mut |leaf| Tree::Leaf(Hidden::new(leaf.0.clone())));
        if &data.redacted() != public {
            return Err(invalid());
        }
        Ok(data)
    }
}
