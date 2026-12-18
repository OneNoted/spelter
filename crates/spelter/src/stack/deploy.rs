//! Planning, deploying and destroying a stack.
//!
//! This is the deploying half of an [`App`]. A program built to run as a
//! function does not have it.

use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use serde::de::DeserializeOwned;
use serde_json::Value as Json;
use spelter_core::{Data, Document, Error, LocalState, Result, ResultExt, Row, Sealed, StateStore};
use spelter_engine::{Action, ApproveAll, Approver, Engine, Plan, Reporter, Runtime, Silent};

use super::{App, Options, Provide};
use crate::collect::Collected;
use crate::scope::{Phase, Scope};

/// What an app needs to deploy, besides its program.
pub(super) struct Deploy {
    provide: Vec<Provide>,
    state: Arc<dyn StateStore>,
    runtime: LazyCell<Runtime, Box<dyn FnOnce() -> Runtime>>,
    next: Option<Arc<dyn crate::KeySource>>,
}

impl Deploy {
    pub(super) fn new(
        provide: Vec<Provide>,
        state: Option<Arc<dyn StateStore>>,
        key: Option<super::Protection>,
        next: Option<Arc<dyn crate::KeySource>>,
    ) -> Self {
        let configure = move || {
            let mut runtime = runtime();
            if let Some(key) = key {
                runtime = match key {
                    super::Protection::Raw(key) => runtime.state_key(key.into_exposed()),
                    super::Protection::Source(source) => runtime.key_source_with(source),
                };
            }
            runtime
        };
        Deploy {
            next,
            provide,
            state: state.unwrap_or_else(|| Arc::new(LocalState::from_env())),
            runtime: LazyCell::new(Box::new(configure)),
        }
    }
}

fn runtime() -> Runtime {
    Runtime::new(|duration| Box::pin(tokio::time::sleep(duration)))
}

fn scratch_key() -> Result<[u8; 32]> {
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| Error::msg("dev state needs OS randomness"))?;
    Ok(key)
}

fn scratch_runtime() -> Result<&'static Runtime> {
    static LOCAL: OnceLock<Runtime> = OnceLock::new();
    if let Some(runtime) = LOCAL.get() {
        return Ok(runtime);
    }
    let key = scratch_key()?;
    Ok(LOCAL.get_or_init(|| runtime().state_key(key)))
}

fn cached_runtime(directory: &Path) -> Result<Runtime> {
    let path = directory.join("dev.key");
    let missing = !path.try_exists()?;
    if missing || std::fs::metadata(&path)?.len() != 32 {
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&scratch_key()?)?;
        if !missing {
            file.persist(&path).map_err(|error| error.error)?;
        } else if let Err(error) = file.persist_noclobber(&path)
            && error.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.error.into());
        }
    }
    let key = std::fs::read(path)?
        .try_into()
        .map_err(|_| Error::invalid("damaged dev key. Recreate the local dev cache"))?;
    Ok(runtime().state_key(key))
}

fn dev_engine<'a>(
    collected: &'a Collected,
    state: &'a dyn StateStore,
    runtime: &'a Runtime,
) -> Engine<'a> {
    Engine {
        providers: &collected.providers,
        state,
        program: &collected.kept,
        reporter: &Silent,
        runtime,
        options: spelter_engine::Options {
            local_only: true,
            advise: crate::advice::rust,
            ..Default::default()
        },
    }
}

/// What a deploy or destroy did.
#[derive(Clone, Debug)]
pub struct Deployment {
    /// The stage that was deployed.
    pub stage: String,
    /// The outputs the program returned, resolved. Secrets do not print.
    pub outputs: Data,
    /// The attributes of every declared resource, by ID.
    pub resources: BTreeMap<String, Json>,
    resource_types: BTreeMap<String, String>,
    /// What was done to each resource, in the order it finished.
    pub changes: Vec<(String, Action)>,
}

