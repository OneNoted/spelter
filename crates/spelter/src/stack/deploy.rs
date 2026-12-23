use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use futures::future::LocalBoxFuture;
use serde::de::DeserializeOwned;
use serde_json::Value as Json;
use spelter_core::{Data, Document, Error, LocalState, Result, ResultExt, Row, Sealed, StateStore};
use spelter_engine::{
    Action, ApproveAll, ApprovePlanned, Approver, Engine, Plan, Reporter, Runtime, Silent,
};

use super::{App, Options, Provide};
use crate::collect::Collected;
use crate::scope::{Phase, Scope};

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
    Ok(LOCAL.get_or_init(|| {
        let mut runtime = runtime().state_key(key);
        runtime.state_context = Some("App::deploy_dev uses a process-local key. Reuse the original process or pass a fresh private store. For reuse across processes use App::deploy_dev_cached".into());
        runtime
    }))
}

fn cached_runtime(directory: &Path) -> Result<Runtime> {
    let path = directory.join("dev.key");
    if !path.try_exists()? {
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&scratch_key()?)?;
        if let Err(error) = file.persist_noclobber(&path)
            && error.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.error.into());
        }
    }
    let key = std::fs::read(path)?
        .try_into()
        .map_err(|_| Error::invalid("damaged dev.key. Restore it from backup or, if all its caches only ran local tools, remove it with those caches"))?;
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
    pub stage: String,
    /// Resolved. Secrets do not print.
    pub outputs: Data,
    /// By ID.
    pub resources: BTreeMap<String, Json>,
    resource_types: BTreeMap<String, String>,
    /// In the order each finished.
    pub changes: Vec<(String, Action)>,
}

impl Deployment {
    /// Ask for a `Secret<T>` to read a secret output.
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

    /// Checks the declared type first.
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

    /// By logical ID.
    pub fn resources_of<R: crate::Resource>(&self) -> Result<BTreeMap<&str, R::Attrs>> {
        self.resource_types
            .iter()
            .filter(|(_, kind)| kind.as_str() == R::TYPE)
            .map(|(id, _)| Ok((id.as_str(), self.resource::<R>(id)?)))
            .collect()
    }

