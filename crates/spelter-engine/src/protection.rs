//! An operation gets its own runtime scoped to exactly one stage. A plan
//! can outlive it and carries only the public envelope, never a working key.
use crate::{
    Engine, Runtime,
    keys::{Keys, invalid},
    seal::{Location, at_paths},
};
use serde_json::Value;
use spelter_core::{
    DataKey, Error, Identity, Inputs, KeySource, Result, Row, Seal, Sealed, StateArchive,
    StateWriter, WrappedKey,
};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

fn record(source: &dyn KeySource, payload: Value) -> Result<WrappedKey> {
    Ok(WrappedKey {
        source: source.id().into(),
        wrapped_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::msg("invalid system time"))?
            .as_secs(),
        payload,
    })
}

fn missing(source: &str) -> Error {
    Error::invalid(format!(
        "this stage needs {source}. Configure Stack::key_source or restore the original Stack::state_key"
    ))
}

impl Runtime {
    fn scoped(
        &self,
        stack: &str,
        stage: &str,
        key: DataKey,
        record: WrappedKey,
        installing: bool,
    ) -> Result<Self> {
        let mut runtime = self.clone();
        runtime.keys = Some(Arc::new(Keys::derive(key, stack, stage)?));
        runtime.record = Some(record);
        runtime.installing = installing;
        Ok(runtime)
    }

    async fn open(
        &self,
        stack: &str,
        stage: &str,
        envelope: &WrappedKey,
        installing: bool,
    ) -> Result<Self> {
        let source = self
            .source
            .as_deref()
            .ok_or_else(|| missing(&envelope.source))?;
        if source.id() != envelope.source {
            return Err(Error::invalid(format!(
                "stage key was wrapped by {}, configured source is {}. Restore the original source or rewrap the stage",
                envelope.source,
                source.id()
            )));
        }
        let key = source
            .unwrap(stack, stage, &envelope.payload)
            .await
            .map_err(|error| source.public_error(error))?;
        self.scoped(stack, stage, key, envelope.clone(), installing)
    }

    async fn generate(&self, stack: &str, stage: &str) -> Result<Self> {
        let source = self
            .source
            .as_deref()
            .ok_or_else(|| missing("a key source"))?;
        let (key, payload) = source
            .generate(stack, stage)
            .await
            .map_err(|error| source.public_error(error))?;
        let check = source
            .unwrap(stack, stage, &payload)
            .await
            .map_err(|error| source.public_error(error))?;
        if key.expose() != check.expose() {
            return Err(Error::invalid(
                "the key source could not recover the data key it generated",
            ));
        }
        self.scoped(stack, stage, key, record(source, payload)?, true)
    }

    pub(crate) fn fingerprint(
        &self,
        value: &Value,
        location: Location<'_>,
        path: &[Value],
    ) -> Result<Seal> {
        let seal = Seal::of(&self.random_hex(16)?, value);
        match &self.keys {
            Some(keys) => keys.protect(&seal, location, path),
            None => Ok(seal),
        }
    }

    pub(crate) fn matches(
        &self,
        seal: &Seal,
        value: &Value,
        location: Location<'_>,
        path: &[Value],
    ) -> Result<bool> {
        match &self.keys {
            Some(keys) => Ok(keys.open(seal, location, path)?.matches(value)),
            None => Ok(seal.matches(value)),
        }
    }

    /// Once the provider chooses the physical generation (possibly a retired
    /// instance), preserve the salt but bind the digest to its final address.
    pub(crate) fn rebind(
        &self,
        inputs: Inputs<Seal>,
        from: &str,
        to: &str,
    ) -> Result<Inputs<Seal>> {
        let Some(keys) = self.keys.as_ref().filter(|_| from != to) else {
            return Ok(inputs);
        };
        Inputs::from_tree(at_paths(&inputs.to_tree(), None, &mut |seal, _, path| {
            let digest = keys.open(seal, Location::Inputs(from), path)?;
            keys.protect(&digest, Location::Inputs(to), path)
        })?)
    }

