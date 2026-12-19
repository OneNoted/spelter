//! A compatibility layer: one Worker, deployed as the `WorkerScript` and
//! `CustomDomain` resources sites made before Workers were declared in a
//! stack. One site owns the apex only on prod. A release uses the same
//! composition with already-built, verified artifacts, and the publisher
//! checks it unchanged.
//!
//! New programs declare a [`Worker`](crate::worker::Worker) in a stack.
//! A `Website` keeps the resource IDs (`Site`, `Apex`), kinds and props of
//! a site deployed before, so it plans as unchanged against that state.
use std::collections::BTreeMap;
use std::process::{ExitCode, Termination};
use std::sync::Arc;

use crate::contract::{Contract, Record, RecordField};
use crate::worker::Worker;
use crate::{Allow, Allowed, Binding};
use serde::{Deserialize, Serialize};
use spelter::{
    App, BindingContract, Bindings, Declare, Error, Given, Output, Outputs, Phase, ResourceExt,
    Scope, Stack, outputs,
};

use super::{Cloudflare, D1State, WorkerBuild, WorkerScript, build::Package};

mod proof;
mod release;
pub(super) use proof::Permit;
pub use release::Release;

/// What adds the site's Worker to a scope: where the module finds its
/// handlers, and where local development runs it.
type AddWorker = Arc<dyn Fn(&Scope) + Send + Sync>;

/// A Rust Worker with an optional production domain and shared D1 state.
///
/// Its Worker is given variables and Workers AI only, and must have the
/// ID `Site`. A Worker with resources, several Workers, queues or
/// schedules are declared in a stack instead.
///
/// ```no_run
/// use spelter::prelude::*;
/// use spelter_cloudflare::{Website, worker::{Request, Response, Worker}};
///
/// vars! {
///     pub ShowDates: bool = true;
/// }
///
/// #[derive(Bindings)]
/// pub struct SiteDeps {
///     show_dates: Var<ShowDates>,
/// }
///
/// async fn serve(deps: &SiteDeps, _: Request) -> Result<Response> {
///     Ok(Response::ok(if *deps.show_dates { "dated" } else { "undated" }))
/// }
///
/// fn main() -> Website {
///     Website::new("blog", "example.org", Worker::new("Site").handler(serve))
///         .state_d1("blog-state")
///         .assets("public")
/// }
/// ```
pub struct Website {
    site: Site,
    build: WorkerBuild,
    database: Option<String>,
    worker: Option<AddWorker>,
    invalid: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Site {
    stack: String,
    domain: Option<String>,
    compatibility_date: String,
    contract: String,
    /// The structs of bindings the handler is given, as the derive records
    /// them in the module. The publisher compares the module's own record
    /// with this one.
    record: Record,
    #[serde(deserialize_with = "unique_bindings")]
    bindings: BTreeMap<String, Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    logs: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preview_stages: Option<String>,
    cpu_ms: Option<u32>,
    subrequests: Option<u32>,
}

// Serde's default map deserializer silently keeps the last duplicate.
fn unique_bindings<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<BTreeMap<String, Binding>, D::Error> {
    struct Bindings;
    impl<'de> serde::de::Visitor<'de> for Bindings {
        type Value = BTreeMap<String, Binding>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("distinct Worker bindings")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut bindings = BTreeMap::new();
            while let Some((name, value)) = map.next_entry()? {
                if bindings.insert(name, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate Worker binding"));
                }
            }
            Ok(bindings)
        }
    }
    de.deserialize_map(Bindings)
}

/// The kind of value a binding holds, as the publisher's contract names
/// it: a variable's Rust type, or the kind of resource.
fn kind(binding: &Binding, label: &str) -> String {
    match binding {
        Binding::PlainText { .. } => label,
        Binding::Ai {} => "Ai",
        Binding::AiSearch { .. } => "AiSearch",
        Binding::Vectorize { .. } => "Vectorize",
        Binding::D1 { .. } => "D1",
        Binding::KvNamespace { .. } => "Kv",
        Binding::R2Bucket { .. } => "Bucket",
        Binding::Queue { .. } => "Queue",
        Binding::Service { .. } => "Service",
        Binding::SecretsStoreSecret { .. } => "Secret",
    }
    .to_owned()
}

/// The label the contract of `B` gives the field at `path`.
fn label(contract: &BindingContract, path: &str) -> String {
    let mut node = *contract;
    for segment in path.split('.').filter(|s| !s.is_empty()) {
        let BindingContract::Fields(_, fields) = node else {
            return String::new();
        };
        let Some((_, _, child)) = fields.iter().find(|(name, _, _)| *name == segment) else {
            return String::new();
        };
        node = *child;
    }
    match node {
        BindingContract::Label(label) => label.to_owned(),
        _ => String::new(),
    }
}

/// The record of the structs of bindings under `contract`: each struct's
/// fields as the derive records them, and for each field the struct it
/// holds or the binding and kind `binding` gives its path.
fn record(
    contract: &BindingContract,
    path: &str,
    binding: &BTreeMap<String, (String, String)>,
    into: &mut Record,
) -> spelter::Result<()> {
    let BindingContract::Fields(name, fields) = contract else {
        return Ok(());
    };
    let mut entries = Vec::new();
    for (field, ty, child) in *fields {
        let at = if path.is_empty() {
            (*field).to_owned()
        } else {
            format!("{path}.{field}")
        };
        let (nested, given) = match child {
            BindingContract::Fields(nested, _) => {
                record(child, &at, binding, into)?;
                (Some((*nested).to_owned()), None)
            }
            _ => {
                let given = binding
                    .get(&at)
                    .ok_or_else(|| Error::invalid(format!("the field {at} is given no binding")))?;
                (None, Some(given.clone()))
            }
        };
        entries.push(RecordField {
            field: (*field).to_owned(),
            ty: (*ty).to_owned(),
            nested,
            binding: given.as_ref().map(|(name, _)| name.clone()),
            kind: given.map(|(_, kind)| kind),
        });
    }
    into.insert((*name).to_owned(), entries);
    Ok(())
}