    /// `None` if it was not touched.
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
    /// local service. Explicit remote resources are refused before any write.
    pub fn deploy_dev<'a, P: crate::Manages>(
        &'a self,
        stage: &'a str,
        provider: P,
        state: &'a dyn StateStore,
    ) -> LocalBoxFuture<'a, Result<Deployment>> {
        Box::pin(async move {
            self.deploy_dev_with(stage, provider, state, scratch_runtime()?)
                .await
        })
    }

    pub fn deploy_dev_cached<'a, P: crate::Manages>(
        &'a self,
        stage: &'a str,
        provider: P,
        directory: &'a Path,
    ) -> LocalBoxFuture<'a, Result<Deployment>> {
        Box::pin(async move {
            self.deploy_dev_cached_in(stage, provider, directory, directory)
                .await
        })
    }

    pub fn deploy_dev_cached_in<'a, P: crate::Manages>(
        &'a self,
        stage: &'a str,
        provider: P,
        directory: &'a Path,
        keys: &'a Path,
    ) -> LocalBoxFuture<'a, Result<Deployment>> {
        Box::pin(async move {
            let root = directory.join("state");
            let state = LocalState::new(&root);
            let path = root.join(&self.name).join(stage);
            let advice = format!(
                "Dev cache {}. If you only ran local tools, delete that directory. Otherwise stop. Its state may track remote objects",
                path.display()
            );
            let mut runtime = cached_runtime(keys)
                .with_context(|| format!("opening the dev key in {}. {advice}", keys.display()))?;
            runtime.state_context = Some(advice);
            self.deploy_dev_with(stage, provider, &state, &runtime)
                .await
        })
    }

    async fn deploy_dev_with<P: crate::Manages>(
        &self,
        stage: &str,
        provider: P,
        state: &dyn StateStore,
        runtime: &Runtime,
    ) -> Result<Deployment> {
        let stage = self.stage(&Options::stage(stage))?;
        let scope = Scope::new(&self.name, &stage, Phase::Dev, true);
        scope.provide_local(provider);
        let outputs = (self.program)(scope.clone()).await?;
        let collected = scope.collect(outputs.0)?;
        dev_engine(&collected, state, runtime)
            .deploy(&collected.document, &ApproveAll)
            .await
            .map(Into::into)
    }

    /// Rebuild an isolated dev declaration in a fresh process. The document
    /// carries no credentials, state or callbacks.
    pub fn dev_document<'a>(&'a self, stage: &'a str) -> LocalBoxFuture<'a, Result<Document>> {
        Box::pin(async move {
            let stage = self.stage(&Options::stage(stage))?;
            let scope = Scope::new(&self.name, &stage, Phase::Dev, true);
            let outputs = (self.program)(scope.clone()).await?;
            let mut collected = scope.collect(outputs.0)?;
            collected.materialize().await?;
            let document = collected.document;
            document.check_isolated()?;
            Ok(document)
        })
    }

    /// Deploy a closed dev declaration against the parent's isolated provider
    /// only. Never runs the program or its callbacks.
    pub fn deploy_dev_document<'a, P: crate::Manages>(
        &'a self,
        stage: &'a str,
        document: Document,
        provider: P,
        state: &'a dyn StateStore,
    ) -> LocalBoxFuture<'a, Result<Deployment>> {
        Box::pin(async move {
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
        })
    }

    /// Destroy what a dev session's isolated state records, for a session that
    /// reuses a long-lived local cluster.
    pub fn destroy_dev_document<'a, P: crate::Manages>(
        &'a self,
        stage: &'a str,
        provider: P,
        state: &'a dyn StateStore,
    ) -> LocalBoxFuture<'a, Result<Deployment>> {
        Box::pin(async move {
            let scope = Scope::new(&self.name, stage, Phase::Dev, true);
            scope.provide_local(provider);
            let collected = scope.collect(Vec::new())?;
            dev_engine(&collected, state, scratch_runtime()?)
                .destroy(&self.name, stage, &ApproveAll)
                .await
                .map(Into::into)
        })
    }

    /// Without evaluating the program. Provider configuration on the stack
    /// wins.
    pub async fn list_kind(&self, kind: &str, options: &Options) -> Result<Vec<Json>> {
        self.list_config(kind, None, options).await
    }

    /// Without selecting a default client.
    pub fn list_config<'a>(
        &'a self,
        kind: &'a str,
        name: Option<&'a str>,
        options: &'a Options,
    ) -> LocalBoxFuture<'a, Result<Vec<Json>>> {
        Box::pin(async move {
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
        })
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

    /// What the program declares, as data.
    pub async fn document(&self, options: &Options) -> Result<Document> {
        options.require_full("exporting a declaration")?;
        Ok(self.declaration(options).await?.document)
    }

    /// Finish author-side builds and emit a portable document. Consumers must
    /// still check kinds, destinations and operations before giving it state or
    /// credentials.
    pub async fn closed_document(&self, options: &Options) -> Result<Document> {
        options.require_full("exporting a closed declaration")?;
        let mut declaration = self.declaration(options).await?;
        declaration.materialize().await?;
        declaration.document.check_closed()?;
        Ok(declaration.document)
    }

    /// Source locations, dependencies, artifacts and requested access. Contacts
    /// no state backend and runs no provider lifecycle method.
    pub async fn graph(&self, options: &Options) -> Result<crate::Graph> {
        let collected = self.declaration(options).await?;
        crate::Graph::declared(
            &collected.document,
            &collected.providers,
            &collected.sources,
        )
    }

    pub fn plan<'a>(&'a self, options: &'a Options) -> LocalBoxFuture<'a, Result<Plan>> {
        Box::pin(async move {
            let stage = self.stage(options)?;
            let collected = self.collect(&stage, options).await?;
            self.engine(&collected, options, &Silent)
                .plan(&collected.document)
                .await
        })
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

    /// No action callbacks or held secret values cross into the saved plan.
    pub fn save_plan<'a>(
        &'a self,
        options: &'a Options,
    ) -> LocalBoxFuture<'a, Result<(Plan, crate::SavedPlan)>> {
        Box::pin(async move {
            let mut declaration = self.declaration(options).await?;
            declaration.materialize().await?;
            let mut collected = self.closed(declaration.document, options).await?;
            collected.selection = declaration.selection;
            collected.kept = declaration.kept;
            let engine = self.engine(&collected, options, &Silent);
            engine
                .save_with_sources(&collected.document, declaration.sources)
                .await
        })
    }

    /// Review a closed declaration without evaluating the program. Register
    /// each named secret with
    /// [`Stack::provide_secret`](crate::Stack::provide_secret). Restrict
    /// allowed resources and destinations before reviewing external input.
    pub fn review_document<'a>(
        &'a self,
        document: Document,
        options: &'a Options,
    ) -> LocalBoxFuture<'a, Result<(Plan, crate::SavedPlan)>> {
        Box::pin(async move {
            let mut collected = self.closed(document, options).await?;
            collected.select(options)?;
            collected.require_registered_sources()?;
            let engine = self.engine(&collected, options, &Silent);
            engine.save(&collected.document).await
        })
    }

    /// Apply under the stage lock without re-entering the program. The digest
    /// must come from the trusted review.
    pub fn apply_saved<'a>(
        &'a self,
        saved: &'a crate::SavedPlan,
        expected: &'a str,
        proof: bool,
    ) -> LocalBoxFuture<'a, Result<(Deployment, crate::Receipt)>> {
        self.apply_saved_with(saved, expected, proof, &Silent)
    }

    /// [`App::apply_saved`], reporting progress.
    pub fn apply_saved_with<'a>(
        &'a self,
        saved: &'a crate::SavedPlan,
        expected: &'a str,
        proof: bool,
        reporter: &'a dyn Reporter,
    ) -> LocalBoxFuture<'a, Result<(Deployment, crate::Receipt)>> {
        Box::pin(async move {
            saved.expect(expected)?;
            let document = saved.document()?;
            let options = Options::stage(&document.stage);
            let collected = self.closed(document, &options).await?;
            let engine = self.engine(&collected, &options, reporter);
            let (deployment, receipt) = engine.apply_saved(saved, expected, proof).await?;
            Ok((deployment.into(), receipt))
        })
    }

    /// Without asking.
    pub fn deploy<'a>(&'a self, options: &'a Options) -> LocalBoxFuture<'a, Result<Deployment>> {
        self.deploy_with(options, &Silent, &ApproveAll)
    }

    /// [`App::deploy`], reporting progress and asking `approver` before any
    /// change.
    pub fn deploy_with<'a>(
        &'a self,
        options: &'a Options,
        reporter: &'a dyn Reporter,
        approver: &'a dyn Approver,
    ) -> LocalBoxFuture<'a, Result<Deployment>> {
        Box::pin(async move {
            let stage = self.stage(options)?;
            let collected = self.collect(&stage, options).await?;
            self.engine(&collected, options, reporter)
                .deploy(&collected.document, approver)
                .await
                .map(Into::into)
        })
    }

    pub fn plan_destroy<'a>(&'a self, options: &'a Options) -> LocalBoxFuture<'a, Result<Plan>> {
        Box::pin(async move {
            options.require_full("destroy")?;
            let stage = self.stage(options)?;
            let collected = self.collect(&stage, options).await?;
            let mut engine = self.engine(&collected, options, &Silent);
            engine.options.destroying = true;
            engine.plan(&Document::empty(&self.name, &stage)).await
        })
    }

    /// Save a reviewed destroy of the stage for a later apply.
    pub fn review_destroy<'a>(
        &'a self,
        options: &'a Options,
    ) -> LocalBoxFuture<'a, Result<(Plan, crate::SavedPlan)>> {
        Box::pin(async move {
            options.require_full("destroy")?;
            let stage = self.stage(options)?;
            let collected = self
                .closed(Document::empty(&self.name, &stage), options)
                .await?;
            let mut engine = self.engine(&collected, options, &Silent);
            engine.options.destroying = true;
            engine.save(&collected.document).await
        })
    }

    /// Dependents first. Resources marked `retain` are forgotten and left in
    /// the cloud.
    pub fn destroy<'a>(&'a self, options: &'a Options) -> LocalBoxFuture<'a, Result<Deployment>> {
        self.destroy_with(options, &Silent, &ApproveAll)
    }

    /// [`App::destroy`], reporting progress and asking `approver` before any
    /// deletion.
    pub fn destroy_with<'a>(
        &'a self,
        options: &'a Options,
        reporter: &'a dyn Reporter,
        approver: &'a dyn Approver,
    ) -> LocalBoxFuture<'a, Result<Deployment>> {
        Box::pin(async move {
            options.require_full("destroy")?;
            let stage = self.stage(options)?;
            let collected = self.collect(&stage, options).await?;
            self.engine(&collected, options, reporter)
                .destroy(&self.name, &stage, approver)
                .await
                .map(Into::into)
        })
    }

    /// Objects visible in this provider's account and region, including ones
    /// outside this stack. Takes no ownership.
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

    /// Compare live objects with recorded attributes without running the
    /// program.
    pub fn drift<'a>(
        &'a self,
        options: &'a Options,
    ) -> LocalBoxFuture<'a, Result<crate::DriftReport>> {
        Box::pin(async move {
            options.require_full("drift")?;
            let stage = self.stage(options)?;
            let collected = self.scope(&stage, options).await?.collect(Vec::new())?;
            self.engine(&collected, options, &Silent)
                .drift(&self.name, &stage)
                .await
        })
    }

    /// Restore the last deployed inputs. Recorded stack outputs stay.
    pub fn repair<'a>(
        &'a self,
        options: &'a Options,
    ) -> LocalBoxFuture<'a, Result<crate::DriftReport>> {
        self.repair_with(options, &Silent, &ApprovePlanned)
    }

    /// [`App::repair`], reporting progress and asking `approver` before any
    /// change.
    pub fn repair_with<'a>(
        &'a self,
        options: &'a Options,
        reporter: &'a dyn Reporter,
        approver: &'a dyn Approver,
    ) -> LocalBoxFuture<'a, Result<crate::DriftReport>> {
        Box::pin(async move {
            options.require_full("repair")?;
            let stage = self.stage(options)?;
            let collected = self.scope(&stage, options).await?.collect(Vec::new())?;
            self.engine(&collected, options, reporter)
                .repair(&self.name, &stage, approver)
                .await
        })
    }

    async fn snapshot(&self, store: &dyn StateStore, stage: &str) -> Result<crate::StateArchive> {
        crate::StateArchive::read(store, &self.name, stage).await
    }

    fn inspect_state(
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
        let problems = providers.refusals(&archive.rows, &archive.stage);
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
        self.inspect_state(options, &archive);
        Ok(archive.key.map(|k| (k.source, k.wrapped_at)))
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

    /// The next deploy needs the new source.
    pub fn rewrap_state<'a>(
        &'a self,
        options: &'a Options,
        destination: &'a dyn crate::KeySource,
    ) -> LocalBoxFuture<'a, Result<()>> {
        Box::pin(async move { self.rotate(options, Some(destination)).await })
    }

    /// Replace the data key and re-encrypt the stage under the same source.
    pub fn rotate_state_key<'a>(&'a self, options: &'a Options) -> LocalBoxFuture<'a, Result<()>> {
        Box::pin(async move { self.rotate(options, None).await })
    }

    pub(crate) async fn rewrap_configured(
        &self,
        options: &Options,
        variable: Option<String>,
    ) -> Result<()> {
        if let Some(name) = variable {
            let next = crate::secret::passphrase(name);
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
            self.inspect_state(options, &archive);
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

    /// Into an empty stage only. Never replaces different state.
    pub fn import_state<'a>(
        &'a self,
        options: &'a Options,
        archive: &'a crate::StateArchive,
    ) -> LocalBoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let stage = self.stage(options)?;
            archive.check(&self.name, &stage)?;
            let state = &self.deploy.state;
            let lock = state.lock(&self.name, &stage).await?;
            lock.run(async |writer| self.install(writer, state.as_ref(), archive).await)
                .await
        })
    }

    /// Copy the stage to another store without running providers, with both
    /// stages locked. If interrupted after copying, repeat the same transfer
    /// before deploying. A different destination stage is refused.
    pub fn migrate_state<'a>(
        &'a self,
        options: &'a Options,
        destination: &'a dyn StateStore,
    ) -> LocalBoxFuture<'a, Result<()>> {
        Box::pin(async move {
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
        })
    }

    pub fn forget_state<'a>(
        &'a self,
        options: &'a Options,
        id: &'a str,
    ) -> LocalBoxFuture<'a, Result<()>> {
        Box::pin(async move { self.confirm_forget(options, id, |_| true).await.map(drop) })
    }

    /// Forget `id`, as `cargo spelter state delete` does, once `confirm` agrees
    /// to the question that says what that leaves behind.
    pub fn confirm_forget<'a>(
        &'a self,
        options: &'a Options,
        id: &'a str,
        confirm: impl FnOnce(&str) -> bool + 'a,
    ) -> LocalBoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            if let Some(reason) = spelter_core::invalid_id(id) {
                return Err(Error::invalid(reason));
            }
            let stage = self.stage(options)?;
            let state = &self.deploy.state;
            let lock = state.lock(&self.name, &stage).await?;
            lock.run(async |writer| {
                let archive = self.snapshot(state.as_ref(), &stage).await?;
                self.deploy.runtime.verify_archive(&archive).await?;
                let (providers, refused) = self.inspect_state(options, &archive);
                let Some(row) = archive.rows.get(id) else {
                    return Ok(true);
                };
                let exemption = if refused.contains_key(id) {
                    Some(spelter_core::Exemption::Unreadable)
                } else if archive.exemptable(id) {
                    self.exemption(options, &archive, id)
                        .await
                        .map_err(|error| {
                            Error::conflict(format!(
                                "could not check whether {id} is still this stack's: {error}"
                            ))
                        })?
                } else {
                    None
                };
                let question = archive.forget_question(id, exemption, providers.generator(row))?;
                if !confirm(&question) {
                    return Ok(false);
                }
                writer.remove(id).await?;
                Ok(true)
            })
            .await
        })
    }

    async fn exemption(
        &self,
        options: &Options,
        archive: &crate::StateArchive,
        id: &str,
    ) -> Result<Option<spelter_core::Exemption>> {
        let scope = self.configured_scope(&archive.stage, options, Phase::Plan);
        let rows: Vec<_> = archive.rows.values().cloned().collect();
        scope.recover_providers(&rows)?;
        let collected = scope.collect(Vec::new())?;
        let engine = self.engine(&collected, options, &Silent);
        let place = (self.name.as_str(), archive.stage.as_str());
        engine.exemption(place, &archive.rows, id).await
    }

    pub async fn resources(&self, options: &Options) -> Result<Vec<Row>> {
        let stage = self.stage(options)?;
        let archive = self.snapshot(self.deploy.state.as_ref(), &stage).await?;
        self.deploy.runtime.verify_archive(&archive).await?;
        self.inspect_state(options, &archive);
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

    /// Without evaluating the program. Filters match recorded IDs. Messages may
    /// hold sensitive data and are never stored.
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

    /// From the last deploy. Secret outputs hold a fingerprint, not the value.
    pub async fn outputs(&self, options: &Options) -> Result<Option<Sealed>> {
        let stage = self.stage(options)?;
        let archive = self.snapshot(self.deploy.state.as_ref(), &stage).await?;
        self.deploy.runtime.verify_archive(&archive).await?;
        Ok(archive.outputs)
    }

    /// Stages of this stack that have state.
    pub async fn stages(&self) -> Result<Vec<String>> {
        self.deploy.state.stages(&self.name).await
    }
}
