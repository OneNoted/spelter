//! The example's stack, planned, deployed and destroyed against a
//! simulated Cloudflare account. Nothing here reaches Cloudflare.

use serde_json::json;
use spelter::{Action, MemoryState, Options, Stack};
use spelter_cloudflare::Cloudflare;
use spelter_cloudflare::simulator::{self, ACCOUNT};

#[tokio::test]
async fn the_edge_stack_deploys_both_workers_and_what_they_are_given() {
    // SAFETY: the only test in this binary; nothing else reads the
    // environment while it is set.
    unsafe { std::env::set_var("SPELTER_WORKER_BIN", "edge-notes") };
    let (server, account) = simulator::account().await;
    account.lock().unwrap().subdomain = Some("team".into());
    let state = MemoryState::new();
    let app = || {
        Stack::new("edge-notes")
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
                ("NOTES", "kv_namespace"),
                ("RECEIPTS", "kv_namespace"),
                ("SPELTER_FUNCTION", "plain_text"),
                ("SPELTER_QUEUES", "plain_text"),
                ("SPELTER_STAGE", "plain_text"),
            ]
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
    assert!(app().plan(&options).await.unwrap().is_noop());
    let writes = account.lock().unwrap().writes.len();
    app().deploy(&options).await.unwrap();
    assert_eq!(
        account.lock().unwrap().writes.len(),
        writes,
        "an unchanged deploy wrote"
    );

    app().destroy(&options).await.unwrap();
    let account = account.lock().unwrap();
    assert!(account.scripts.is_empty() && account.kv.is_empty() && account.queues.is_empty());
    assert!(account.consumers.is_empty() && account.buckets.is_empty());
    // Nothing is left, and nothing the program did not declare was made.
    assert!(account.databases.is_empty());
}
