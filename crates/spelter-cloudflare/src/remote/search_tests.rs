use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use spelter::prelude::*;
use spelter::{Action, MemoryState, Options};

use super::simulator::{self, ACCOUNT, Account};
use crate::Cloudflare;
use crate::ai::{FieldType, IndexBy, SearchInstance};

const INSTANCES: &str = "ai-search/namespaces/default/instances";

type Declared = fn() -> SearchInstance;

struct Project {
    server: wiremock::MockServer,
    account: Arc<Mutex<Account>>,
    state: MemoryState,
}

impl Project {
    async fn new() -> Self {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        Project {
            server,
            account,
            state,
        }
    }

    fn app(&self, declare: Declared) -> App {
        Stack::new("web")
            .provide(Cloudflare::mock(self.server.uri()).account(ACCOUNT))
            .state(self.state.clone())
            .program(move |cx| async move {
                let help = cx.add(declare());
                Ok(outputs! { name: help.name })
            })
    }

    async fn deploy(&self, declare: Declared) -> Result<String> {
        let deployed = self.app(declare).deploy(&Options::stage("prod")).await?;
        deployed.output("name")
    }

    async fn plan(&self, declare: Declared) -> Result<(Action, String)> {
        let plan = self.app(declare).plan(&Options::stage("prod")).await?;
        Ok((plan.change("Help").unwrap().action, plan.render(false)))
    }

    fn account(&self) -> std::sync::MutexGuard<'_, Account> {
        self.account.lock().unwrap()
    }

    fn instances(&self) -> Vec<Value> {
        let account = self.account();
        account.plain.get(INSTANCES).cloned().unwrap_or_default()
    }
}

fn help() -> SearchInstance {
    SearchInstance::new("Help")
}

fn fixed() -> SearchInstance {
    help().name("help-center")
}

#[tokio::test]
async fn an_instance_is_made_once_and_changed_in_place() {
    let project = Project::new().await;
    project.account().lose_next_create = true;
    project.deploy(help).await.unwrap_err();
    let name = project.deploy(help).await.unwrap();
    let made = project.instances();
    assert!(made.len() == 1 && made[0]["id"] == name, "{made:?}");
    assert_eq!(project.plan(help).await.unwrap().0, Action::Noop);
    let options = Options::stage("prod");
    let state = project.app(help).export_state(&options).await.unwrap();
    let state = serde_json::to_string(&state).unwrap();
    assert!(
        state.contains(&name) && !state.contains("someone"),
        "{state}"
    );
    project.account().plain.get_mut(INSTANCES).unwrap()[0]["reranking"] = json!(true);
    let drift = project.app(help).drift(&options).await.unwrap();
    assert_eq!(drift.resources["Help"], spelter::Drift::Changed);
    let force = Options {
        force: true,
        ..options.clone()
    };
    let plan = project.app(help).plan(&force).await.unwrap().render(false);
    assert!(plan.contains("reranking is true on Cloudflare"), "{plan}");
    let said = format!("{plan}{}", serde_json::to_string(&drift).unwrap());
    assert!(!said.contains("someone"), "{said}");
    project.app(help).deploy(&force).await.unwrap();
    assert_eq!(project.instances()[0]["reranking"], false);

    let changed = || {
        help()
            .chunk_size(512u32)
            .index_by(IndexBy::Meaning)
            .metadata([("team", FieldType::Text)])
    };
    let (action, said) = project.plan(changed).await.unwrap();
    assert_eq!(action, Action::Update);
    assert!(said.contains("indexes every file again"), "{said}");
    assert_eq!(project.deploy(changed).await.unwrap(), name);
    let now = project.instances();
    assert_eq!(now[0]["chunk_size"], 512);
    let method = json!({"vector": true, "keyword": false});
    assert_eq!(now[0]["index_method"], method);
    let fields = json!([{"field_name": "team", "data_type": "text"}]);
    assert_eq!(now[0]["custom_metadata"], fields);
    assert_eq!(project.plan(changed).await.unwrap().0, Action::Noop);

    let kept = project.plan(help).await.unwrap_err().to_string();
    assert!(kept.contains("no longer declares chunk_size"), "{kept}");
    let smaller = || help().chunk_size(256u32);
    let (_, said) = project.plan(smaller).await.unwrap();
    assert!(said.contains("indexes every file again"), "{said}");
    project.deploy(smaller).await.unwrap();
    let now = project.instances();
    assert_eq!(now[0]["custom_metadata"], json!([]));
    let both = json!({"vector": true, "keyword": true});
    assert_eq!(now[0]["index_method"], both);
    let (_, said) = project.plan(|| help().chunk_size(128u32)).await.unwrap();
    assert!(said.contains("keep their passages"), "{said}");
    project.app(smaller).destroy(&options).await.unwrap();
    assert!(project.instances().is_empty());
}