impl Deployment {
    /// One stack output. Ask for a `Secret<T>` to read an output that is
    /// one.
    pub fn output<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let value = self
            .outputs
            .get(name)
            .ok_or_else(|| Error::msg(format!("the stack has no output named {name:?}")))?;
        value
            .clone()
            .into_typed()
            .with_context(|| format!("reading the stack output {name:?}"))
    }

    /// Look up the attributes of one resource by ID, checking its declared type first.
    pub fn resource<R: crate::Resource>(&self, id: &str) -> Result<R::Attrs> {
        let kind = self.resource_types.get(id).ok_or_else(|| {
            Error::invalid(format!("no resource named {id:?} in this deployment"))
        })?;
        if kind != R::TYPE {
            return Err(Error::invalid(format!(
                "{id} is {kind}, expected {}",
                R::TYPE
            )));
        }
        let value = self
            .resources
            .get(id)
            .ok_or_else(|| Error::msg(format!("missing deployed attributes for {id}")))?;
        serde_json::from_value(value.clone())
            .with_context(|| format!("reading deployed attributes for {id}"))
    }

    /// Read all instances of a resource type from this deployment, by logical ID.
    pub fn resources_of<R: crate::Resource>(&self) -> Result<BTreeMap<&str, R::Attrs>> {
        self.resource_types
            .iter()
            .filter(|(_, kind)| kind.as_str() == R::TYPE)
            .map(|(id, _)| Ok((id.as_str(), self.resource::<R>(id)?)))
            .collect()
    }

    /// What was done to one resource. `None` if it was not touched.
    pub fn action(&self, id: &str) -> Option<Action> {
        self.changes
            .iter()
            .find(|(name, _)| name == id)
            .map(|(_, action)| *action)
    }
}

impl From<spelter_engine::Deployment> for Deployment {
    fn from(deployment: spelter_engine::Deployment) -> Self {
        Deployment {
            stage: deployment.stage,
            outputs: deployment.outputs,
            resources: deployment.resources,
            resource_types: deployment.resource_types,
            changes: deployment.changes,
        }
    }
}

impl App {
    pub(crate) fn use_backend(&mut self, store: Arc<dyn StateStore>) -> Arc<dyn StateStore> {
        std::mem::replace(&mut self.deploy.state, store)
    }

    pub(crate) async fn unlock_state(&self, options: &Options, owner: &str) -> Result<()> {
        let stage = self.stage(options)?;
        self.deploy.state.unlock(&self.name, &stage, owner).await
    }

    /// Run a dev session with private state and a provider connected to its
    /// local service. Reject explicit remote resources before any provider writes.
    pub async fn deploy_dev<P: crate::Manages>(
        &self,
        stage: &str,
        provider: P,
        state: &dyn StateStore,
    ) -> Result<Deployment> {
        self.deploy_dev_with(stage, provider, state, scratch_runtime()?)
            .await
    }

    pub async fn deploy_dev_cached<P: crate::Manages>(
        &self,
        stage: &str,
        provider: P,
        directory: &Path,
    ) -> Result<Deployment> {
        self.deploy_dev_cached_in(stage, provider, directory, directory)
            .await
    }

    pub async fn deploy_dev_cached_in<P: crate::Manages>(
        &self,
        stage: &str,
        provider: P,
        directory: &Path,
        keys: &Path,
    ) -> Result<Deployment> {
        let root = directory.join("state");
        let state = LocalState::new(&root);
        let runtime = cached_runtime(keys)
            .with_context(|| format!("opening the dev key in {}", keys.display()))?;
        let path = root.join(&self.name).join(stage);
        let discarded = state
            .prepare_scratch(&self.name, stage, async |archive| {
                let remote = archive.rows.values().any(|row| {
                    row.kind() != spelter_core::ACTION
                        && (!row.current().provider().local
                            || row.retired().iter().any(|old| !old.provider().local))
                });
                if remote {
                    return Err(Error::conflict(
                        "dev state names remote resources. Deleting it leaves those objects unmanaged",
                    ));
                }
                runtime.verify_archive(archive).await
            })
            .await
            .with_context(|| format!("checking dev cache {}", path.display()))?;
        if discarded {
            eprintln!(
                "Discarded incompatible dev cache at {}. Rebuilding local state.",
                path.display()
            );
        }
        self.deploy_dev_with(stage, provider, &state, &runtime)
            .await
    }

