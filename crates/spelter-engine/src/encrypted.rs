//! Generated attributes need to be recoverable. Encrypt the typed tree as
//! one authenticated record so its secret markings survive serialization.
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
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

fn invalid() -> Error {
    Error::invalid("could not authenticate generated attributes with this state key")
}

pub(crate) fn key(bytes: [u8; 32]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &bytes).expect("AES-256 uses a 32-byte key"))
}

fn binding(id: Identity<'_>) -> Result<Aad<Vec<u8>>> {
    // The logical ID can change. The generation's instance never does.
    Ok(Aad::from(serde_json::to_vec(&(
        "spelter-attributes-v1",
        id.stack,
        id.stage,
        id.instance,
    ))?))
}

impl Runtime {
    /// Authenticate generated outputs before installing a copied stage.
    pub fn verify_archive(&self, archive: &spelter_core::StateArchive) -> Result<()> {
        for row in archive
            .rows
            .values()
            .filter(|r| r.current.encrypted_attrs.is_some())
        {
            self.restore(
                Identity {
                    stack: &archive.stack,
                    stage: &archive.stage,
                    id: &row.id,
                    instance: &row.current.instance,
                    naming_id: row.current.naming_id.as_deref(),
                },
                &row.current,
            )?;
        }
        Ok(())
    }

    pub(crate) fn require_key(&self) -> Result<&LessSafeKey> {
        self.key.as_deref().ok_or_else(|| {
            Error::invalid(
                "generated secrets require an encryption key. Configure Stack::state_key",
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
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce)
            .map_err(|_| Error::msg("could not obtain a random state nonce"))?;
        let tree = data.map_leaves(&mut |secret| Tree::Leaf(Leaf(secret.expose().clone())));
        let mut ciphertext = serde_json::to_vec(&tree.write())?;
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            binding(id)?,
            &mut ciphertext,
        )
        .map_err(|_| invalid())?;
        let mut record = vec![1];
        record.extend_from_slice(&nonce);
        record.extend(ciphertext);
        Ok(Some(record))
    }

    pub(crate) fn restore(&self, id: Identity<'_>, generation: &Generation) -> Result<Data> {
        let public = generation
            .attrs
            .as_ref()
            .ok_or_else(|| Error::invalid("missing confirmed attributes"))?;
        let Some(record) = &generation.encrypted_attrs else {
            return Ok(Data::from(public.clone()));
        };
        let key = self.require_key()?;
        if record.first() != Some(&1) || record.len() < 29 {
            return Err(invalid());
        }
        let nonce = Nonce::try_assume_unique_for_key(&record[1..13]).map_err(|_| invalid())?;
        let mut buffer = record[13..].to_vec();
        let json = key
            .open_in_place(nonce, binding(id)?, &mut buffer)
            .map_err(|_| invalid())?;
        let tree = Tree::<Leaf>::read(&serde_json::from_slice(json).map_err(|_| invalid())?)?;
        let data = tree.map_leaves(&mut |leaf| Tree::Leaf(Hidden::new(leaf.0.clone())));
        if &data.redacted() != public {
            return Err(invalid());
        }
        Ok(data)
    }
}
