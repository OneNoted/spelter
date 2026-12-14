use std::{
    fs,
    sync::{Arc, Mutex},
};

use super::*;
use spelter::{Drift, MemoryState, Options, prelude::*};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{any, method},
};

pub(super) const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ZONE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const DOMAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";
pub(super) const HOST: &str = "app.example.com";

fn ok(result: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"success":true,"result":result}))
}

fn missing() -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_json(json!({"success":false,"errors":[{"code":10007}]}))
}

pub(super) fn bundle() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("index.js"), "export default {};").unwrap();
    fs::write(dir.path().join("index_bg.wasm"), b"\0asm").unwrap();
    dir
}

#[derive(Default)]
pub(super) struct Cloud {
    metadata: Option<Value>,
    domain: Option<Value>,
    pub(super) writes: Vec<String>,
    take_name_during_upload: bool,
    lose_reservation_reply: bool,
    pub(super) public_dev_url: bool,
}

impl Cloud {
    pub(super) fn respond(&mut self, req: &Request) -> ResponseTemplate {
        if req.url.path() == "/zones" {
            return ok(json!([{"id":ZONE,"name":HOST,"status":"active","account":{"id":ACCOUNT}}]));
        }
        let path = req
            .url
            .path()
            .strip_prefix(&format!("/accounts/{ACCOUNT}/workers/"))
            .unwrap();
        let method = req.method.as_str();
        if method != "GET" {
            self.writes.push(format!("{method} {path}"));
        }
        let auth = req.headers["authorization"].to_str().unwrap();
        if path == "assets/upload" {
            assert_eq!(auth, "Bearer upload-session");
            assert_eq!(req.url.query(), Some("base64=true"));
            let body = String::from_utf8_lossy(&req.body);
            assert!(body.contains("application/wasm"));
            assert!(body.contains("AGFzbQ=="));
            if self.take_name_during_upload {
                self.metadata = Some(json!({"tags":["someone-else"],"annotations":{}}));
            }
            return ok(json!({"jwt":"completed-assets"}));
        }
        assert_eq!(auth, "Bearer test-credential");
        match (method, path) {
            ("POST", "workers") => {
                assert!(self.metadata.is_none());
                let worker: Value = req.body_json().unwrap();
                assert_eq!(worker["name"], "demo");
                assert_eq!(
                    worker["subdomain"],
                    json!({"enabled":false,"previews_enabled":false})
                );
                self.metadata = Some(worker);
                if self.lose_reservation_reply {
                    return ResponseTemplate::new(503);
                }
                ok(json!({}))
            }
            ("POST", "scripts/demo/assets-upload-session") => {
                assert!(self.metadata.is_some());
                let body: Value = req.body_json().unwrap();
                let file = &body["manifest"]["/pkg/browser.wasm"];
                assert_eq!(file["size"], 4);
                assert_eq!(file["hash"].as_str().unwrap().len(), 32);
                ok(json!({"jwt":"upload-session","buckets":[[file["hash"]]]}))
            }
            ("PUT", "scripts/demo") => {
                let body = String::from_utf8_lossy(&req.body);
                assert!(body.contains("application/javascript+module"));
                assert!(body.contains("application/wasm"));
                let metadata: Value = body
                    .lines()
                    .find_map(|line| serde_json::from_str(line).ok())
                    .unwrap();
                assert_eq!(metadata["assets"]["jwt"], "completed-assets");
                assert_eq!(
                    metadata["bindings"],
                    json!([{"name":"FLAG","type":"plain_text","text":"false"}])
                );
                assert_eq!(metadata["limits"], json!({"cpu_ms":20, "subrequests":8}));
                self.metadata = Some(metadata);
                ok(json!({}))
            }
            ("GET", "scripts/demo/script-settings") => match &self.metadata {
                Some(meta) => ok(json!({"tags":meta["tags"]})),
                None => missing(),
            },
            ("GET", "scripts/demo/deployments")
                if self.metadata.as_ref().unwrap().get("annotations").is_none() =>
            {
                ok(json!({"deployments":[]}))
            }
            ("GET", "scripts/demo/deployments") => ok(json!({
                "deployments":[{"versions":[{"percentage":100,"version_id":"ab12"}]}]
            })),
            ("GET", "scripts/demo/versions/ab12") => ok(json!({
                "annotations":self.metadata.as_ref().unwrap()["annotations"]
            })),
            ("POST" | "GET", "scripts/demo/subdomain") => {
                if method == "POST" {
                    assert_eq!(
                        req.body_json::<Value>().unwrap(),
                        json!({"enabled":false,"previews_enabled":false})
                    );
                    self.public_dev_url = false;
                }
                ok(json!({"enabled": self.public_dev_url,"previews_enabled":false}))
            }
            ("GET", "domains") => {
                assert!(matches!(
                    req.url.query(),
                    Some("hostname=app.example.com" | "service=demo")
                ));
                ok(json!(self.domain.as_slice()))
            }
            ("PUT", "domains") => {
                let mut domain: Value = req.body_json().unwrap();
                assert_eq!(domain["hostname"], HOST);
                assert_eq!(domain["service"], "demo");
                assert_eq!(domain["zone_id"], ZONE);
                domain["id"] = json!(DOMAIN);
                self.domain = Some(domain);
                // The binding exists but the client never received confirmation.
                ResponseTemplate::new(502)
            }
            ("DELETE", name) if name == format!("domains/{DOMAIN}") => {
                self.domain = None;
                ok(Value::Null)
            }
            ("DELETE", "scripts/demo") => {
                assert!(self.domain.is_none());
                self.metadata = None;
                ok(Value::Null)
            }
            _ => panic!("unexpected Cloudflare call {method} {path}"),
        }
    }
}