/// What the Worker given `B` is bound to, the contract the publisher
/// checks, and the record the module must match, worked out from the
/// declarations alone.
fn describe<B: Bindings<Worker>>(
    stack: &str,
) -> spelter::Result<(String, BTreeMap<String, Binding>, Record)> {
    let BindingContract::Fields(handler, _) = B::CONTRACT else {
        return Err(Error::invalid(
            "a Website's Worker is given a struct of bindings",
        ));
    };
    let scope = Scope::detached(stack, "prod");
    let given = Given::of::<Worker, B>(&scope)?;
    // The compiler refuses a secret through `CarriedByARelease`; a
    // hand-written `Keeps` reaches this.
    if let Some(field) = given.secret_fields().first() {
        return Err(Error::invalid(format!(
            "a Website's Worker cannot be given a secret, and its field {field} holds one: a release carries plain variables and Workers AI only, and a secret must never be written into one. Declare a Worker in a stack to give it a secret"
        )));
    }
    let grants = given
        .static_grants::<Worker>()
        .map_err(|_| {
            Error::invalid(
                "a Website's Worker can be given variables and Workers AI only; declare a Worker in a stack for anything a provider creates",
            )
        })?;
    let mut bindings = BTreeMap::new();
    let mut by_path = BTreeMap::new();
    let mut contract = format!("{handler}\n");
    for (path, grant) in grants {
        for allow in grant.allow {
            let Allow::Binding(Allowed { name, binding }) = allow else {
                return Err(Error::invalid(
                    "a Website has no queue consumer; declare a Worker in a stack",
                ));
            };
            let kind = kind(&binding, &label(&B::CONTRACT, &path));
            contract.push_str(&format!("{name}={kind}\n"));
            by_path.insert(path.clone(), (name.clone(), kind));
            if bindings.insert(name.clone(), binding).is_some() {
                return Err(Error::invalid(format!("the binding {name} appears twice")));
            }
        }
    }
    let mut reviewed = Record::new();
    record(&B::CONTRACT, "", &by_path, &mut reviewed)?;
    Ok((contract, bindings, reviewed))
}

impl Website {
    /// The stack name doubles as the production Worker name. The domain
    /// must be the apex of an existing Cloudflare zone.
    pub fn new<D, B>(stack: &str, domain: &str, worker: D) -> Self
    where
        D: Declare<Resource = Worker<B>> + Clone + Send + Sync + 'static,
        B: Bindings<Worker> + spelter::Keeps<crate::CarriedByARelease>,
    {
        let mut site = Self::private(stack, worker);
        site.site.domain = Some(domain.into());
        site
    }

    /// Deploy a Worker without creating a domain or enabling workers.dev or
    /// preview URLs. Set CLOUDFLARE_ACCOUNT_ID for remote operations.
    pub fn private<D, B>(stack: &str, worker: D) -> Self
    where
        D: Declare<Resource = Worker<B>> + Clone + Send + Sync + 'static,
        B: Bindings<Worker> + spelter::Keeps<crate::CarriedByARelease>,
    {
        let (contract, bindings, record, invalid) = match describe::<B>(stack) {
            Ok((contract, bindings, record)) => (contract, bindings, record, None),
            Err(error) => (
                String::new(),
                BTreeMap::new(),
                Record::new(),
                Some(error.to_string()),
            ),
        };
        let id = worker.clone().declare(&spelter::StackInfo {
            name: stack.into(),
            stage: "prod".into(),
        });
        let invalid = invalid.or_else(|| {
            (id.id() != "Site").then(|| "a Website's Worker must have the ID Site".to_owned())
        });
        let add: AddWorker = Arc::new(move |cx: &Scope| {
            cx.add(worker.clone());
        });
        Self {
            build: WorkerBuild::rust().contract(B::CONTRACT),
            site: Site {
                stack: stack.into(),
                domain: None,
                compatibility_date: "2026-10-01".into(),
                contract,
                record,
                bindings,
                logs: None,
                preview_stages: None,
                cpu_ms: None,
                subrequests: None,
            },
            database: None,
            worker: Some(add),
            invalid,
        }
    }

    /// Keep state in an existing database in the Worker's account.
    pub fn state_d1(mut self, name: &str) -> Self {
        self.database = Some(name.into());
        self
    }

    /// Persist application log messages on Cloudflare. Invocation logging
    /// stays off. Avoid printing secrets or user data from your handler.
    pub fn logs(mut self, enabled: bool) -> Self {
        self.site.logs = Some(enabled);
        self
    }

    /// Make each deployed non-production stage public at
    /// `WORKER.SUBDOMAIN.workers.dev`. Only applies outside `prod` and dev.
    /// Use the account's existing subdomain label. This never changes DNS
    /// or enables per-version URLs. Each stage still uses its declared bindings.
    pub fn preview_stages(mut self, subdomain: &str) -> Self {
        self.site.preview_stages = Some(subdomain.into());
        self
    }

