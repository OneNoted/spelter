use serde_json::json;
use spelter::{Action, MemoryState, Options, Stack};
use spelter_cloudflare::Cloudflare;
use spelter_cloudflare::simulator::{self, ACCOUNT};

const CANARY: &str = "edge-write-token-canary-3b9f1d";
const ROTATED: &str = "edge-write-token-rotated-8c2e4a";

async fn everything_recorded(app: &spelter::App, options: &Options) -> String {
    let rows = app.resources(options).await.unwrap();
    let outputs = app.outputs(options).await.unwrap();
    let document = app.document(options).await.unwrap();
    format!(
        "{} {} {}",
        serde_json::to_string(&rows).unwrap(),
        serde_json::to_string(&outputs).unwrap(),
        document.write()
    )
}

fn public_part(metadata: &serde_json::Value) -> serde_json::Value {
    let mut metadata = metadata.clone();
    for binding in metadata["bindings"].as_array_mut().unwrap() {
        if binding["type"] == "secret_text" {
            binding.as_object_mut().unwrap().remove("text");
        }
    }
    metadata
}

#[tokio::test]
#[ignore = "scripts/check edge"]
async fn the_edge_stack_deploys_both_workers_and_what_they_are_given() {
    let mut passphrase = [0; 32];
    getrandom::fill(&mut passphrase).unwrap();
    // SAFETY: the only test in this binary; nothing else reads the
    // environment while it is set.
    unsafe {
        std::env::set_var("SPELTER_WORKER_BIN", "edge-notes");
        std::env::set_var("EDGE_WRITE_TOKEN", CANARY);
        std::env::set_var("STATE_PASSPHRASE", format!("{:x?}", passphrase));
    }
    let (server, account) = simulator::account().await;
    account.lock().unwrap().subdomain = Some("team".into());
    let state = MemoryState::new();
    let app = || {
        Stack::new("edge-notes")
            .state_passphrase_env("STATE_PASSPHRASE")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(edge_notes::stack)
    };
    let options = Options::stage("prod");
    let plan = app().plan(&options).await.unwrap();
    for id in [
        "Notes",
        "Receipts",
        "Changes",
        "Archive",
        "History",
        "Api",
        "ApiChangesConsumer",
        "Gateway",
        "Watch",
    ] {
        assert_eq!(plan.change(id).unwrap().action, Action::Create, "{id}");
    }
    assert!(account.lock().unwrap().writes.is_empty(), "planning wrote");
    let rendered = plan.to_string();
    assert!(!rendered.contains(CANARY), "{rendered}");

    let deployed = app().deploy(&options).await.unwrap();
    let url: Option<String> = deployed.output("url").unwrap();
    assert!(url.unwrap().ends_with(".team.workers.dev"));
    {
        let account = account.lock().unwrap();
        assert_eq!(account.kv.len(), 2);
        assert_eq!(account.queues.len(), 1);
        assert_eq!(account.buckets.len(), 1);
        assert_eq!(account.databases.len(), 1);
        assert_eq!(account.scripts.len(), 3);
        let (queue, _) = account.queues.iter().next().unwrap();
        let (api, script) = account
            .scripts
            .iter()
            .find(|(name, _)| name.contains("-api-"))
            .unwrap();
        assert!(script.modules.contains(&"index_bg.wasm".to_owned()));
        assert!(!script.workers_dev, "the API must stay private");
        let names: Vec<_> = script.metadata["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| (b["name"].as_str().unwrap(), b["type"].as_str().unwrap()))
            .collect();
        assert_eq!(
            names,
            [
                ("ARCHIVE", "r2_bucket"),
                ("CHANGES", "queue"),
                ("HISTORY", "d1"),
                ("MAX_NOTE_BYTES", "plain_text"),
                ("NOTES", "kv_namespace"),
                ("PUBLISH", "workflow"),
                ("RECEIPTS", "kv_namespace"),
                ("SPELTER_BUILD", "plain_text"),
                ("SPELTER_FUNCTION", "plain_text"),
                ("SPELTER_QUEUES", "plain_text"),
                ("SPELTER_SCHEMAS", "plain_text"),
                ("SPELTER_STAGE", "plain_text"),
                ("VISITS", "durable_object_namespace"),
                ("WRITE_TOKEN", "secret_text"),
            ]
        );
        let uploaded = script.uploaded();
        let binding = |name: &str| {
            uploaded["bindings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["name"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(binding("MAX_NOTE_BYTES")["text"], "4096");
        assert_eq!(
            binding("WRITE_TOKEN"),
            json!({"name": "WRITE_TOKEN", "type": "secret_text", "text": CANARY})
        );
        assert!(!public_part(&script.metadata).to_string().contains(CANARY));
        assert!(
            script.metadata.get("keep_bindings").is_none(),
            "a secret the program no longer declares must not be kept"
        );
        assert_eq!(&account.consumers[queue].script, api);
        assert_eq!(account.consumers[queue].settings, json!({"max_retries": 5}));
        assert_eq!(script.schedules, ["0 3 * * *"]);
        let watch = account.scripts.keys().find(|name| name.contains("-watch-"));
        assert_eq!(
            script.metadata["tail_consumers"],
            json!([{"service": watch.unwrap()}])
        );
        let (_, gateway) = account
            .scripts
            .iter()
            .find(|(name, _)| name.contains("-gateway-"))
            .unwrap();
        assert!(gateway.workers_dev);
        let service = gateway.metadata["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == "API")
            .unwrap();
        assert_eq!(service["type"], "service");
        assert_eq!(service["service"], json!(api));
        let notebook = gateway.metadata["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == "API_NOTEBOOK")
            .unwrap();
        assert_eq!(
            notebook,
            &json!({"name": "API_NOTEBOOK", "type": "service", "service": api, "entrypoint": "Notebook"})
        );
        let publish = format!("{api}-publish");
        let reached = gateway.metadata["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == "API_PUBLISH")
            .unwrap();
        assert_eq!(
            reached,
            &json!({"name": "API_PUBLISH", "type": "workflow", "workflow_name": publish, "class_name": "Publish", "script_name": api})
        );
        let registered = &account.workflows[&publish];
        assert_eq!(
            (&registered.class_name, &registered.script_name),
            (&"Publish".to_owned(), api)
        );
    }
    let recorded = everything_recorded(&app(), &options).await;
    assert!(
        !recorded.contains(CANARY),
        "state or the document holds the secret"
    );
    assert!(recorded.contains("EDGE_WRITE_TOKEN"));

    assert!(app().plan(&options).await.unwrap().is_noop());
    let writes = account.lock().unwrap().writes.len();
    app().deploy(&options).await.unwrap();
    assert_eq!(
        account.lock().unwrap().writes.len(),
        writes,
        "an unchanged deploy wrote"
    );

    let annotation = |account: &simulator::Account| {
        let (_, script) = account
            .scripts
            .iter()
            .find(|(name, _)| name.contains("-api-"))
            .unwrap();
        script.metadata["annotations"].clone()
    };
    let before = annotation(&account.lock().unwrap());
    // SAFETY: as above.
    unsafe { std::env::set_var("EDGE_WRITE_TOKEN", ROTATED) };
    let plan = app().plan(&options).await.unwrap();
    let rendered = plan.to_string();
    assert_eq!(
        plan.change("Api").unwrap().action,
        Action::Update,
        "{rendered}"
    );
    assert!(
        rendered.contains("~ is given a different token (Cloudflare.Secret)"),
        "{rendered}"
    );
    assert!(
        !rendered.contains(CANARY) && !rendered.contains(ROTATED),
        "{rendered}"
    );
    app().deploy(&options).await.unwrap();
    {
        let account = account.lock().unwrap();
        let (_, script) = account
            .scripts
            .iter()
            .find(|(name, _)| name.contains("-api-"))
            .unwrap();
        assert_eq!(
            script.secrets.get("WRITE_TOKEN").map(String::as_str),
            Some(ROTATED)
        );
        assert_eq!(annotation(&account), before);
    }
    let recorded = everything_recorded(&app(), &options).await;
    assert!(!recorded.contains(CANARY) && !recorded.contains(ROTATED));
    assert!(app().plan(&options).await.unwrap().is_noop());

    app().destroy(&options).await.unwrap();
    let account = account.lock().unwrap();
    assert!(account.scripts.is_empty() && account.kv.is_empty() && account.queues.is_empty());
    assert!(account.consumers.is_empty() && account.buckets.is_empty());
    assert!(account.databases.is_empty() && account.workflows.is_empty());
}
