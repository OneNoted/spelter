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
        "this stage needs {source}. Configure the original Stack::key_source, passphrase or Stack::state_key"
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
        let source = self.source().ok_or_else(|| missing(&envelope.source))?;
        if source.id() != envelope.source {
            return Err(Error::invalid(format!(
                "stage key was wrapped by {}, configured source is {}. Configure the original source before opening or rewrapping the stage",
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

    pub(crate) async fn generate(&self, stack: &str, stage: &str) -> Result<Self> {
        let source = self.source().ok_or_else(|| missing("a key source"))?;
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
        let digest = ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(value)?);
        self.keys
            .as_ref()
            .ok_or_else(StateArchive::missing_key)?
            .protect(digest.as_ref(), location, path)
    }

    #[cfg(test)]
    pub(crate) fn matches(
        &self,
        seal: &Seal,
        value: &Value,
        location: Location<'_>,
        path: &[Value],
    ) -> Result<bool> {
        let actual = self
            .keys
            .as_ref()
            .ok_or_else(invalid)?
            .open(seal, location, path)?;
        Ok(actual.as_slice()
            == ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(value)?).as_ref())
    }

    pub(crate) fn rebind(
        &self,
        id: &str,
        inputs: Inputs<Seal>,
        from: &str,
        to: &str,
    ) -> Result<Inputs<Seal>> {
        let Some(keys) = self.keys.as_ref().filter(|_| from != to) else {
            return Ok(inputs);
        };
        Inputs::from_tree(at_paths(&inputs.to_tree(), &mut |seal, path| {
            let digest = keys.open(seal, Location::Inputs(id, from), path)?;
            keys.protect(&digest, Location::Inputs(id, to), path)
        })?)
    }

    /// Authenticate at the old logical ID before committing a declared move.
    pub(crate) fn move_row(&self, row: &mut Row, to: &str) -> Result<()> {
        let Some(keys) = &self.keys else {
            return Ok(());
        };
        let from = row.id().to_owned();
        row.reprotect(
            |instance, inputs| {
                Inputs::from_tree(at_paths(&inputs.to_tree(), &mut |seal, path| {
                    let digest = keys.open(seal, Location::Inputs(&from, instance), path)?;
                    keys.protect(&digest, Location::Inputs(to, instance), path)
                })?)
            },
            |generation| {
                let old = Identity {
                    stack: &keys.stack,
                    stage: &keys.stage,
                    id: &from,
                    instance: generation.instance(),
                    naming_id: generation.naming_id(),
                };
                let data = self.restore(old, generation)?;
                self.encrypt(Identity { id: to, ..old }, &data, true)?
                    .ok_or_else(invalid)
            },
        )
    }

    /// A provider schema upgrade can rename a property. Only fingerprints
    /// authenticated in this generation's original props may move with it.
    pub(crate) fn rebind_props(
        &self,
        id: &str,
        instance: &str,
        before: &Sealed,
        after: &mut Sealed,
    ) -> Result<()> {
        let Some(keys) = self.keys.as_ref().filter(|_| before != after) else {
            return Ok(());
        };
        let location = Location::Inputs(id, instance);
        let property = |path: &[Value]| {
            let mut full = vec![Value::from("props")];
            full.extend_from_slice(path);
            full
        };
        let mut original = BTreeMap::new();
        at_paths(before, &mut |seal, path| {
            let digest = keys.open(seal, location, &property(path))?;
            original.insert(seal.encoded().to_owned(), digest);
            Ok(())
        })?;
        *after = at_paths(after, &mut |seal, path| {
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
        let digest = self
            .keys
            .as_ref()
            .filter(|_| !self.installing)
            .ok_or_else(StateArchive::missing_key)?
            .open(seal, location, path)?;
        match target {
            Some(keys) => keys.protect(&digest, location, path),
            None => Ok(seal.clone()),
        }
    }

    /// Authenticate every record, including those outside a partial selection.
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
                    Inputs::from_tree(at_paths(&inputs.to_tree(), &mut |seal, path| {
                        self.transform(seal, keys, Location::Inputs(&id, instance), path)
                            .map_err(|error| error.context(id.clone()))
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
                    if self.installing || self.record.is_none() {
                        return Err(StateArchive::missing_key().context(id.clone()));
                    }
                    let data = self
                        .restore(identity, generation)
                        .map_err(|error| error.context(id.clone()))?;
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
            *tree = at_paths(tree, &mut |seal, path| {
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

    pub async fn incompatible_cache(&self, archive: &StateArchive) -> Result<bool> {
        let Some(record) = &archive.key else {
            return Ok(!archive.is_empty());
        };
        let source = self.source().ok_or_else(|| missing(&record.source))?;
        if record.source != source.id() {
            return Ok(true);
        }
        let Ok(key) = source
            .unwrap(&archive.stack, &archive.stage, &record.payload)
            .await
        else {
            return Ok(true);
        };
        let runtime = self.scoped(&archive.stack, &archive.stage, key, record.clone(), false)?;
        runtime.project(
            &archive.stack,
            &archive.stage,
            &mut archive.rows.clone(),
            &mut archive.outputs.clone(),
            None,
        )?;
        Ok(false)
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

    pub async fn protect(&self, writer: &dyn StateWriter, archive: StateArchive) -> Result<()> {
        archive.check(&archive.stack, &archive.stage)?;
        if archive.key.is_some() {
            return Err(Error::conflict(
                "this stage is already protected. Use rewrap to change the source or rotate-key to change the data key",
            ));
        }
        self.verify_archive(&archive).await?;
        let new = self.generate(&archive.stack, &archive.stage).await?;
        writer.put_key(&new.record.ok_or_else(invalid)?).await
    }

    /// The caller holds the lock from the snapshot through the single
    /// atomic commit. Check the destination can read the key before publishing.
    pub async fn rotate(
        &self,
        writer: &dyn StateWriter,
        mut archive: StateArchive,
        destination: Option<&dyn KeySource>,
    ) -> Result<()> {
        archive.check(&archive.stack, &archive.stage)?;
        let old = self.archive_runtime(&archive).await?;
        let data = &old
            .keys
            .as_ref()
            .ok_or_else(|| Error::invalid("cannot rotate or rewrap a stage without a key record. Check the stage and recover its protected backup if the record was lost"))?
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

impl crate::Providers {
    pub fn generator(&self, row: &Row) -> bool {
        let config = row.current().provider();
        self.canonical(row.kind(), config)
            .ok()
            .flatten()
            .and_then(|kind| self.select(kind, config))
            .is_some_and(|provider| provider.generates_secrets())
    }

    pub fn refusals(&self, rows: &BTreeMap<String, Row>, stage: &str) -> BTreeMap<String, String> {
        let mut problems = StateArchive::refusals(rows, |row| self.generator(row));
        for (id, reason) in &mut problems {
            *reason = format!(
                "{id}: {reason}. Restore the complete stage from a trusted backup or run cargo spelter state delete {id} --stage {stage} to leave its objects unmanaged"
            );
        }
        problems
    }

    pub fn missing_generators(
        &self,
        document: &spelter_core::Document,
        rows: &BTreeMap<String, Row>,
    ) -> BTreeMap<String, String> {
        let mut problems = BTreeMap::new();
        for resource in &document.resources {
            if rows.contains_key(&resource.id)
                || !self
                    .select(&resource.kind, &resource.provider)
                    .is_some_and(|p| p.generates_secrets())
            {
                continue;
            }
            for id in std::iter::once(&resource.id).chain(&resource.former) {
                if rows.contains_key(id) {
                    continue;
                }
                for consumer in rows
                    .values()
                    .filter(|row| row.references().any(|name| name == id))
                {
                    let name = consumer.id();
                    let stage = &document.stage;
                    problems.insert(name.to_owned(), format!(
                        "{name} refers to missing generator {id}. Restore a trusted backup or run cargo spelter state delete {name} --stage {stage} for this consumer. After forgetting all affected consumers, run cargo spelter deploy --adopt --stage {stage} to take them back and send the new secret. Once the generator exists, a planned create may need to take back an existing object. Deploy asks before doing that. With --yes it stops there. Review the adoption and run the deploy once more"
                    ));
                }
            }
        }
        problems
    }
}

impl Engine<'_> {
    pub(crate) fn check_records(&self, rows: &BTreeMap<String, Row>, stage: &str) -> Result<()> {
        let problems = self.providers.refusals(rows, stage);
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::invalid(
                problems.into_values().collect::<Vec<_>>().join("\n"),
            ))
        }
    }

    pub(crate) fn check_missing_generators(
        &self,
        document: &spelter_core::Document,
        rows: &BTreeMap<String, Row>,
    ) -> Result<()> {
        let problems = self.providers.missing_generators(document, rows);
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::invalid(
                problems.into_values().collect::<Vec<_>>().join("\n"),
            ))
        }
    }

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
        if stored.is_none() && self.options.local_only {
            if !self.stored_rows(stack, stage).await?.is_empty()
                || self.state.outputs(stack, stage).await?.is_some()
            {
                return Err(Error::invalid(
                    "dev state has no scratch key record. Preserve the store and pass a fresh private store to App::deploy_dev",
                ));
            }
        } else if stored.is_none() && self.runtime.source.is_some() {
            let archive = StateArchive::read(self.state, stack, stage).await?;
            if !archive.is_empty() {
                self.runtime.verify_archive(&archive).await?;
                return Err(Error::invalid(format!(
                    "this stage has no key yet. Run cargo spelter state protect --stage {stage} to give it one. If it ever had a key, restore a complete protected backup instead"
                )));
            }
        }
        let pending = reviewed.and_then(Option::as_ref);
        match stored.as_ref().or(pending) {
            Some(key) if self.options.local_only => self
                .runtime
                .open(stack, stage, key, stored.is_none())
                .await
                .map_err(|_| {
                    Error::invalid("could not open this dev stage. App::deploy_dev uses a process-local key. Reuse the original process or pass a fresh private store. For reuse across processes use App::deploy_dev_cached")
                }),
            Some(key) => self.runtime.open(stack, stage, key, stored.is_none()).await,
            None if self.runtime.source.is_some() => self.runtime.generate(stack, stage).await,
            None => Ok(self.runtime.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use spelter_core::Tree;

    #[test]
    fn rotation_checks_the_format_before_opening_a_key() {
        use spelter_core::{MemoryState, StateStore};
        futures::executor::block_on(async {
            let runtime = Runtime::instant().state_key([7; 32]);
            let mut archive = StateArchive::empty("app", "prod");
            archive.key = runtime.generate("app", "prod").await.unwrap().record;
            let store = MemoryState::new();
            let writer = store.lock("app", "prod").await.unwrap();
            let err = runtime
                .rotate(&*writer, archive, Some(&crate::LocalKey::raw([5; 32])))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("older deployer"));
            assert!(store.wrapped_key("app", "prod").await.unwrap().is_none());
        });
    }

    #[test]
    fn a_retired_property_must_authenticate_before_a_provider_rename() -> Result<()> {
        use spelter_core::{
            Apply, BoxFuture, Data, Delete, Document, Observe, Observed, PlanRequest, Planned,
            Provider, Upgrade,
        };
        struct Rename;
        impl Provider for Rename {
            fn version(&self) -> u32 {
                1
            }
            fn upgrade(&self, mut record: Upgrade<'_>) -> Result<()> {
                record.rename("legacy_token", "token")
            }
            fn observe<'a>(&'a self, _: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
                unreachable!()
            }
            fn plan<'a>(&'a self, _: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
                unreachable!()
            }
            fn apply<'a>(&'a self, _: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
                unreachable!()
            }
            fn delete<'a>(&'a self, _: Delete<'a>) -> BoxFuture<'a, Result<()>> {
                unreachable!()
            }
        }
        let mut providers = crate::Providers::new();
        providers.insert("Test", None, Arc::new(Rename));
        let doc = Document::empty("app", "prod");
        let runtime = futures::executor::block_on(
            Runtime::instant()
                .state_key([3; 32])
                .generate("app", "prod"),
        )?;
        let location = Location::Inputs("Site", "retired");
        let value = json!("value");
        let migrate = |name| -> Result<_> {
            let seal = runtime.fingerprint(&value, location, &[json!("props"), json!(name)])?;
            let row = serde_json::from_value(json!({
                "id":"Site","type":"Test","status":"live","retain":false,
                "current":{"instance":"live","version":1,"attrs":{},"inputs":{"props":{}}},
                "retired":[{"instance":"retired","props":{"legacy_token":{"$sealed":seal.encoded()}}}]
            }))?;
            crate::rename::resolve(&doc, &Row::index(vec![row])?, &providers, &runtime)
        };
        assert!(migrate("wrong").is_err());
        let next = migrate("legacy_token")?.unwrap();
        let props = next.rows["Site"].retired()[0].props();
        let Tree::Leaf(seal) = props.get("token").unwrap() else {
            panic!()
        };
        assert!(runtime.matches(seal, &value, location, &[json!("props"), json!("token")])?);
        Ok(())
    }

    #[test]
    fn moves_and_schema_upgrades_require_the_original_authenticated_path() -> Result<()> {
        let runtime = futures::executor::block_on(
            Runtime::instant()
                .state_key([7; 32])
                .generate("app", "prod"),
        )?;
        let loc = Location::Inputs("Old", "a");
        let seal =
            runtime.fingerprint(&json!("private"), loc, &[json!("props"), json!("token")])?;
        let props = |name: &str| {
            Tree::Map(BTreeMap::from([(
                name.to_owned(),
                Tree::Leaf(seal.clone()),
            )]))
        };
        let mut next = props("new");
        assert!(
            runtime
                .rebind_props("Old", "a", &props("wrong"), &mut next)
                .is_err()
        );
        assert!(
            runtime
                .rebind_props("Other", "a", &props("token"), &mut next)
                .is_err()
        );
        runtime.rebind_props("Old", "a", &props("token"), &mut next)?;
        let Tree::Leaf(after) = next.get("new").unwrap() else {
            panic!()
        };
        assert!(runtime.matches(
            after,
            &json!("private"),
            loc,
            &[json!("props"), json!("new")]
        )?);
        for to in ["New", "Scope/New"] {
            let mut row: Row = serde_json::from_value(json!({
                "id":"Old","type":"Test","status":"live","retain":false,
                "current":{"instance":"a","attrs":{},"inputs":{"props":props("wrong")}}
            }))?;
            assert!(runtime.move_row(&mut row, to).is_err());
        }
        Ok(())
    }
}