    /// A provider schema upgrade can rename a property. Only fingerprints
    /// authenticated in this generation's original props may move with it.
    pub(crate) fn rebind_props(
        &self,
        instance: &str,
        before: &Sealed,
        after: &mut Sealed,
    ) -> Result<()> {
        let Some(keys) = self.keys.as_ref().filter(|_| before != after) else {
            return Ok(());
        };
        let location = Location::Inputs(instance);
        let property = |path: &[Value]| {
            let mut full = vec![Value::from("props")];
            full.extend_from_slice(path);
            full
        };
        let mut original = BTreeMap::new();
        at_paths(before, None, &mut |seal, _, path| {
            let digest = keys.open(seal, location, &property(path))?;
            original.insert(seal.encoded().to_owned(), digest);
            Ok(())
        })?;
        *after = at_paths(after, None, &mut |seal, _, path| {
            let digest = original.get(seal.encoded()).ok_or_else(invalid)?;
            keys.protect(digest, location, &property(path))
        })?;
        Ok(())
    }

    fn transform(
        &self,
        seal: &Seal,
        target: Option<&Keys>,
        location: Location<'_>,
        path: &[Value],
    ) -> Result<Seal> {
        let digest = if self.installing || self.record.is_none() {
            if (self.source.is_some() && target.is_none()) || !seal.encoded().starts_with("v1:") {
                return Err(StateArchive::missing_key());
            }
            seal.clone()
        } else {
            if seal.encoded().starts_with("v1:") {
                return Err(StateArchive::older_writer());
            }
            self.keys
                .as_ref()
                .ok_or_else(invalid)?
                .open(seal, location, path)?
        };
        match target {
            Some(keys) => keys.protect(&digest, location, path),
            None => Ok(seal.clone()),
        }
    }

    /// Authenticate every record, including those outside a partial selection.
    /// On upgrade or rotation, project the entire replacement before writing.
    pub(crate) fn project(
        &self,
        stack: &str,
        stage: &str,
        rows: &mut BTreeMap<String, Row>,
        outputs: &mut Option<Sealed>,
        target: Option<&Runtime>,
    ) -> Result<()> {
        let keys = target.and_then(|t| t.keys.as_deref());
        for row in rows.values_mut() {
            let id = row.id().to_owned();
            row.reprotect(
                |instance, inputs| {
                    Inputs::from_tree(at_paths(&inputs.to_tree(), None, &mut |seal, _, path| {
                        self.transform(seal, keys, Location::Inputs(instance), path)
                    })?)
                },
                |generation| {
                    let identity = Identity {
                        stack,
                        stage,
                        id: &id,
                        instance: generation.instance(),
                        naming_id: generation.naming_id(),
                    };
                    if (self.installing || self.record.is_none())
                        && (target.is_none()
                            || generation.encrypted_attrs().and_then(|b| b.first()) != Some(&1))
                    {
                        return Err(StateArchive::missing_key());
                    }
                    let data = self.restore(identity, generation)?;
                    match target {
                        Some(runtime) => {
                            runtime.encrypt(identity, &data, true)?.ok_or_else(invalid)
                        }
                        None => Ok(generation.encrypted_attrs().unwrap().to_vec()),
                    }
                },
            )?;
        }
        if let Some(tree) = outputs {
            *tree = at_paths(tree, None, &mut |seal, _, path| {
                self.transform(seal, keys, Location::Outputs, path)
            })?;
        }
        Ok(())
    }

    async fn archive_runtime(&self, archive: &StateArchive) -> Result<Self> {
        match &archive.key {
            Some(key) => self.open(&archive.stack, &archive.stage, key, false).await,
            None => Ok(self.clone()),
        }
    }

    /// Authenticate a copied stage without touching it.
    pub async fn verify_archive(&self, archive: &StateArchive) -> Result<()> {
        archive.check(&archive.stack, &archive.stage)?;
        let runtime = self.archive_runtime(archive).await?;
        runtime.project(
            &archive.stack,
            &archive.stage,
            &mut archive.rows.clone(),
            &mut archive.outputs.clone(),
            None,
        )
    }