#[tokio::test]
async fn a_website_of_another_account_is_refused_in_words() {
    let project = Project::new().await;
    let refused = project.deploy(|| help().website("example.com")).await;
    let refused = refused.unwrap_err().to_string();
    assert!(
        refused.contains("has to be on the same account"),
        "{refused}"
    );
    assert!(refused.contains("7103"), "{refused}");
}

#[tokio::test]
async fn a_website_is_read_by_its_patterns() {
    let docs = || {
        help()
            .website("https://docs.example.com/")
            .exclude(["**/old/**"])
    };
    let project = Project::new().await;
    let name = project.deploy(docs).await.unwrap();
    let made = &project.instances()[0];
    assert_eq!(made["type"], "web-crawler");
    assert_eq!(made["source"], "https://docs.example.com");
    let pages = json!({"include_items": [], "exclude_items": ["**/old/**"]});
    assert_eq!(made["source_params"], pages);
    assert_eq!(project.plan(docs).await.unwrap().0, Action::Noop);

    let every = || help().website("docs.example.com");
    let hourly = || {
        help()
            .website("https://docs.example.com/")
            .sync_interval(3600u32)
    };
    project.deploy(hourly).await.unwrap();
    let now = &project.instances()[0];
    assert_eq!(
        (&now["id"], &now["sync_interval"]),
        (&json!(name), &json!(3600))
    );
    assert_eq!(now["source_params"]["exclude_items"], json!([]));

    project.account().plain.get_mut(INSTANCES).unwrap()[0]["source_params"] =
        json!({"include_items": null, "web_crawler": {"parse_type": "sitemap"}});
    assert_eq!(project.plan(hourly).await.unwrap().0, Action::Noop);
    let (action, said) = project.plan(every).await.unwrap();
    assert_eq!(action, Action::Replace);
    assert!(said.contains("every file uploaded to it"), "{said}");
}

#[tokio::test]
async fn another_embedding_model_replaces_and_a_fixed_name_stays() {
    let project = Project::new().await;
    let generated: [Declared; 2] = [help, || help().embedding_model("@cf/baai/bge-m3")];
    let named: [Declared; 2] = [fixed, || fixed().embedding_model("@cf/baai/bge-m3")];
    for ([before, after], stays) in [(generated, false), (named, true)] {
        let first = project.deploy(before).await.unwrap();
        let (action, said) = project.plan(after).await.unwrap();
        assert_eq!(action, Action::Replace);
        assert!(said.contains("every file uploaded to it"), "{said}");
        let second = project.deploy(after).await.unwrap();
        assert_eq!(first == second, stays);
        let now = project.instances();
        assert!(now.len() == 1 && now[0]["id"] == second, "{now:?}");
        assert_eq!(now[0]["embedding_model"], "@cf/baai/bge-m3");
        assert_eq!(project.plan(after).await.unwrap().0, Action::Noop);

        let options = Options::stage("prod");
        project.account().search_changing = true;
        project.app(after).destroy(&options).await.unwrap();
        project.deploy(after).await.unwrap();
        project.app(after).destroy(&options).await.unwrap();
        assert!(project.instances().is_empty());
    }
}

#[tokio::test]
async fn an_instance_of_somebody_else_is_not_taken() {
    let project = Project::new().await;
    project.account().keep_search("help-center");
    let refused = project.plan(fixed).await.unwrap_err().to_string();
    assert!(refused.contains("--adopt"), "{refused}");
    let adopting = Options {
        adopt: true,
        ..Options::stage("prod")
    };
    project.app(fixed).deploy(&adopting).await.unwrap();
    assert_eq!(project.plan(fixed).await.unwrap().0, Action::Noop);

    project.account().plain.remove(INSTANCES);
    project.account().keep_search("help-center");
    let changed = || fixed().chunk_size(512u32);
    let refused = project.deploy(changed).await.unwrap_err().to_string();
    assert!(refused.contains("another is in its place"), "{refused}");
    assert_eq!(project.instances()[0]["chunk_size"], 1024);
}

#[tokio::test]
async fn what_cloudflare_would_not_take_is_refused_before_anything_is_made() {
    let project = Project::new().await;
    let cases: [(Declared, &str); 8] = [
        (|| help().name("Help"), "not one Cloudflare takes"),
        (|| help().name("help--center"), "not one Cloudflare takes"),
        (|| help().include(["**/a"]), "Give it a .website"),
        (
            || help().website("a.example.com").sync_interval(60u32),
            "every 60 seconds",
        ),
        (|| help().chunk_size(10u32), "at least 64 tokens"),
        (|| help().chunk_overlap(31u32), "at most 30 percent"),
        (
            || help().metadata([("Team", FieldType::Text)]),
            "in lowercase",
        ),
        (|| help().metadata([("file", FieldType::Text)]), "none of"),
    ];
    for (declare, said) in cases {
        let refused = project.deploy(declare).await.unwrap_err().to_string();
        assert!(refused.contains(said), "{refused}");
    }
    assert!(project.instances().is_empty());
}