pub(super) async fn mock_cloud() -> (MockServer, Arc<Mutex<Cloud>>) {
    let server = MockServer::start().await;
    let cloud = Arc::new(Mutex::new(Cloud::default()));
    let handler = cloud.clone();
    Mock::given(any())
        .respond_with(move |req: &Request| handler.lock().unwrap().respond(req))
        .mount(&server)
        .await;
    (server, cloud)
}

async fn fixture() -> (MockServer, Arc<Mutex<Cloud>>, spelter::App) {
    let (server, cloud) = mock_cloud().await;
    let dir = bundle();
    let assets = tempfile::tempdir().unwrap();
    fs::create_dir(assets.path().join("pkg")).unwrap();
    fs::write(assets.path().join("pkg/browser.wasm"), b"\0asm").unwrap();
    let app = Stack::new("web")
        .state(MemoryState::new())
        .provide(Cloudflare::mock(server.uri()))
        .program(move |cx| {
            let code = Artifact::from_path(dir.path()).unwrap();
            let files = Artifact::from_path(assets.path()).unwrap();
            async move {
                let worker = cx.add(
                    WorkerScript::new("Worker", ACCOUNT, "demo", code, "2026-10-01")
                        .assets(files)
                        .cpu_ms(20u32)
                        .subrequests(8u32)
                        .vars([("FLAG", "false")]),
                );
                let site = cx.add(CustomDomain::new("Site", &worker.service, ZONE, HOST));
                Ok(outputs! { url:site.url, version:worker.version })
            }
        });
    (server, cloud, app)
}

#[cfg(unix)]
#[tokio::test]
async fn a_worker_build_follows_changes_in_the_code_and_ignores_checkout_paths() {
    let (server, cloud) = mock_cloud().await;
    let state = MemoryState::new();
    let opts = Options::stage("test");
    let checkout = || {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("source.js"), "export default {};").unwrap();
        fs::write(
            dir.path().join("build.sh"),
            r#"
            set -eu
            test -z "${CLOUDFLARE_API_TOKEN:-}"
            mkdir -p build assets/pkg
            cp source.js build/index.js
            printf '\000asm' > build/index_bg.wasm
            cp build/index_bg.wasm assets/pkg/browser.wasm
            echo ignored > build/package.json
            echo build >> runs
        "#,
        )
        .unwrap();
        let package = WorkerBuild::rust()
            .cwd(dir.path())
            .command("sh", ["build.sh"])
            .assets("assets");
        let app = Stack::new("web")
            .state(state.clone())
            .provide(Cloudflare::mock(server.uri()))
            .program(move |cx| {
                let worker = cx.add(
                    package
                        .clone()
                        .script("Worker", ACCOUNT, "demo", "2026-10-01")
                        .cpu_ms(20u32)
                        .subrequests(8u32)
                        .vars([("FLAG", "false")]),
                );
                async move { Ok(outputs! { digest:worker.digest }) }
            });
        (dir, app)
    };
    let (first, app) = checkout();
    app.document(&opts).await.unwrap();
    assert!(!first.path().join("runs").exists());
    app.deploy(&opts).await.unwrap();
    assert_eq!(
        fs::read_to_string(first.path().join("runs")).unwrap(),
        "build\n"
    );
    let writes = cloud.lock().unwrap().writes.len();
    assert!(writes > 0);
    drop(first);

    let (second, app) = checkout();
    assert!(app.plan(&opts).await.unwrap().is_noop());
    app.deploy(&opts).await.unwrap();
    let archive = serde_json::to_string(&app.export_state(&opts).await.unwrap()).unwrap();
    assert!(archive.contains(second.path().to_str().unwrap()));
    assert_eq!(cloud.lock().unwrap().writes.len(), writes);

    fs::write(
        second.path().join("source.js"),
        "export default { fetch() {} };",
    )
    .unwrap();
    let plan = app.plan(&opts).await.unwrap();
    assert_eq!(
        plan.change("Worker").unwrap().action,
        spelter::Action::Update
    );
    fs::write(second.path().join("build.sh"), "exit 1").unwrap();
    assert!(app.plan(&opts).await.is_err());
    assert_eq!(cloud.lock().unwrap().writes.len(), writes);
    assert_eq!(app.drift(&opts).await.unwrap().exit_code(), 0);
    app.destroy(&opts).await.unwrap();
    assert_eq!(cloud.lock().unwrap().writes.len(), writes + 1);
}