    async fn deploy_dev_with<P: crate::Manages>(
        &self,
        stage: &str,
        provider: P,
        state: &dyn StateStore,
        runtime: &Runtime,
    ) -> Result<Deployment> {
        let stage = self.stage(&Options::stage(stage))?;
        // A dev service owns the provider and its isolated state. Do not
        // instantiate application providers, even a configured local client
        // that might be pointing at a different emulator.
        let scope = Scope::new(&self.name, &stage, Phase::Dev, true);
        scope.provide_local(provider);
        let outputs = (self.program)(scope.clone()).await?;
        let collected = scope.collect(outputs.0)?;
        dev_engine(&collected, state, runtime)
            .deploy(&collected.document, &ApproveAll)
            .await
            .map(Into::into)
    }

    /// Rebuild an isolated development declaration in a fresh process. The
    /// resulting document can be handed to the running session without its
    /// credentials, state or any executable callbacks crossing the boundary.
    pub async fn dev_document(&self, stage: &str) -> Result<Document> {
        let stage = self.stage(&Options::stage(stage))?;
        let scope = Scope::new(&self.name, &stage, Phase::Dev, true);
        let outputs = (self.program)(scope.clone()).await?;
        let mut collected = scope.collect(outputs.0)?;
        collected.materialize().await?;
        let document = collected.document;
        document.check_isolated()?;
        Ok(document)
    }

    /// Deploy a fresh, closed dev declaration against the parent's isolated
    /// provider only. Never run the stack program or a callback from it.
    pub async fn deploy_dev_document<P: crate::Manages>(
        &self,
        stage: &str,
        document: Document,
        provider: P,
        state: &dyn StateStore,
    ) -> Result<Deployment> {
        document.check_isolated()?;
        if document.stack != self.name || document.stage != stage {
            return Err(Error::invalid(
                "the development stack or stage changed. Restart the session",
            ));
        }
        let scope = Scope::new(&self.name, stage, Phase::Dev, true);
        scope.provide_local(provider);
        let mut collected = scope.collect(Vec::new())?;
        collected.document = document;
        dev_engine(&collected, state, scratch_runtime()?)
            .deploy(&collected.document, &ApproveAll)
            .await
            .map(Into::into)
    }

    /// Destroy resources recorded in a dev session's isolated state store,
    /// used when a dev session reuses a long-lived local cluster.
    pub async fn destroy_dev_document<P: crate::Manages>(
        &self,
        stage: &str,
        provider: P,
        state: &dyn StateStore,
    ) -> Result<Deployment> {
        let scope = Scope::new(&self.name, stage, Phase::Dev, true);
        scope.provide_local(provider);
        let collected = scope.collect(Vec::new())?;
        dev_engine(&collected, state, scratch_runtime()?)
            .destroy(&self.name, stage, &ApproveAll)
            .await
            .map(Into::into)
    }

    /// List public attributes by linked resource type without evaluating
    /// the program. Provider configuration on the stack takes precedence.
    pub async fn list_kind(&self, kind: &str, options: &Options) -> Result<Vec<Json>> {
        self.list_config(kind, None, options).await
    }

    /// Enumerate a named configuration without selecting a default client.
    pub async fn list_config(
        &self,
        kind: &str,
        name: Option<&str>,
        options: &Options,
    ) -> Result<Vec<Json>> {
        let scope = self.configured_scope(&self.stage(options)?, options, Phase::Plan);
        if name.is_none() {
            scope.ensure_kind(kind, options.local)?;
        }
        let config = crate::ProviderConfig {
            local: options.local,
            name: name.map(String::from),
        };
        scope
            .collect(Vec::new())?
            .providers
            .list_config(kind, &config)
            .await
    }