    /// Only this explicit, locked operation may consume legacy material.
    pub async fn protect(&self, writer: &dyn StateWriter, mut archive: StateArchive) -> Result<()> {
        archive.check(&archive.stack, &archive.stage)?;
        if archive.key.is_some() {
            return Err(Error::conflict("this stage is already protected"));
        }
        let (stack, stage) = (&archive.stack, &archive.stage);
        let new = self.generate(stack, stage).await?;
        self.project(
            stack,
            stage,
            &mut archive.rows,
            &mut archive.outputs,
            Some(&new),
        )?;
        archive.set_key(new.record.ok_or_else(invalid)?);
        self.verify_archive(&archive).await?;
        writer.replace_stage(&archive).await
    }

    /// The caller holds the lock from the snapshot through the single
    /// atomic commit. Check the destination can read the key before publishing.
    pub async fn rotate(
        &self,
        writer: &dyn StateWriter,
        mut archive: StateArchive,
        destination: Option<&dyn KeySource>,
    ) -> Result<()> {
        let old = self.archive_runtime(&archive).await?;
        let data = &old
            .keys
            .as_ref()
            .ok_or_else(StateArchive::missing_key)?
            .data;
        let (stack, stage) = (&archive.stack, &archive.stage);
        if let Some(source) = destination {
            old.project(stack, stage, &mut archive.rows, &mut archive.outputs, None)?;
            let payload = source
                .wrap(stack, stage, data)
                .await
                .map_err(|error| source.public_error(error))?;
            let check = source
                .unwrap(stack, stage, &payload)
                .await
                .map_err(|error| source.public_error(error))?;
            if data.expose() != check.expose() {
                return Err(invalid());
            }
            writer.put_key(&record(source, payload)?).await
        } else {
            let new = self.generate(stack, stage).await?;
            if new.keys.as_ref().ok_or_else(invalid)?.data.expose() == data.expose() {
                return Err(Error::invalid("the key source repeated the old data key"));
            }
            old.project(
                stack,
                stage,
                &mut archive.rows,
                &mut archive.outputs,
                Some(&new),
            )?;
            archive.key = new.record;
            self.verify_archive(&archive).await?;
            writer.replace_stage(&archive).await
        }
    }
}

impl Engine<'_> {
    pub(crate) fn scoped<'a>(&'a self, runtime: &'a Runtime) -> Engine<'a> {
        Engine {
            runtime,
            ..self.clone()
        }
    }

    /// Read-only inspection and drift repair must never mint an unused key.
    pub(crate) async fn existing_runtime(&self, stack: &str, stage: &str) -> Result<Runtime> {
        match self.state.wrapped_key(stack, stage).await? {
            Some(key) => self.runtime.open(stack, stage, &key, false).await,
            None => Ok(self.runtime.clone()),
        }
    }

    pub(crate) async fn stage_runtime(
        &self,
        stack: &str,
        stage: &str,
        reviewed: Option<&Option<WrappedKey>>,
    ) -> Result<Runtime> {
        let stored = self.state.wrapped_key(stack, stage).await?;
        if let Some(expected) = reviewed
            && ((stored.is_some() && &stored != expected)
                || (expected.is_none() && self.runtime.source.is_some()))
        {
            return Err(Error::conflict(
                "the stage key changed since planning. Plan again",
            ));
        }
        // Reject unprotected private state before invoking a new source, even
        // for a saved first deploy or a plan that waited outside the lock.
        if stored.is_none() && self.runtime.source.is_some() {
            let mut rows = Row::index(self.state.list(stack, stage).await?)?;
            self.runtime.project(
                stack,
                stage,
                &mut rows,
                &mut self.state.outputs(stack, stage).await?,
                None,
            )?;
        }
        let pending = reviewed.and_then(Option::as_ref);
        match stored.as_ref().or(pending) {
            Some(key) => self.runtime.open(stack, stage, key, stored.is_none()).await,
            None if self.runtime.source.is_some() => self.runtime.generate(stack, stage).await,
            None => Ok(self.runtime.clone()),
        }
    }
}