#[tokio::test]
async fn a_reserved_name_survives_a_lost_reply_and_has_no_version_to_delete() {
    let (_server, cloud, app) = fixture().await;
    let opts = Options::stage("test");
    cloud.lock().unwrap().lose_reservation_reply = true;
    assert!(
        app.deploy(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("503")
    );
    app.destroy(&opts).await.unwrap();
    assert_eq!(
        cloud.lock().unwrap().writes,
        ["POST workers", "DELETE scripts/demo"]
    );
}

#[tokio::test]
async fn a_name_taken_during_asset_upload_is_never_overwritten() {
    let (_server, cloud, app) = fixture().await;
    cloud.lock().unwrap().take_name_during_upload = true;
    let error = app.deploy(&Options::stage("test")).await.unwrap_err();
    assert!(error.to_string().contains("ownership tag"));
    assert_eq!(
        cloud.lock().unwrap().writes,
        [
            "POST workers",
            "POST scripts/demo/assets-upload-session",
            "POST assets/upload"
        ]
    );
}

#[tokio::test]
async fn retry_finishes_an_empty_worker_and_recovers_a_lost_domain_reply() {
    let (_server, cloud, app) = fixture().await;
    let opts = Options::stage("test");
    cloud.lock().unwrap().lose_reservation_reply = true;
    assert!(
        app.deploy(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("503")
    );
    assert!(
        app.deploy(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("502")
    );
    let result = app.deploy(&opts).await.unwrap();
    assert_eq!(
        result.output::<String>("url").unwrap(),
        "https://app.example.com"
    );
    assert_eq!(result.output::<String>("version").unwrap(), "ab12");
    assert!(app.plan(&opts).await.unwrap().is_noop());
    app.deploy(&opts).await.unwrap();
    assert_eq!(app.drift(&opts).await.unwrap().exit_code(), 0);
    let archive = serde_json::to_string(&app.export_state(&opts).await.unwrap()).unwrap();
    for token in ["test-credential", "upload-session", "completed-assets"] {
        assert!(!archive.contains(token));
    }
    assert_eq!(
        cloud.lock().unwrap().writes,
        [
            "POST workers",
            "POST scripts/demo/assets-upload-session",
            "POST assets/upload",
            "PUT scripts/demo",
            "PUT domains"
        ]
    );
    cloud.lock().unwrap().public_dev_url = true;
    assert_eq!(
        app.drift(&opts).await.unwrap().resources["Worker"],
        Drift::Changed
    );
    app.repair(&opts).await.unwrap();
    assert_eq!(app.drift(&opts).await.unwrap().exit_code(), 0);
    assert_eq!(
        &cloud.lock().unwrap().writes[5..],
        ["POST scripts/demo/subdomain"]
    );
    cloud.lock().unwrap().domain.as_mut().unwrap()["service"] = json!("foreign");
    assert_eq!(
        app.drift(&opts).await.unwrap().resources["Site"],
        Drift::Unowned
    );
    assert!(app.destroy(&opts).await.is_err());
    assert_eq!(cloud.lock().unwrap().writes.len(), 6);
    cloud.lock().unwrap().domain.as_mut().unwrap()["service"] = json!("demo");
    app.destroy(&opts).await.unwrap();
    app.destroy(&opts).await.unwrap();
    assert_eq!(
        &cloud.lock().unwrap().writes[6..],
        [
            format!("DELETE domains/{DOMAIN}"),
            "DELETE scripts/demo".to_owned()
        ]
    );
}

#[tokio::test]
async fn changing_pinned_bytes_does_not_start_an_upload() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(missing())
        .mount(&server)
        .await;
    let dir = bundle();
    let pinned = Artifact::from_path(dir.path()).unwrap();
    fs::write(dir.path().join("index_bg.wasm"), b"edit").unwrap();
    let app = Stack::new("stale")
        .state(MemoryState::new())
        .provide(Cloudflare::mock(server.uri()))
        .program(move |cx| {
            cx.add(WorkerScript::new(
                "Worker",
                ACCOUNT,
                "demo",
                pinned.clone(),
                "2026-10-01",
            ));
            async { Ok(()) }
        });
    let result = app.deploy(&Options::stage("test")).await.unwrap_err();
    assert!(result.to_string().contains("artifact changed"));
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method == Method::GET)
    );
}

#[tokio::test]
async fn authentication_failure_and_unknown_errors_are_never_absence() {
    for status in [403, 404] {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "success":false,"errors":[{"code":10000,"message":"do not echo this value"}]
            })))
            .mount(&server)
            .await;
        let client = Cloudflare::mock(server.uri());
        let service = Service {
            account_id: ACCOUNT.into(),
            name: "demo".into(),
            owner: "mine".into(),
        };
        let err = service
            .observe(client.api().await.unwrap())
            .await
            .unwrap_err();
        assert_ne!(err.kind(), ErrorKind::NotFound);
        assert!(!err.to_string().contains("do not echo"));
    }
}
