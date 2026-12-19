//! The example's stack, planned, deployed and destroyed against a
//! simulated Cloudflare account. Nothing here reaches Cloudflare.

use serde_json::json;
use spelter::{Action, MemoryState, Options, Stack};
use spelter_cloudflare::Cloudflare;
use spelter_cloudflare::simulator::{self, ACCOUNT};

/// The write token while the test runs: a value that must reach the
/// upload and nothing else.
const CANARY: &str = "edge-write-token-canary-3b9f1d";
const ROTATED: &str = "edge-write-token-rotated-8c2e4a";

/// Everything Spelter keeps or shows about the stack: state's rows and
/// outputs, and the document a review reads.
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

/// The upload of a Worker, with the text of each secret binding left out:
/// what anyone who can read the Worker's settings could see of it.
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
    // The stack adds only the gateway: the rest comes with what it names.
    for id in [
        "Notes",
        "Receipts",
        "Changes",
        "Archive",
        "History",
        "Api",
        "ApiChangesConsumer",
        "Gateway",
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
        assert_eq!(account.scripts.len(), 2);
        let (queue, _) = account.queues.iter().next().unwrap();
        let (api, script) = account
            .scripts
            .iter()
            .find(|(name, _)| name.contains("-api-"))
            .unwrap();
        // Both Workers run the one module; Cloudflare tells each which it is.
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
                ("RECEIPTS", "kv_namespace"),
                ("SPELTER_FUNCTION", "plain_text"),
                ("SPELTER_QUEUES", "plain_text"),
                ("SPELTER_STAGE", "plain_text"),
                ("WRITE_TOKEN", "secret_text"),
            ]
        );
        // The variable is public text; the secret travels in the upload
        // alone, as a secret binding, and nowhere else in it.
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

    // A new value of the secret is an update of the API that says a secret
    // changed, and not to what. The deploy uploads it although nothing
    // else of the upload changed.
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
        // The digest Cloudflare keeps, and state with it, names the secret
        // and says nothing of its value: a new value leaves it as it was.
        assert_eq!(annotation(&account), before);
    }
    let recorded = everything_recorded(&app(), &options).await;
    assert!(!recorded.contains(CANARY) && !recorded.contains(ROTATED));
    assert!(app().plan(&options).await.unwrap().is_noop());

    app().destroy(&options).await.unwrap();
    let account = account.lock().unwrap();
    assert!(account.scripts.is_empty() && account.kv.is_empty() && account.queues.is_empty());
    assert!(account.consumers.is_empty() && account.buckets.is_empty());
    // Nothing is left, and nothing the program did not declare was made.
    assert!(account.databases.is_empty());
}
