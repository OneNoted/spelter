//! A small default composition of the ordinary WorkerScript and CustomDomain
//! resources. One site owns the apex only on prod. A release uses the same
//! composition with already-built, verified artifacts.
use std::collections::BTreeMap;
use std::process::{ExitCode, Termination};

use crate::contract::Contract;
use serde::{Deserialize, Serialize};
use spelter::{App, Error, Input, Outputs, Phase, ResourceExt, Scope, Stack, outputs};
use spelter_worker::{Binding, Worker};

use super::{Cloudflare, D1State, WorkerBuild, WorkerScript, Zone, build::Package};

mod proof;
mod release;
pub(super) use proof::Permit;
pub use release::Release;

/// A Rust Worker with a production domain and optional shared D1 state.
///
/// ```no_run
/// use spelter_cloudflare::Website;
/// #[derive(spelter_worker::Worker)]
/// struct Blog { show_dates: bool }
/// fn main() -> Website {
///     Website::new("blog", "example.org", Blog { show_dates: true })
///         .state_d1("blog-state")
///         .assets("public")
/// }
/// ```
///
/// ```compile_fail
/// use spelter_cloudflare::Website;
/// // A website always requires a handler, even if it has no bindings.
/// let site = Website::new("blog", "example.org");
/// ```
pub struct Website {
    site: Site,
    build: WorkerBuild,
    database: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Site {
    stack: String,
    domain: String,
    compatibility_date: String,
    contract: String,
    #[serde(deserialize_with = "unique_bindings")]
    bindings: BTreeMap<String, Binding>,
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

impl Website {
    /// The stack name doubles as the production Worker name. The domain
    /// must be the apex of an existing Cloudflare zone.
    pub fn new<W: Worker>(stack: &str, domain: &str, worker: W) -> Self {
        Self {
            site: Site {
                stack: stack.into(),
                domain: domain.into(),
                compatibility_date: "2026-10-01".into(),
                contract: W::CONTRACT.into(),
                bindings: worker.into_bindings(),
                cpu_ms: None,
                subrequests: None,
            },
            build: WorkerBuild::rust().cwd(W::SOURCE.directory),
            database: None,
        }
    }

    /// Keep state in an existing database in the domain's account.
    pub fn state_d1(mut self, name: &str) -> Self {
        self.database = Some(name.into());
        self
    }

    /// Override the default Rust build, including the directory it runs in.
    pub fn build(mut self, build: WorkerBuild) -> Self {
        self.build = build;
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
            .map(|db| D1State::new(cloud.clone(), &self.site.domain, db));
        let source = Source::Build(self.build.clone());
        self.site
            .clone()
            .app(cloud, state, source)
            .on_build(move |stage, out| {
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
    fn script(&self, zone: &Zone, name: &str, site: &Site) -> WorkerScript {
        let date = &site.compatibility_date;
        match self {
            Self::Build(build) => {
                let expected = site.clone();
                build
                    .clone()
                    .script_checked("Site", &zone.account_id, name, date, move |modules| {
                        expected.check(modules).map(|_| ())
                    })
            }
            Self::Pinned(package) => {
                let script = WorkerScript::new(
                    "Site",
                    &zone.account_id,
                    name,
                    package.modules.clone(),
                    date,
                );
                match &package.assets {
                    Some(assets) => script.assets(assets.clone()),
                    None => script,
                }
            }
        }
    }
}

impl Site {
    fn check(&self, modules: &spelter::Artifact) -> spelter::Result<(Contract, Contract)> {
        self.check_contract(Contract::read(modules)?)
    }

    fn check_contract(&self, required: Contract) -> spelter::Result<(Contract, Contract)> {
        let declared = Contract::parse(&self.contract)?;
        required.check(&declared)?;
        declared.validate(&self.bindings)?;
        Ok((required, declared))
    }

    fn worker_name(&self, stage: &str) -> String {
        if stage == "prod" {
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

    fn local(&self, cx: &Scope, source: &Source) -> spelter::Result<Outputs> {
        let Source::Build(build) = source else {
            return Err(Error::invalid(
                "a pinned production release cannot run in dev",
            ));
        };
        let (vars, resources) = super::split_bindings(self.bindings.clone());
        if !resources.is_empty() {
            return Err(Error::invalid(
                "dev cannot use production resource bindings",
            ));
        }
        let expected = self.clone();
        let package = build
            .clone()
            .local()
            .output(move |modules| expected.check(modules).map(drop));
        let bundle = package.map(|p| p.modules);
        let mut script = crate::Worker::new("Site", bundle, &self.compatibility_date).vars(vars);
        if build.has_assets() {
            script = script.assets(package.try_map(|p| {
                p.assets
                    .ok_or_else(|| Error::invalid("missing Worker assets"))
            }));
        }
        if let Some(ms) = self.cpu_ms {
            script = script.cpu_ms(ms);
        }
        if let Some(count) = self.subrequests {
            script = script.subrequests(count);
        }
        let worker = cx.local().add(script);
        Ok(outputs! { configs: Input::list([&worker.config]) })
    }

    fn app(
        self,
        cloud: Cloudflare,
        state: Option<impl spelter::StateStore>,
        source: Source,
    ) -> App {
        let zone = cloud.zone(&self.domain);
        let mut stack = Stack::new(&self.stack).provide(cloud);
        if let Some(state) = state {
            stack = stack.state(state);
        }
        stack.program(move |cx| {
            if cx.phase() == &Phase::Dev {
                return std::future::ready(self.local(&cx, &source));
            }
            let name = self.worker_name(cx.stage());
            let mut script = source
                .script(&zone, &name, &self)
                .with_bindings(self.bindings.clone());
            if let Some(ms) = self.cpu_ms {
                script = script.cpu_ms(ms);
            }
            if let Some(count) = self.subrequests {
                script = script.subrequests(count);
            }
            let worker = cx.add(script.adopt_if(false));
            let mut out = outputs! { worker: name, version: worker.version, digest: worker.digest };
            if cx.stage() == "prod" {
                let apex = cx.add(zone.apex("Apex", &worker).adopt_if(false));
                out = out.with("url", &apex.url);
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

    #[derive(Worker)]
    struct App {
        flag: bool,
    }

    fn demo() -> Website {
        Website::new("demo", HOST, App { flag: false })
    }

    fn built() -> tempfile::TempDir {
        let modules = bundle();
        fs::write(
            modules.path().join("index_bg.wasm"),
            crate::contract::module(&[App::CONTRACT]),
        )
        .unwrap();
        modules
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

    #[test]
    fn releases_are_data_only_and_reject_wrong_targets_and_changed_files() {
        let mut site = demo().site;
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
        assert!(!text.contains(modules.path().to_str().unwrap()));
        fs::write(&meta, text.replacen('{', r#"{"command":"unexpected","#, 1)).unwrap();
        assert!(Release::load(&path, "demo", HOST).is_err());
        fs::write(&meta, &text).unwrap();
        fs::write(path.join("modules/index.js"), "tampered").unwrap();
        assert!(Release::load(&path, "demo", HOST).is_err());

        let preview = dir.path().join("preview");
        Release::save(&preview, "preview", &site, &package).unwrap();
        assert!(Release::load(&preview, "demo", HOST).is_err());
        let added = dir.path().join("grants");
        site.bindings.insert(
            "DB".to_owned(),
            Binding::D1 {
                id: "another".to_owned(),
            },
        );
        Release::save(&added, "prod", &site, &package).unwrap();
        assert!(Release::load(&added, "demo", HOST).is_err());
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
        manifest["site"]["contract"] = App::CONTRACT.replace("FLAG=bool\n", "").into();
        fs::write(&path, manifest.to_string()).unwrap();
        assert!(Release::load(&release, "demo", HOST).is_err());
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
    }
}
