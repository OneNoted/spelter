//! A small default composition of the ordinary WorkerScript and CustomDomain
//! resources. One site owns the apex only on prod. A release uses the same
//! composition with already-built, verified artifacts.
use std::collections::BTreeMap;
use std::process::{ExitCode, Termination};

use serde::{Deserialize, Serialize};
use spelter::{App, ResourceExt, Stack, outputs};
use spelter_worker::{Binding, WorkerBindings};

use super::{Cloudflare, D1State, WorkerBuild, WorkerScript, Zone, build::Package};

mod release;
pub use release::Release;

/// A Rust Worker with a production domain and optional shared D1 state.
///
/// ```no_run
/// use spelter_cloudflare::{Website, WorkerBuild};
/// fn main() -> Website {
///     Website::new("blog", "example.org")
///         .state_d1("blog-state")
///         .build(WorkerBuild::rust().assets("public"))
/// }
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
    bindings: BTreeMap<String, Binding>,
    cpu_ms: Option<u32>,
    subrequests: Option<u32>,
}

impl Website {
    /// The stack name doubles as the production Worker name. The domain
    /// must be the apex of an existing Cloudflare zone.
    pub fn new(stack: &str, domain: &str) -> Self {
        Self {
            site: Site {
                stack: stack.into(),
                domain: domain.into(),
                compatibility_date: "2026-10-01".into(),
                bindings: BTreeMap::new(),
                cpu_ms: None,
                subrequests: None,
            },
            build: WorkerBuild::rust(),
            database: None,
        }
    }

    /// Keep state in an existing database in the domain's account.
    pub fn state_d1(mut self, name: &str) -> Self {
        self.database = Some(name.into());
        self
    }

    pub fn build(mut self, build: WorkerBuild) -> Self {
        self.build = build;
        self
    }

    pub fn compatibility_date(mut self, date: &str) -> Self {
        self.site.compatibility_date = date.into();
        self
    }

    pub fn bindings(mut self, bindings: impl WorkerBindings) -> Self {
        self.site.bindings = bindings.into_bindings();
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
                let package = self.build.prepare()?;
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
    fn script(&self, zone: &Zone, name: &str, date: &str) -> WorkerScript {
        match self {
            Self::Build(build) => build.clone().script("Site", &zone.account_id, name, date),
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
            let name = self.worker_name(cx.stage());
            let mut script = source
                .script(&zone, &name, &self.compatibility_date)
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
            async move { Ok(out) }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::tests::{ACCOUNT, HOST, bundle, mock_cloud};
    use spelter::{Action, Artifact, MemoryState, Options};
    use std::fs;

    #[test]
    fn names_for_distinct_previews_do_not_collide_after_normalization() {
        let site = Website::new("demo", HOST).site;
        assert_eq!(site.worker_name("prod"), "demo");
        assert_eq!(site.worker_name("feature-1"), "demo-feature-1");
        assert_ne!(site.worker_name("feature-1"), site.worker_name("feature_1"));
        assert_ne!(site.worker_name("feature-1"), site.worker_name("Feature-1"));
        assert!(site.worker_name(&"a".repeat(75)).len() <= 63);
    }

    #[tokio::test]
    async fn graph_is_available_without_credentials_or_build_tools() {
        let app = Website::new("demo", HOST)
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
        let mut site = Website::new("demo", HOST).site;
        let modules = bundle();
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

    #[tokio::test]
    async fn a_production_release_only_updates_an_existing_worker_and_is_repeatable() {
        let (server, live) = mock_cloud().await;
        let cloud = Cloudflare::mock(server.uri());
        let state = MemoryState::new();
        let modules = bundle();
        let assets = tempfile::tempdir().unwrap();
        fs::create_dir(assets.path().join("pkg")).unwrap();
        fs::write(assets.path().join("pkg/browser.wasm"), b"\0asm").unwrap();
        let mut site = Website::new("demo", HOST).cpu_ms(20).subrequests(8).site;
        site.bindings.insert(
            "FLAG".into(),
            Binding::PlainText {
                text: "false".into(),
            },
        );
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