    /// Override the default Rust build, including the directory it runs in.
    pub fn build(mut self, build: WorkerBuild) -> Self {
        let contract = self.build.contract.take();
        self.build = build;
        self.build.contract = self.build.contract.take().or(contract);
        self
    }

    /// Compile the handler and any browser crates with this Cargo profile.
    pub fn profile(mut self, profile: &str) -> Self {
        self.build = self.build.profile(profile);
        self
    }

    /// Serve public files relative to the Worker crate.
    pub fn assets(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.build = self.build.assets(path);
        self
    }

    /// Build a separate Rust crate for the browser into the public assets.
    pub fn browser(mut self, browser: super::BrowserWasm) -> Self {
        self.build = self.build.browser(browser);
        self
    }

    pub fn compatibility_date(mut self, date: &str) -> Self {
        self.site.compatibility_date = date.into();
        self
    }

    pub fn cpu_ms(mut self, ms: u32) -> Self {
        self.site.cpu_ms = Some(ms);
        self
    }

    pub fn subrequests(mut self, count: u32) -> Self {
        self.site.subrequests = Some(count);
        self
    }

    /// Access the same stack for testing and programmatic deployments.
    pub fn app(self) -> App {
        let cloud = Cloudflare::with_wrangler();
        let state = self
            .database
            .map(|db| D1State::for_worker(cloud.clone(), self.site.domain.clone(), db));
        let source = Source::Build(self.build.clone());
        let invalid = self.invalid.clone();
        self.site
            .clone()
            .app_with(cloud, state, source, self.worker.clone(), invalid)
            .on_build(move |stage, out| {
                if let Some(problem) = &self.invalid {
                    return Err(Error::invalid(problem.clone()));
                }
                let package = self
                    .build
                    .prepare(|modules| self.site.check(modules).map(drop))?;
                if let Some(dir) = out {
                    Release::save(dir, stage, &self.site, &package)?;
                }
                Ok(())
            })
    }
}

impl Termination for Website {
    fn report(self) -> ExitCode {
        self.app().main()
    }
}

enum Source {
    Build(WorkerBuild),
    Pinned(Package),
}

impl Source {
    fn script(&self, account: &Output<String>, name: &str, site: &Site) -> WorkerScript {
        let date = &site.compatibility_date;
        match self {
            Self::Build(build) => {
                let expected = site.clone();
                build
                    .clone()
                    .script_checked("Site", account, name, date, move |modules| {
                        expected.check(modules).map(|_| ())
                    })
            }
            Self::Pinned(package) => {
                let script =
                    WorkerScript::new("Site", account, name, package.modules.clone(), date);
                match &package.assets {
                    Some(assets) => script.assets(assets.clone()),
                    None => script,
                }
            }
        }
    }
}

impl Site {
    /// Check the module's own record of its bindings against the reviewed
    /// one, and what it wants against the reviewed contract.
    fn check(&self, modules: &spelter::Artifact) -> spelter::Result<(Contract, Contract)> {
        let files = modules.read_dir()?;
        let wasm = files
            .get(std::path::Path::new("index_bg.wasm"))
            .ok_or_else(|| Error::invalid("missing index_bg.wasm"))?;
        self.check_contract(wasm)
    }

    fn check_contract(&self, wasm: &[u8]) -> spelter::Result<(Contract, Contract)> {
        let declared = Contract::parse(&self.contract)?;
        let required = Contract::required(wasm, &declared, &self.record)?;
        required.check(&declared)?;
        declared.validate(&self.bindings)?;
        super::validate_bindings(&self.bindings, &self.compatibility_date)?;
        Ok((required, declared))
    }

    fn worker_name(&self, stage: &str) -> String {
        // The old custom domain can still be attached when a replacement
        // uploads. Keep private builds off its production Worker.
        if stage == "prod" && self.domain.is_some() {
            return self.stack.clone();
        }
        let name = format!("{}-{stage}", self.stack);
        if name.len() <= 63
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            && !name.ends_with('-')
        {
            return name;
        }
        // Normalizing a stage can otherwise make preview_42 and preview-42
        // deploy to the same Worker.
        let digest = spelter::Artifact::content_digest(&name);
        let prefix: String = name
            .chars()
            .take(50)
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        format!("{}-{}", prefix.trim_end_matches('-'), &digest[..12])
    }

    fn app(
        self,
        cloud: Cloudflare,
        state: Option<impl spelter::StateStore>,
        source: Source,
    ) -> App {
        self.app_with(cloud, state, source, None, None)
    }