    fn configured_scope(&self, stage: &str, options: &Options, phase: Phase) -> Scope {
        let scope = Scope::new(&self.name, stage, phase, options.local);
        for provide in &self.deploy.provide {
            provide(&scope);
        }
        scope
    }

    async fn scope(&self, stage: &str, options: &Options) -> Result<Scope> {
        let scope = self.configured_scope(stage, options, Phase::Plan);
        let rows = self.deploy.state.list(&self.name, stage).await?;
        scope.recover_providers(&rows)?;
        Ok(scope)
    }

    pub(super) async fn collect(&self, stage: &str, options: &Options) -> Result<Collected> {
        if options.filtered() {
            return self.declaration(options).await;
        }
        let scope = self.scope(stage, options).await?;
        let outputs = (self.program)(scope.clone()).await?;
        scope.collect(outputs.0)
    }

    pub(super) fn engine<'a>(
        &'a self,
        collected: &'a Collected,
        options: &Options,
        reporter: &'a dyn Reporter,
    ) -> Engine<'a> {
        Engine {
            providers: &collected.providers,
            state: &*self.deploy.state,
            program: &collected.kept,
            reporter,
            runtime: &self.deploy.runtime,
            options: spelter_engine::Options {
                selection: collected.selection.clone(),
                adopt: options.adopt,
                force: options.force,
                advise: crate::advice::rust,
                ..spelter_engine::Options::default()
            },
        }
    }

    async fn declaration(&self, options: &Options) -> Result<Collected> {
        let stage = self.stage(options)?;
        let scope = self.configured_scope(&stage, options, Phase::Plan);
        let outputs = (self.program)(scope.clone()).await?;
        let mut collected = scope.collect(outputs.0)?;
        collected.select(options)?;
        Ok(collected)
    }

    /// The stack document: what the program declares, as data.
    pub async fn document(&self, options: &Options) -> Result<Document> {
        options.require_full("exporting a declaration")?;
        Ok(self.declaration(options).await?.document)
    }

    /// Finish author-side builds and emit a portable document. Consumers
    /// must still validate allowed kinds, destinations and operations before
    /// granting it access to a state backend or credentials.
    pub async fn closed_document(&self, options: &Options) -> Result<Document> {
        options.require_full("exporting a closed declaration")?;
        let mut declaration = self.declaration(options).await?;
        declaration.materialize().await?;
        declaration.document.check_closed()?;
        Ok(declaration.document)
    }

    /// Source locations, dependencies, artifacts and requested access. Does
    /// not contact a state backend or run any provider lifecycle methods.
    pub async fn graph(&self, options: &Options) -> Result<crate::Graph> {
        let collected = self.declaration(options).await?;
        crate::Graph::declared(
            &collected.document,
            &collected.providers,
            &collected.sources,
        )
    }

    /// What a deploy would change.
    pub async fn plan(&self, options: &Options) -> Result<Plan> {
        let stage = self.stage(options)?;
        let collected = self.collect(&stage, options).await?;
        self.engine(&collected, options, &Silent)
            .plan(&collected.document)
            .await
    }

    async fn closed(&self, document: Document, options: &Options) -> Result<Collected> {
        document.check_closed()?;
        if document.stack != self.name
            || options.stage.as_ref().is_some_and(|s| s != &document.stage)
        {
            return Err(Error::invalid(
                "the saved stack or stage does not match this invocation",
            ));
        }
        let scope = self.scope(&document.stage, options).await?;
        for resource in &document.resources {
            if resource.provider.name.is_none() {
                scope.ensure_kind(&resource.kind, resource.provider.local)?;
            }
        }
        let mut collected = scope.collect(Vec::new())?;
        collected.document = document;
        Ok(collected)
    }

    /// Build a closed approval with fully resolved effects. No action
    /// callbacks or held secret values can cross this boundary.
    pub async fn save_plan(&self, options: &Options) -> Result<(Plan, crate::SavedPlan)> {
        let mut declaration = self.declaration(options).await?;
        declaration.materialize().await?;
        let mut collected = self.closed(declaration.document, options).await?;
        collected.selection = declaration.selection;
        // Use the author's named sources when reviewing, then require the
        // applying host to provide the same value independently by name.
        collected.kept = declaration.kept;
        let engine = self.engine(&collected, options, &Silent);
        engine
            .save_with_sources(&collected.document, declaration.sources)
            .await
    }

    /// Review a closed declaration without evaluating the stack program.
    /// Each named credential must be registered with [`Stack::provide_secret`](crate::Stack::provide_secret).
    /// Restrict allowed resources and destinations before reviewing external input.
    pub async fn review_document(
        &self,
        document: Document,
        options: &Options,
    ) -> Result<(Plan, crate::SavedPlan)> {
        let mut collected = self.closed(document, options).await?;
        collected.select(options)?;
        collected.require_registered_sources()?;
        let engine = self.engine(&collected, options, &Silent);
        engine.save(&collected.document).await
    }

    /// Apply a saved approval under its stage lock. The authoring program is
    /// not re-entered. The digest must come from the trusted review.
    pub async fn apply_saved(
        &self,
        saved: &crate::SavedPlan,
        expected: &str,
        proof: bool,
    ) -> Result<(Deployment, crate::Receipt)> {
        saved.expect(expected)?;
        let document = saved.document()?;
        let options = Options::stage(&document.stage);
        let collected = self.closed(document, &options).await?;
        let engine = self.engine(&collected, &options, &Silent);
        let (deployment, receipt) = engine.apply_saved(saved, expected, proof).await?;
        Ok((deployment.into(), receipt))
    }

    /// Make the cloud match the program, without asking.
    pub async fn deploy(&self, options: &Options) -> Result<Deployment> {
        self.deploy_with(options, &Silent, &ApproveAll).await
    }

    /// [`App::deploy`], reporting progress as it goes and asking
    /// `approver` before anything is changed.
    pub async fn deploy_with(
        &self,
        options: &Options,
        reporter: &dyn Reporter,
        approver: &dyn Approver,
    ) -> Result<Deployment> {
        let stage = self.stage(options)?;
        let collected = self.collect(&stage, options).await?;
        self.engine(&collected, options, reporter)
            .deploy(&collected.document, approver)
            .await
            .map(Into::into)
    }

    /// What a destroy would delete.
    pub async fn plan_destroy(&self, options: &Options) -> Result<Plan> {
        options.require_full("destroy")?;
        let stage = self.stage(options)?;
        let collected = self.collect(&stage, options).await?;
        let mut engine = self.engine(&collected, options, &Silent);
        engine.options.destroying = true;
        engine.plan(&Document::empty(&self.name, &stage)).await
    }

    /// Review a destroy of the stage and save it for a later apply.
    pub async fn review_destroy(&self, options: &Options) -> Result<(Plan, crate::SavedPlan)> {
        options.require_full("destroy")?;
        let stage = self.stage(options)?;
        let collected = self
            .closed(Document::empty(&self.name, &stage), options)
            .await?;
        let mut engine = self.engine(&collected, options, &Silent);
        engine.options.destroying = true;
        engine.save(&collected.document).await
    }

    /// Delete every resource of the stage, dependents first. Resources
    /// marked `retain` are forgotten and left in the cloud.
    pub async fn destroy(&self, options: &Options) -> Result<Deployment> {
        self.destroy_with(options, &Silent, &ApproveAll).await
    }

    /// [`App::destroy`], reporting progress as it goes and asking
    /// `approver` before anything is deleted.
    pub async fn destroy_with(
        &self,
        options: &Options,
        reporter: &dyn Reporter,
        approver: &dyn Approver,
    ) -> Result<Deployment> {
        options.require_full("destroy")?;
        let stage = self.stage(options)?;
        // The program is run for its providers: they are what knows how to
        // delete what state records.
        let collected = self.collect(&stage, options).await?;
        self.engine(&collected, options, reporter)
            .destroy(&self.name, &stage, approver)
            .await
            .map(Into::into)
    }

    /// List the objects visible in this provider's account and region.
    /// Includes objects outside this stack. Takes no ownership.
    pub async fn list<R: crate::Resource>(
        &self,
        options: &Options,
    ) -> Result<Vec<crate::PublicAttrs<R>>> {
        let stage = self.stage(options)?;
        let scope = self.configured_scope(&stage, options, Phase::Plan);
        scope.ensure_provider::<R>();
        let providers = scope.collect(Vec::new())?.providers;
        providers
            .list(R::TYPE, options.local)
            .await?
            .into_iter()
            .map(|v| serde_json::from_value(v).map_err(Into::into))
            .collect()
    }

    /// Compare live objects to recorded attributes without running the stack program.
    pub async fn drift(&self, options: &Options) -> Result<crate::DriftReport> {
        options.require_full("drift")?;
        let stage = self.stage(options)?;
        let collected = self.scope(&stage, options).await?.collect(Vec::new())?;
        self.engine(&collected, options, &Silent)
            .drift(&self.name, &stage)
            .await
    }

    /// Restore the last deployed inputs, keeping the recorded stack outputs.
    pub async fn repair(&self, options: &Options) -> Result<crate::DriftReport> {
        options.require_full("repair")?;
        let stage = self.stage(options)?;
        let collected = self.scope(&stage, options).await?.collect(Vec::new())?;
        self.engine(&collected, options, &Silent)
            .repair(&self.name, &stage)
            .await
    }

    async fn snapshot(&self, store: &dyn StateStore, stage: &str) -> Result<crate::StateArchive> {
        crate::StateArchive::read(store, &self.name, stage).await
    }

    async fn inspect_state(
        &self,
        options: &Options,
        archive: &crate::StateArchive,
    ) -> (spelter_engine::Providers, BTreeMap<String, String>) {
        let scope = self.configured_scope(&archive.stage, options, Phase::Plan);
        let rows: Vec<_> = archive.rows.values().cloned().collect();
        if let Err(error) = scope.recover_providers(&rows) {
            eprintln!("Could not check every provider. {error}");
        }
        let providers = scope
            .collect(Vec::new())
            .map(|c| c.providers)
            .unwrap_or_default();
        let mut problems = providers.refusals(&archive.rows, &archive.stage);
        if archive.key.is_some()
            && rows
                .iter()
                .any(|row| row.references().any(|id| !archive.rows.contains_key(id)))
        {
            match self.declaration(&Options::stage(&archive.stage)).await {
                Ok(collected) => problems.extend(
                    collected
                        .providers
                        .missing_generators(&collected.document, &archive.rows),
                ),
                Err(error) => {
                    eprintln!("Could not check missing generators against the declaration. {error}")
                }
            }
        }
        for reason in problems.values() {
            eprintln!("Refused row {reason}");
        }
        (providers, problems)
    }

    pub async fn state_protection(&self, options: &Options) -> Result<Option<(String, u64)>> {
        let stage = self.stage(options)?;
        let archive = self.snapshot(self.deploy.state.as_ref(), &stage).await?;
        if archive.key.is_none() || self.deploy.runtime.has_source() {
            self.deploy.runtime.verify_archive(&archive).await?;
        }
        self.inspect_state(options, &archive).await;
        Ok(archive.key.map(|k| (k.source, k.wrapped_at)))
    }

    pub async fn state_digest(&self, options: &Options) -> Result<String> {
        options.require_full("state digest")?;
        let stage = self.stage(options)?;
        let state = self.deploy.state.as_ref();
        state
            .lock(&self.name, &stage)
            .await?
            .run(async |_| self.snapshot(state, &stage).await?.digest())
            .await
    }

    /// Bring a trusted, existing stage under its first wrapping source.
    pub async fn protect_state(&self, options: &Options, digest: &str) -> Result<()> {
        options.require_full("state protect")?;
        if options.stage.is_none() {
            return Err(Error::invalid("state protect requires an explicit --stage"));
        }
        let stage = self.stage(options)?;
        let state = self.deploy.state.as_ref();
        state
            .lock(&self.name, &stage)
            .await?
            .run(async |writer| {
                let archive = self.snapshot(state, &stage).await?;
                self.deploy.runtime.protect(writer, archive, digest).await
            })
            .await
    }

    async fn rotate(
        &self,
        options: &Options,
        destination: Option<&dyn crate::KeySource>,
    ) -> Result<()> {
        let stage = self.stage(options)?;
        let state = self.deploy.state.as_ref();
        let lock = state.lock(&self.name, &stage).await?;
        lock.run(async |writer| {
            let archive = self.snapshot(state, &stage).await?;
            self.deploy
                .runtime
                .rotate(writer, archive, destination)
                .await
        })
        .await
    }

    /// Rewrap the existing stage key. The next deploy needs the new source.
    pub async fn rewrap_state(
        &self,
        options: &Options,
        destination: &dyn crate::KeySource,
    ) -> Result<()> {
        self.rotate(options, Some(destination)).await
    }

    /// Replace the data key and re-encrypt the entire stage under the same source.
    pub async fn rotate_state_key(&self, options: &Options) -> Result<()> {
        self.rotate(options, None).await
    }

    pub(crate) async fn rewrap_configured(
        &self,
        options: &Options,
        variable: Option<String>,
    ) -> Result<()> {
        if let Some(name) = variable {
            let next = crate::LocalKey::passphrase(move || {
                crate::lookup_secret(&name).map(crate::Secret::into_exposed)
            });
            self.rewrap_state(options, &next).await
        } else {
            let next = self.deploy.next.as_deref().ok_or_else(|| {
                Error::invalid("configure Stack::next_key_source or specify --passphrase-env NAME")
            })?;
            self.rewrap_state(options, next).await
        }
    }

    pub async fn export_state(&self, options: &Options) -> Result<crate::StateArchive> {
        let stage = self.stage(options)?;
        let state = &self.deploy.state;
        let lock = state.lock(&self.name, &stage).await?;
        lock.run(async |_| {
            let archive = self.snapshot(state.as_ref(), &stage).await?;
            self.deploy.runtime.verify_archive(&archive).await?;
            self.inspect_state(options, &archive).await;
            Ok(archive)
        })
        .await
    }

    async fn install(
        &self,
        writer: &dyn spelter_core::StateWriter,
        store: &dyn StateStore,
        archive: &crate::StateArchive,
    ) -> Result<()> {
        self.deploy.runtime.verify_archive(archive).await?;
        let current = self.snapshot(store, &archive.stage).await?;
        if &current == archive {
            return Ok(());
        }
        if !current.is_empty() {
            return Err(Error::conflict("the destination stage already has state"));
        }
        writer.restore(archive).await?;
        if &self.snapshot(store, &archive.stage).await? != archive {
            return Err(Error::conflict(
                "the restored stage does not match the source",
            ));
        }
        Ok(())
    }

    /// Import a trusted snapshot into an empty stage. Never replace different state.
    pub async fn import_state(
        &self,
        options: &Options,
        archive: &crate::StateArchive,
    ) -> Result<()> {
        let stage = self.stage(options)?;
        archive.check(&self.name, &stage)?;
        let state = &self.deploy.state;
        let lock = state.lock(&self.name, &stage).await?;
        lock.run(async |writer| self.install(writer, state.as_ref(), archive).await)
            .await
    }

    /// Transfer the selected stage to another store without running any providers.
    /// Both stages are locked. If interrupted after copying, repeat the same
    /// transfer before resuming deployments. A different destination is refused.
    pub async fn migrate_state(
        &self,
        options: &Options,
        destination: &dyn StateStore,
    ) -> Result<()> {
        let stage = self.stage(options)?;
        let source = self.deploy.state.as_ref();
        let held = source.lock(&self.name, &stage).await?;
        held.run(async |source_writer| {
            let target = destination.lock(&self.name, &stage).await?;
            target.run(async |destination_writer| {
                let archive = self.snapshot(source, &stage).await?;
                if archive.is_empty() {
                    return Ok(());
                }
                archive.check(&self.name, &stage)?;
                let clear = source_writer.prepare_clear()?;
                self.install(destination_writer, destination, &archive).await?;
                clear.await.context("the destination was verified but the source could not be cleared. Retry the migration before deploying")
            }).await
        }).await
    }

    pub async fn forget_state(&self, options: &Options, id: &str) -> Result<()> {
        self.confirm_forget(options, id, |_| true).await.map(drop)
    }

    pub(crate) async fn confirm_forget(
        &self,
        options: &Options,
        id: &str,
        confirm: impl FnOnce(&str) -> bool,
    ) -> Result<bool> {
        if let Some(reason) = spelter_core::invalid_id(id) {
            return Err(Error::invalid(reason));
        }
        let stage = self.stage(options)?;
        let state = &self.deploy.state;
        let lock = state.lock(&self.name, &stage).await?;
        lock.run(async |writer| {
            let archive = self.snapshot(state.as_ref(), &stage).await?;
            self.deploy.runtime.verify_archive(&archive).await?;
            let (providers, refused) = self.inspect_state(options, &archive).await;
            let Some(row) = archive.rows.get(id) else {
                return Ok(true);
            };
            let question =
                archive.forget_question(id, refused.contains_key(id), providers.generator(row))?;
            if !confirm(&question) {
                return Ok(false);
            }
            writer.remove(id).await?;
            Ok(true)
        })
        .await
    }

    pub async fn resources(&self, options: &Options) -> Result<Vec<Row>> {
        let stage = self.stage(options)?;
        let archive = self.snapshot(self.deploy.state.as_ref(), &stage).await?;
        self.deploy.runtime.verify_archive(&archive).await?;
        self.inspect_state(options, &archive).await;
        let mut rows: Vec<_> = archive.rows.into_values().collect();
        if options.filtered() {
            let ids = spelter_engine::Selection::matching_with(
                rows.iter().map(|r| r.id()),
                &options.include,
                &options.exclude,
                crate::advice::rust,
            )?;
            rows.retain(|r| ids.contains(r.id()));
        }
        Ok(rows)
    }

    /// Fetch or tail logs of deployed resources without evaluating the program.
    /// Resource filters match recorded IDs directly. Application messages may
    /// contain sensitive data. They are never persisted by Spelter.
    pub async fn logs(
        &self,
        options: &Options,
        query: crate::LogQuery,
    ) -> Result<futures::stream::BoxStream<'static, Result<crate::LogEntry>>> {
        let stage = self.stage(options)?;
        let rows = self.resources(options).await?;
        let scope = self.configured_scope(&stage, options, Phase::Plan);
        scope.recover_providers(&rows)?;
        let providers = scope.collect(Vec::new())?.providers;
        providers.logs(&self.name, &stage, rows, query).await
    }

    /// The outputs recorded by the last deploy of a stage. Secret outputs
    /// are sealed: the record holds a fingerprint, not the value.
    pub async fn outputs(&self, options: &Options) -> Result<Option<Sealed>> {
        let stage = self.stage(options)?;
        let archive = self.snapshot(self.deploy.state.as_ref(), &stage).await?;
        self.deploy.runtime.verify_archive(&archive).await?;
        Ok(archive.outputs)
    }

    /// The stages of this stack that have state.
    pub async fn stages(&self) -> Result<Vec<String>> {
        self.deploy.state.stages(&self.name).await
    }
}
