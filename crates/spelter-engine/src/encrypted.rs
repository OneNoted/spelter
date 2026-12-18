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
    // generation. Only the explicit 337c41f conversion reads the old tuple.
    let domain = format!("spelter-attributes-v{version}");
    Ok(Aad::from(if version == 1 {
        serde_json::to_vec(&(domain, id.stack, id.stage, id.instance))?
    } else {
        serde_json::to_vec(&(domain, id.stack, id.stage, id.id, id.instance))?
    }))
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
        let mut record = vec![3];
        record.extend(encrypt(
            key,
            binding(3, id)?,
            serde_json::to_vec(&tree.write())?,
        )?);
        Ok(Some(record))
    }

    pub(crate) fn restore(&self, id: Identity<'_>, generation: &Generation) -> Result<Data> {
        let Some(record) = generation.encrypted_attrs() else {
            return generation
                .attrs()
                .cloned()
                .map(Data::from)
                .ok_or_else(|| Error::invalid("missing confirmed attributes"));
        };
        let (&version, body) = record.split_first().ok_or_else(invalid)?;
        let key = match version {
            1 if self.record.is_none() => self.legacy.as_deref().ok_or_else(|| {
                Error::invalid(
                    "legacy encrypted attributes require the original raw Stack::state_key",
                )
            })?,
            1 => return Err(spelter_core::StateArchive::older_writer()),
            3 => self.require_key()?,
            _ => return Err(invalid()),
        };
        let json = decrypt(key, binding(version, id)?, body)?;
        let tree = Tree::<Leaf>::read(&serde_json::from_slice(&json).map_err(|_| invalid())?)?;
        let data = tree.map_leaves(&mut |leaf| Tree::Leaf(Hidden::new(leaf.0.clone())));
        if generation
            .attrs()
            .is_some_and(|public| &data.redacted() != public)
        {
            return Err(invalid());
        }
        Ok(data)
    }
}

#[test]
fn attributes_authenticate_the_complete_generation_address() {
    let identity = Identity {
        stack: "app",
        stage: "prod",
        id: "Site",
        instance: "a",
        naming_id: None,
    };
    let address = binding(3, identity).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(address.as_ref()).unwrap(),
        serde_json::json!(["spelter-attributes-v3", "app", "prod", "Site", "a"])
    );
}