    /// The stack. Planning and deploying declare the `WorkerScript` and
    /// the domain. Local development, and the module looking for its
    /// handlers, declare the Worker itself.
    fn app_with(
        self,
        cloud: Cloudflare,
        state: Option<impl spelter::StateStore>,
        source: Source,
        worker: Option<AddWorker>,
        invalid: Option<String>,
    ) -> App {
        let zone = self.domain.as_ref().map(|name| cloud.zone(name));
        let account = match &zone {
            Some(zone) => zone.account_id.clone(),
            None => Output::compute(|| async { super::selected_account() }),
        };
        let mut stack = Stack::new(&self.stack).provide(cloud);
        if let Some(state) = state {
            stack = stack.state(state);
        }
        stack.program(move |cx| {
            if let Some(problem) = &invalid {
                return std::future::ready(Err(Error::invalid(problem.clone())));
            }
            if cx.phase() != &Phase::Plan {
                let Some(worker) = &worker else {
                    return std::future::ready(Err(Error::invalid(
                        "a pinned production release cannot run in dev",
                    )));
                };
                worker(&cx);
                return std::future::ready(Ok(Outputs::default()));
            }
            let name = self.worker_name(cx.stage());
            let mut script = source
                .script(&account, &name, &self)
                .with_bindings(self.bindings.clone());
            let preview = self
                .preview_stages
                .as_ref()
                .filter(|_| cx.stage() != "prod");
            if let Some(subdomain) = preview {
                script = script.workers_dev_subdomain(subdomain);
            }
            if let Some(enabled) = self.logs {
                script = script.logs(enabled);
            }
            if let Some(ms) = self.cpu_ms {
                script = script.cpu_ms(ms);
            }
            if let Some(count) = self.subrequests {
                script = script.subrequests(count);
            }
            let worker = cx.add(script.adopt_if(false));
            let mut out = outputs! { worker: name, version: worker.version, digest: worker.digest };
            if cx.stage() == "prod"
                && let Some(zone) = &zone
            {
                let apex = cx.add(zone.apex("Apex", &worker).adopt_if(false));
                out = out.with("url", &apex.url);
            } else if let Some(subdomain) = preview {
                out = out.with("url", &format!("https://{name}.{subdomain}.workers.dev"));
            }
            std::future::ready(Ok(out))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::tests::{ACCOUNT, HOST, bundle, mock_cloud};
    use spelter::{Action, Artifact, MemoryState, Options};
    use std::fs;

    spelter::vars! {
        pub Flag: bool = false;
    }

    /// Named `App` as when the sites these tests stand for were deployed:
    /// the name is in the contract their releases recorded.
    #[derive(spelter::Bindings)]
    struct App {
        flag: spelter::Var<Flag>,
    }

    async fn serve(
        deps: &App,
        _: crate::worker::Request,
    ) -> spelter::Result<crate::worker::Response> {
        Ok(crate::worker::Response::ok(deps.flag.to_string()))
    }

    fn worker() -> crate::worker::Draft<App, crate::worker::slot::Taken> {
        Worker::new("Site").handler(serve)
    }

    fn demo() -> Website {
        Website::new("demo", HOST, worker())
    }

    fn contract() -> String {
        demo().site.contract
    }

    fn built() -> tempfile::TempDir {
        let modules = bundle();
        fs::write(
            modules.path().join("index_bg.wasm"),
            crate::build::evidence(&<App as spelter::Bindings<Worker>>::CONTRACT),
        )
        .unwrap();
        modules
    }

    #[test]
    fn a_site_is_described_as_the_derive_described_it() {
        let site = demo().site;
        assert!(
            site.contract.ends_with("::App\nFLAG=bool\n"),
            "{}",
            site.contract
        );
        assert_eq!(
            site.bindings,
            BTreeMap::from([(
                "FLAG".to_owned(),
                Binding::PlainText {
                    text: "false".into()
                }
            )])
        );
        assert!(demo().invalid.is_none());
        let renamed = Website::private("demo", Worker::new("Other").handler(serve));
        assert!(renamed.invalid.unwrap().contains("ID Site"));
    }

    spelter::secret! {
        pub Token = "SPELTER_WEBSITE_TOKEN";
    }

    /// A struct of bindings that claims, by hand, to keep the rule a
    /// release keeps, although it holds a secret.
    #[derive(spelter::Bindings)]
    struct WithSecret {
        #[allow(dead_code)]
        token: spelter::SecretValue<Token>,
    }

    impl spelter::Keeps<crate::CarriedByARelease> for WithSecret {}

    /// The compiler refuses a site given a secret (`website_given_a_secret`
    /// in the compile-fail tests). A hand-written `Keeps` gets past it, and
    /// the site is then refused before anything is read or built, saying
    /// why.
    #[test]
    fn a_site_given_a_secret_past_the_compiler_is_refused_and_told_why() {
        async fn serve(
            _deps: &WithSecret,
            _: crate::worker::Request,
        ) -> spelter::Result<crate::worker::Response> {
            Ok(crate::worker::Response::ok(""))
        }
        let site = Website::private("demo", Worker::new("Site").handler(serve));
        let refusal = site.invalid.unwrap();
        assert!(
            refusal.contains(
                "a Website's Worker cannot be given a secret, and its field token holds one"
            ),
            "{refusal}"
        );
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn a_website_from_a273684_updates_only_rebuilt_code() -> spelter::Result<()> {
        let data = include_str!("d1/website-a273684.json");
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE spelter_v1 (stack TEXT NOT NULL, stage TEXT NOT NULL, data TEXT,
             owner TEXT, locked_at INTEGER, PRIMARY KEY(stack,stage))",
        )?;
        db.execute(
            "INSERT INTO spelter_v1(stack,stage,data) VALUES ('demo','prod',?)",
            [data],
        )?;
        let (_database, state) = crate::remote::d1::test_store(db).await;
        let (server, live) = mock_cloud().await;
        {
            let mut cloud = live.lock().unwrap();
            (cloud.metadata, cloud.domain, cloud.public_dev_url) =
                serde_json::from_str(include_str!("d1/cloud-a273684.json"))?;
        }
        let assets = tempfile::tempdir()?;
        fs::create_dir(assets.path().join("pkg"))?;
        fs::write(assets.path().join("pkg/browser.wasm"), b"\0asm")?;
        let site = demo().cpu_ms(20).subrequests(8).site;
        let app = |modules: &std::path::Path| -> spelter::Result<_> {
            Ok(site.clone().app(
                Cloudflare::mock(server.uri()),
                Some(state.clone()),
                Source::Pinned(Package {
                    modules: Artifact::from_path(modules)?,
                    assets: Some(Artifact::from_path(assets.path())?),
                }),
            ))
        };
        let old = bundle();
        let mut wasm = wasm_encoder::Module::new();
        wasm.section(&wasm_encoder::CustomSection {
            name: "spelter.worker.v1".into(),
            data: site.contract.as_bytes().into(),
        });
        fs::write(old.path().join("index_bg.wasm"), wasm.finish())?;
        let opts = Options::stage("prod");
        let original = app(old.path())?;
        assert_eq!(original.resources(&opts).await?.len(), 2);
        assert_eq!(
            serde_json::to_value(original.export_state(&opts).await?)?,
            serde_json::from_str::<serde_json::Value>(data)?
        );
        assert!(original.plan(&opts).await?.is_noop());
        assert_eq!(original.drift(&opts).await?.exit_code(), 0);
        let rebuilt = built();
        site.check(&Artifact::from_path(rebuilt.path())?)?;
        let plan = app(rebuilt.path())?.plan(&opts).await?;
        assert_eq!(plan.changes.len(), 2);
        assert_eq!(plan.change("Site").unwrap().action, Action::Update);
        assert_eq!(plan.change("Apex").unwrap().action, Action::Noop);
        assert!(live.lock().unwrap().writes.is_empty());
        Ok(())
    }

    /// A site deployed before Workers were declared in a stack keeps its
    /// resources: the same IDs, kinds, physical names and props, so with
    /// the same build its plan is empty. The props below are what that
    /// version recorded for `Website::new("demo", HOST, App { flag: false })`
    /// with `#[derive(Worker)] struct App { flag: bool }`.
    #[tokio::test]
    async fn a_site_deployed_before_plans_as_unchanged() {
        let (server, live) = mock_cloud().await;
        live.lock().unwrap().expected_bindings = Some(serde_json::json!([
            {"name":"FLAG","type":"plain_text","text":"false"}
        ]));
        let modules = built();
        let package = Package {
            modules: Artifact::from_path(modules.path()).unwrap(),
            assets: None,
        };
        let state = MemoryState::new();
        let app = || {
            demo().site.app(
                Cloudflare::mock(server.uri()),
                Some(state.clone()),
                Source::Pinned(package.clone()),
            )
        };
        let opts = Options::stage("prod");
        let document = app().document(&opts).await.unwrap().write();
        let resources = document["resources"].as_array().unwrap();
        assert_eq!(
            resources
                .iter()
                .map(|r| (r["id"].as_str().unwrap(), r["type"].as_str().unwrap()))
                .collect::<Vec<_>>(),
            [
                ("Site", "Cloudflare.WorkerScript"),
                ("Apex", "Cloudflare.CustomDomain")
            ]
        );
        let props = &resources[0]["props"];
        assert_eq!(props["name"], "demo");
        assert_eq!(props["vars"], serde_json::json!({"FLAG": "false"}));
        assert_eq!(props["compatibility_date"], "2026-10-01");
        assert!(props.get("resources").is_none());
        assert_eq!(resources[1]["props"]["hostname"], HOST);
        // The domain's first reply is lost, as in the release test.
        assert!(app().deploy(&opts).await.is_err());
        app().deploy(&opts).await.unwrap();
        live.lock().unwrap().writes.clear();
        assert!(app().plan(&opts).await.unwrap().is_noop());
        app().deploy(&opts).await.unwrap();
        assert!(live.lock().unwrap().writes.is_empty());
    }

    #[test]
    fn names_for_distinct_previews_do_not_collide_after_normalization() {
        let site = demo().site;
        assert_eq!(site.worker_name("prod"), "demo");
        assert_eq!(site.worker_name("feature-1"), "demo-feature-1");
        assert_ne!(site.worker_name("feature-1"), site.worker_name("feature_1"));
        assert_ne!(site.worker_name("feature-1"), site.worker_name("Feature-1"));
        assert!(site.worker_name(&"a".repeat(75)).len() <= 63);
    }

    #[tokio::test]
    async fn private_code_does_not_replace_the_live_handler_behind_a_custom_domain() {
        let opts = Options::stage("prod");
        let public = demo().app().document(&opts).await.unwrap().write();
        let private = Website::private("demo", worker())
            .app()
            .document(&opts)
            .await
            .unwrap()
            .write();
        assert_eq!(public["resources"][0]["props"]["name"], "demo");
        assert_eq!(private["resources"][0]["props"]["name"], "demo-prod");
        assert_eq!(private["resources"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn graph_is_available_without_credentials_or_build_tools() {
        let app = demo()
            .state_d1("state")
            .build(WorkerBuild::rust().command("must-not-run", ["build"]))
            .app();
        for (stage, count) in [("prod", 2), ("preview", 1)] {
            let doc = app.document(&Options::stage(stage)).await.unwrap().write();
            assert_eq!(doc["resources"].as_array().unwrap().len(), count);
            assert_eq!(doc["resources"][0]["id"], "Site");
        }
    }

    #[tokio::test]
    async fn review_a_public_preview_and_withdraw_it_before_changing_code() {
        let (server, live) = mock_cloud().await;
        let state = MemoryState::new();
        let modules = built();
        let opts = Options::stage("review");
        let declare = |site: Site| {
            site.app(
                Cloudflare::mock(server.uri()),
                Some(state.clone()),
                Source::Pinned(Package {
                    modules: Artifact::from_path(modules.path()).unwrap(),
                    assets: None,
                }),
            )
        };
        {
            let mut cloud = live.lock().unwrap();
            cloud.worker_name = Some("demo-review".into());
            cloud.account_subdomain = Some("team".into());
            cloud.expected_bindings = Some(serde_json::json!([
                {"name":"FLAG","type":"plain_text","text":"false"}
            ]));
        }
        let private = declare(demo().site);
        let public = declare(demo().preview_stages("team").site);
        let (_, before) = private.save_plan(&opts).await.unwrap();
        let (_, approval) = public.save_plan(&opts).await.unwrap();
        assert!(
            approval
                .permissions()
                .unwrap()
                .check(&before.permissions().unwrap())
                .is_err()
        );
        live.lock().unwrap().account_subdomain = Some("wrong".into());
        assert!(
            public
                .apply_saved(&approval, approval.digest(), false)
                .await
                .is_err()
        );
        assert!(live.lock().unwrap().writes.is_empty());
        live.lock().unwrap().account_subdomain = Some("team".into());
        let (deployed, _) = public
            .apply_saved(&approval, approval.digest(), false)
            .await
            .unwrap();
        assert_eq!(
            deployed.output::<String>("url").unwrap(),
            "https://demo-review.team.workers.dev"
        );
        assert!(public.plan(&opts).await.unwrap().is_noop());
        {
            let mut cloud = live.lock().unwrap();
            assert!(cloud.public_dev_url);
            assert_eq!(
                cloud.writes,
                [
                    "POST workers",
                    "PUT scripts/demo-review",
                    "POST scripts/demo-review/subdomain"
                ]
            );
            cloud.writes.clear();
        }
        fs::write(
            modules.path().join("index.js"),
            "export default { /* private */ };",
        )
        .unwrap();
        let private = declare(demo().site);
        let deployment = private.deploy(&opts).await.unwrap();
        assert!(deployment.output::<String>("url").is_err());
        assert!(!live.lock().unwrap().public_dev_url);
        assert_eq!(
            live.lock().unwrap().writes,
            [
                "POST scripts/demo-review/subdomain",
                "PUT scripts/demo-review"
            ]
        );
        private.destroy(&opts).await.unwrap();
        assert!(private.resources(&opts).await.unwrap().is_empty());
    }

    #[test]
    fn releases_are_data_only_and_reject_wrong_targets_and_changed_files() {
        let mut site = demo().preview_stages("team").site;
        let modules = built();
        let package = Package {
            modules: Artifact::from_path(modules.path()).unwrap(),
            assets: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release");
        Release::save(&path, "prod", &site, &package).unwrap();
        assert!(Release::save(&path, "prod", &site, &package).is_err());
        assert!(Release::load(&path, "demo", HOST).is_ok());
        assert!(Release::load(&path, "demo", "other.example.org").is_err());
        assert!(Release::load(&path, "other", HOST).is_err());
        let meta = path.join("release.json");
        let text = fs::read_to_string(&meta).unwrap();
        assert!(!text.contains("preview_stages"));
        let mut changed: serde_json::Value = serde_json::from_str(&text).unwrap();
        changed["site"]["preview_stages"] = serde_json::json!("unreviewed");
        fs::write(&meta, changed.to_string()).unwrap();
        assert!(Release::load(&path, "demo", HOST).is_err());
        assert!(!text.contains(modules.path().to_str().unwrap()));
        fs::write(&meta, text.replacen('{', r#"{"command":"unexpected","#, 1)).unwrap();
        assert!(Release::load(&path, "demo", HOST).is_err());
        fs::write(&meta, &text).unwrap();
        fs::write(path.join("modules/index.js"), "tampered").unwrap();
        assert!(Release::load(&path, "demo", HOST).is_err());

        let preview = dir.path().join("preview");
        Release::save(&preview, "preview", &site, &package).unwrap();
        assert!(Release::load(&preview, "demo", HOST).is_err());
        let logging = dir.path().join("logging");
        Release::save(&logging, "prod", &demo().logs(true).site, &package).unwrap();
        assert!(Release::load(&logging, "demo", HOST).is_err());
        let added = dir.path().join("grants");
        site.bindings.insert(
            "DB".to_owned(),
            Binding::D1 {
                database_id: "another".to_owned(),
            },
        );
        Release::save(&added, "prod", &site, &package).unwrap();
        assert!(Release::load(&added, "demo", HOST).is_err());
    }

    #[tokio::test]
    #[ignore = "scripts/check proof"]
    async fn lean_checks_ai_search_index_observability_and_preview_access_separately() {
        use serde_json::json;

        let (server, live) = mock_cloud().await;
        {
            let mut cloud = live.lock().unwrap();
            cloud.worker_name = Some("demo-review".into());
            cloud.account_subdomain = Some("team".into());
            cloud.expected_bindings = Some(json!([
                {"name":"AI","type":"ai"},
                {"name":"DOCS","type":"vectorize","index_name":"support"},
                {"name":"HELP","type":"ai_search","instance_name":"help-center"}
            ]));
        }
        // The site as a Worker given Workers AI, an index and an AI Search
        // instance describes itself: three bindings, one contract.
        let mut site = demo().preview_stages("team").logs(true).site;
        site.contract = "contract::Search\nAI=Ai\nDOCS=Vectorize\nHELP=AiSearch\n".into();
        let fields = [
            ("ai", "ai :: Run", "AI"),
            ("docs", "vectorize :: Vectors < Docs >", "DOCS"),
            ("help", "ai :: Search < Help >", "HELP"),
        ];
        site.record = Record::from([(
            "contract::Search".to_owned(),
            fields
                .iter()
                .map(|(field, ty, binding)| RecordField {
                    field: (*field).into(),
                    ty: (*ty).into(),
                    nested: None,
                    binding: Some((*binding).into()),
                    kind: Some(
                        match *binding {
                            "AI" => "Ai",
                            "DOCS" => "Vectorize",
                            _ => "AiSearch",
                        }
                        .into(),
                    ),
                })
                .collect(),
        )]);
        site.bindings = BTreeMap::from([
            ("AI".to_owned(), Binding::Ai {}),
            (
                "DOCS".to_owned(),
                Binding::Vectorize {
                    index_name: "support".into(),
                },
            ),
            (
                "HELP".to_owned(),
                Binding::AiSearch {
                    instance_name: "help-center".into(),
                },
            ),
        ]);
        let modules = bundle();
        fs::write(
            modules.path().join("index_bg.wasm"),
            crate::build::record_module(
                "contract::Search\nai=ai :: Run\ndocs=vectorize :: Vectors < Docs >\nhelp=ai :: Search < Help >\n\0",
            ),
        )
        .unwrap();
        let modules = Artifact::from_path(modules.path()).unwrap();
        site.check(&modules).unwrap();
        let app = site.app(
            Cloudflare::mock(server.uri()),
            Some(MemoryState::new()),
            Source::Pinned(Package {
                modules,
                assets: None,
            }),
        );
        let options = Options::stage("review");
        let (_, approval) = app.save_plan(&options).await.unwrap();
        let requested = approval.permissions().unwrap();
        requested.prove(&requested).unwrap();
        for path in [
            "/resources/AI",
            "/resources/DOCS/index_name",
            "/resources/HELP/instance_name",
            "/workers_dev_subdomain",
            "/logs",
        ] {
            let mut policy = requested.clone();
            let access = policy
                .resources
                .get_mut("Site")
                .unwrap()
                .access
                .additional
                .as_mut()
                .unwrap();
            *access.pointer_mut(path).unwrap() = json!(null);
            assert!(requested.check(&policy).is_err(), "{path}");
            assert!(requested.prove(&policy).is_err(), "{path}");
        }
        assert!(live.lock().unwrap().writes.is_empty());
        let (_, receipt) = app
            .apply_saved(&approval, approval.digest(), true)
            .await
            .unwrap();
        approval.prove_receipt(&receipt).unwrap();
        assert_eq!(receipt.effects.len(), 1);
        app.destroy(&options).await.unwrap();
    }

    #[test]
    fn release_checks_the_manifest_against_the_actual_handler() {
        let modules = built();
        let package = Package {
            modules: Artifact::from_path(modules.path()).unwrap(),
            assets: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        Release::save(&release, "prod", &demo().site, &package).unwrap();
        let path = release.join("release.json");
        let text = fs::read_to_string(&path).unwrap();
        for change in [
            text.replace("FLAG=bool", "FLAG=String"),
            text.replace("::App", "::Other"),
            text.replace(
                r#""FLAG":"#,
                r#""FLAG":{"type":"plain_text","text":"true"},"FLAG":"#,
            ),
            text.replace("false", "invalid-bool"),
            text.replace(
                r#""FLAG":"#,
                r#""EXTRA":{"type":"plain_text","text":"true"},"FLAG":"#,
            ),
            text.replace(r#""FLAG":"#, r#""OTHER":"#),
        ] {
            assert_ne!(change, text);
            fs::write(&path, change).unwrap();
            assert!(Release::load(&release, "demo", HOST).is_err());
        }
        let mut manifest: serde_json::Value = serde_json::from_str(&text).unwrap();
        manifest["site"]["bindings"] = serde_json::json!({});
        fs::write(&path, manifest.to_string()).unwrap();
        assert!(Release::load(&release, "demo", HOST).is_err());
        // Even editing both the host schema and its values cannot erase
        // the field the Wasm handler reads.
        manifest["site"]["contract"] = contract().replace("FLAG=bool\n", "").into();
        fs::write(&path, manifest.to_string()).unwrap();
        assert!(Release::load(&release, "demo", HOST).is_err());
    }

    /// The publisher reads what the module wants from the module's own
    /// record, not from what its build wrote beside it: a module that
    /// wants a binding the reviewed plan lacks is refused.
    #[test]
    fn a_release_whose_module_wants_an_unreviewed_binding_is_refused() {
        let modules = bundle();
        let own = String::from_utf8_lossy(&crate::build::evidence(
            &<App as spelter::Bindings<Worker>>::CONTRACT,
        ))
        .into_owned();
        let handler = demo().site.record.keys().next().unwrap().clone();
        // The record the derive writes for App, with one field more.
        let wants_more = format!(
            "{handler}\nflag=crate :: vars :: Var < Flag >\nsecret=crate :: vars :: Var < Flag >\n\0"
        );
        assert!(own.contains(&format!("{handler}\n")), "{own:?}");
        fs::write(
            modules.path().join("index_bg.wasm"),
            crate::build::record_module(&wants_more),
        )
        .unwrap();
        let package = Package {
            modules: Artifact::from_path(modules.path()).unwrap(),
            assets: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        Release::save(&release, "prod", &demo().site, &package).unwrap();
        let error = Release::load(&release, "demo", HOST).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("secret: crate :: vars :: Var < Flag >"),
            "{error}"
        );

        // The module the reviewed plan describes is accepted.
        let modules = built();
        let package = Package {
            modules: Artifact::from_path(modules.path()).unwrap(),
            assets: None,
        };
        let accepted = dir.path().join("accepted");
        Release::save(&accepted, "prod", &demo().site, &package).unwrap();
        Release::load(&accepted, "demo", HOST).unwrap();
    }

    #[test]
    #[ignore = "runs the Lean policy. Use scripts/check proof"]
    fn verification_receipt_binds_the_input_to_the_exact_checker_and_modules() {
        let modules = built();
        let package = Package {
            modules: Artifact::from_path(modules.path()).unwrap(),
            assets: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release");
        Release::save(&path, "prod", &demo().site, &package).unwrap();
        let release = Release::load(&path, "demo", HOST).unwrap();
        let receipt = release.verify().unwrap();
        assert_eq!(receipt["modules"], package.modules.digest);
        assert_eq!(receipt["policy"], Artifact::content_digest(proof::CHECKER));
        assert_eq!(receipt["input"]["required"], receipt["input"]["declared"]);
        assert_eq!(receipt["input"]["variables"], serde_json::json!(["FLAG"]));
        assert!(!receipt.to_string().contains("false"));
    }

    #[tokio::test]
    #[ignore = "runs the Lean policy. Use scripts/check proof"]
    async fn a_production_release_only_updates_an_existing_worker_and_is_repeatable() {
        let (server, live) = mock_cloud().await;
        let cloud = Cloudflare::mock(server.uri());
        let state = MemoryState::new();
        let modules = built();
        let assets = tempfile::tempdir().unwrap();
        fs::create_dir(assets.path().join("pkg")).unwrap();
        fs::write(assets.path().join("pkg/browser.wasm"), b"\0asm").unwrap();
        let site = demo().cpu_ms(20).subrequests(8).site;
        let package = || Package {
            modules: Artifact::from_path(modules.path()).unwrap(),
            assets: Some(Artifact::from_path(assets.path()).unwrap()),
        };
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("site");
        Release::save(&release, "prod", &site, &package()).unwrap();
        let publish = |account: &'static str| {
            Release::load(&release, "demo", HOST).unwrap().publish(
                cloud.clone(),
                state.clone(),
                account,
            )
        };
        assert!(publish(ACCOUNT).await.is_err());
        assert!(live.lock().unwrap().writes.is_empty());
        fs::write(
            modules.path().join("index.js"),
            "export default { /* old */ };",
        )
        .unwrap();
        let app = site.app(
            cloud.clone(),
            Some(state.clone()),
            Source::Pinned(package()),
        );
        let opts = Options::stage("prod");
        // The server simulates a lost reply when attaching the domain.
        assert!(app.deploy(&opts).await.is_err());
        app.deploy(&opts).await.unwrap();
        live.lock().unwrap().writes.clear();
        server.reset().await;
        let handler = live.clone();
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(move |req: &wiremock::Request| {
                assert!(!req.url.path().contains("/domains"));
                handler.lock().unwrap().respond(req)
            })
            .mount(&server)
            .await;
        assert!(publish("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").await.is_err());
        assert!(live.lock().unwrap().writes.is_empty());
        // The locked plan still describes a code-only update. An independent
        // change to the live URL settings must stop the actual upload, including
        // creation of the asset upload session, without silently repairing it.
        live.lock().unwrap().public_dev_url = true;
        let error = publish(ACCOUNT).await.err().unwrap();
        assert!(
            error
                .to_string()
                .contains("refused this production Worker upload"),
            "{error}"
        );
        assert!(live.lock().unwrap().writes.is_empty());
        live.lock().unwrap().public_dev_url = false;
        let result = publish(ACCOUNT).await.unwrap();
        assert_eq!(result.action("Site"), Some(Action::Update));
        assert_eq!(result.action("Apex"), Some(Action::Noop));
        live.lock().unwrap().writes.clear();
        assert_eq!(
            publish(ACCOUNT).await.unwrap().action("Site"),
            Some(Action::Noop)
        );
        assert!(live.lock().unwrap().writes.is_empty());

        // Simulate a stage previously managed through the full SDK. A release
        // must never clear its lifecycle policy, even on a resource no-op.
        use spelter::StateStore;
        let rows = state.list("demo", "prod").await.unwrap();
        for row in rows {
            let changed = spelter_core::step(
                Some(&row),
                spelter_core::Transition::Record {
                    recorded: row.recorded(),
                    inputs: row.current().inputs().clone(),
                    upstream: row.current().upstream().to_vec(),
                    on_removal: if row.id() == "Site" {
                        spelter_core::OnRemoval::Retain
                    } else {
                        spelter_core::OnRemoval::Delete
                    },
                    protect: row.id() == "Apex",
                },
            )
            .unwrap()
            .unwrap();
            state
                .lock("demo", "prod")
                .await
                .unwrap()
                .put(&changed)
                .await
                .unwrap();
            let refusal = publish(ACCOUNT)
                .await
                .expect_err("changed lifecycle policy");
            assert!(
                refusal
                    .to_string()
                    .contains("refused this production Worker plan"),
                "{refusal}"
            );
            let saved = state.list("demo", "prod").await.unwrap();
            assert!(
                saved.contains(&changed),
                "changed the preexisting lifecycle policy"
            );
            state
                .lock("demo", "prod")
                .await
                .unwrap()
                .put(&row)
                .await
                .unwrap();
        }
        assert!(live.lock().unwrap().writes.is_empty());
    }
}
