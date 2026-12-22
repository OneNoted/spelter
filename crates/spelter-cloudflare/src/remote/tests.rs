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

#[test]
fn a_worker_is_the_declared_one_only_by_its_single_owner_tag() {
    use resources::Remote;
    let service = |owner: &str| Service {
        account_id: ACCOUNT.into(),
        name: "web-api".into(),
        owner: owner.into(),
    };
    let tagged = |tags: &[&str]| owner_mark(tags.iter().copied());
    let ours = service("spelter-owner-i1");
    assert!(carries(
        &ours.owner,
        &tagged(&["team-a", "spelter-owner-i1"])
    ));
    assert!(!carries(&ours.owner, &tagged(&[])));
    assert!(!carries(
        &ours.owner,
        &tagged(&["spelter-owner-i1", "spelter-owner-i2"])
    ));
    assert!(!carries(&service("mine").owner, &tagged(&[])));
    let parent = |tags: &[&str]| Parent {
        kind: String::new(),
        address: String::new(),
        mark: tagged(tags),
    };
    let domain = |owner: &str| -> <crate::worker::Domain as spelter::Resource>::Props {
        serde_json::from_value(json!({"hostname": HOST, "worker": "web-api", "owner": owner}))
            .unwrap()
    };
    let declares = |owner: &str, tags: &[&str]| {
        <crate::worker::Domain as Remote>::declares(&domain(owner), &parent(tags))
    };
    assert!(declares("spelter-owner-i1", &["spelter-owner-i1"]));
    assert!(!declares("spelter-owner-i1", &[]));
    assert!(!declares("mine", &[]));
}

#[test]
fn a_workers_marks_are_read_from_single_tags() {
    use resources::Remote;
    let tags = [
        "team-a",
        "spelter-owner-i1",
        "spelter-stack-web",
        "spelter-stage-prod",
        "spelter-id-Team/Api.v2",
    ];
    let mark = owner_mark(tags);
    assert_eq!(
        mark,
        Mark {
            stack: Some("web".into()),
            stage: Some("prod".into()),
            id: Some("Team/Api.v2".into()),
            instance: Some("i1".into()),
            written_by_spelter: false,
        }
    );
    let doubled = owner_mark([
        "spelter-owner-i1",
        "spelter-owner-i1",
        "spelter-stack-web",
        "spelter-stack-shop",
        "spelter-stage-prod",
        "spelter-id-Api",
        "spelter-id-Api",
    ]);
    assert_eq!(
        doubled,
        Mark {
            stage: Some("prod".into()),
            ..Mark::default()
        }
    );
    let parent = Parent {
        kind: String::new(),
        address: String::new(),
        mark,
    };
    let domain = |owner: &str| -> <crate::worker::Domain as spelter::Resource>::Props {
        serde_json::from_value(json!({"hostname": HOST, "worker": "web-api", "owner": owner}))
            .unwrap()
    };
    let declares = |owner| <crate::worker::Domain as Remote>::declares(&domain(owner), &parent);
    assert!(declares("spelter-owner-i1"));
    assert!(!declares("spelter-owner-i2"));
}

pub(super) fn owner_tag_only(cloud: &Mutex<Cloud>) -> Value {
    let mut cloud = cloud.lock().unwrap();
    let tags = &mut cloud.metadata.as_mut().unwrap()["tags"];
    let marks = tags.clone();
    let owner = marks.as_array().unwrap().iter();
    *tags = json!(
        owner
            .filter(|tag| tag.as_str().unwrap().starts_with("spelter-owner-"))
            .collect::<Vec<_>>()
    );
    marks
}

#[tokio::test]
async fn planning_a_worker_script_reads_no_tags() {
    let (_server, cloud, app) = fixture().await;
    let opts = Options::stage("test");
    assert!(app.deploy(&opts).await.is_err());
    app.deploy(&opts).await.unwrap();
    owner_tag_only(&cloud);
    cloud.lock().unwrap().reads.clear();
    assert!(app.plan(&opts).await.unwrap().is_noop());
    assert!(cloud.lock().unwrap().reads.is_empty());
    cloud.lock().unwrap().public_dev_url = true;
    let mut forced = opts.clone();
    forced.force = true;
    let plan = app.plan(&forced).await.unwrap();
    assert_eq!(
        plan.change("Worker").unwrap().action,
        spelter::Action::Update
    );
    assert!(!plan.to_string().contains("tags"), "{plan}");
    let reads = cloud.lock().unwrap().reads.clone();
    let workers = reads.iter().filter(|read| *read == "workers/demo").count();
    assert_eq!(
        workers, 2,
        "the Worker's observation and its domain's: {reads:?}"
    );
}

#[tokio::test]
async fn a_worker_script_with_only_its_owner_tag_keeps_it_when_nothing_is_uploaded() {
    let (_server, cloud, app) = fixture().await;
    let opts = Options::stage("test");
    assert!(app.deploy(&opts).await.is_err());
    app.deploy(&opts).await.unwrap();
    owner_tag_only(&cloud);
    let owner = cloud.lock().unwrap().metadata.as_ref().unwrap()["tags"].clone();
    {
        let mut cloud = cloud.lock().unwrap();
        cloud.writes.clear();
        cloud.public_dev_url = true;
    }
    app.repair(&opts).await.unwrap();
    let cloud = cloud.lock().unwrap();
    assert_eq!(cloud.writes, ["POST scripts/demo/subdomain"]);
    assert_eq!(cloud.metadata.as_ref().unwrap()["tags"], owner);
}

#[tokio::test]
async fn a_worker_script_is_made_and_uploaded_with_its_four_marks() {
    let (_server, cloud, app) = fixture().await;
    let opts = Options::stage("test");
    let marks = |tags: &Value| {
        let mut tags: Vec<String> = serde_json::from_value(tags.clone()).unwrap();
        tags.sort();
        assert!(tags[0].starts_with("spelter-id-Worker"), "{tags:?}");
        assert!(tags[1].starts_with("spelter-owner-"), "{tags:?}");
        assert_eq!(tags[2..], ["spelter-stack-web", "spelter-stage-test"]);
        assert_eq!(tags.len(), 4);
    };
    cloud.lock().unwrap().lose_reservation_reply = true;
    assert!(app.deploy(&opts).await.is_err());
    marks(&cloud.lock().unwrap().metadata.as_ref().unwrap()["tags"]);
    app.deploy(&opts).await.unwrap_err();
    app.deploy(&opts).await.unwrap();
    marks(&cloud.lock().unwrap().metadata.as_ref().unwrap()["tags"]);
}

#[tokio::test]
async fn token_status_checks_only_the_selected_scope_and_projects_public_fields() {
    use wiremock::matchers::{header, path};
    let server = MockServer::start().await;
    let cloud = Cloudflare::mock(server.uri());
    for (endpoint, status) in [
        (format!("/accounts/{ACCOUNT}/tokens/verify"), "active"),
        ("/user/tokens/verify".to_owned(), "expired"),
    ] {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(header("Authorization", "Bearer test-credential"))
            .respond_with(ok(json!({"id": ZONE, "status": status, "extra":"private"})))
            .expect(1)
            .mount(&server)
            .await;
    }
    let identity = cloud.verify_token(Some(ACCOUNT)).await.unwrap();
    assert_eq!(
        serde_json::to_value(identity).unwrap(),
        json!({"principal":format!("token:{ZONE}"), "destination": format!("cloudflare:{ACCOUNT}")})
    );
    let error = cloud.verify_token(None).await.unwrap_err().to_string();
    assert!(error.contains("not active"));
    assert!(!error.contains("private") && !error.contains("test-credential"));
    assert!(cloud.verify_token(Some("bad/account")).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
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

fn upload_metadata(body: &[u8]) -> Value {
    String::from_utf8_lossy(body)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|json| json.get("main_module").is_some())
        .expect("missing multipart Worker metadata")
}

pub(super) fn dry_run(path: &std::path::Path, config: &Value, extra: &[&str]) -> Value {
    fs::write(path.join("wrangler.json"), config.to_string()).unwrap();
    let mut command = std::process::Command::new("wrangler");
    spelter::tool_environment(&mut command);
    let status = command
        .current_dir(path)
        .env("HOME", path)
        .env("USERPROFILE", path)
        .env("WRANGLER_SEND_METRICS", "false")
        .args(["deploy", "--dry-run", "--no-bundle", "--outfile", "upload"])
        .args(extra)
        .status()
        .unwrap();
    assert!(status.success());
    upload_metadata(&fs::read(path.join("upload")).unwrap())
}

#[derive(Default)]
pub(super) struct Cloud {
    pub(super) metadata: Option<Value>,
    pub(super) domain: Option<Value>,
    pub(super) expected_bindings: Option<Value>,
    log_events: Vec<Value>,
    pub(super) writes: Vec<String>,
    reads: Vec<String>,
    take_name_during_upload: bool,
    lose_reservation_reply: bool,
    pub(super) public_dev_url: bool,
    pub(super) account_subdomain: Option<String>,
    pub(super) worker_name: Option<String>,
}

impl Cloud {
    pub(super) fn respond(&mut self, req: &Request) -> ResponseTemplate {
        if req.url.path() == "/zones" {
            return ok(json!([{"id":ZONE,"name":HOST,"status":"active","account":{"id":ACCOUNT}}]));
        }
        if req.url.path() == format!("/accounts/{ACCOUNT}/workflows") {
            return ok(json!([]));
        }
        let path = req
            .url
            .path()
            .strip_prefix(&format!("/accounts/{ACCOUNT}/workers/"))
            .unwrap();
        let method = req.method.as_str();
        if path == "observability/telemetry/query" {
            assert_eq!(method, "POST");
            let query = req.body_json::<Value>().unwrap();
            assert_eq!(query["view"], "events");
            assert_eq!(
                query["parameters"]["filters"],
                json!([
                    {"key":"$workers.scriptName","type":"string","operation":"eq","value":"demo"},
                    {"key":"$workers.scriptVersion.id","type":"string","operation":"eq","value":"ab12"}
                ])
            );
            assert!(query["timeframe"]["from"].as_u64() < query["timeframe"]["to"].as_u64());
            let start = if let Some(after) = query.get("offset") {
                assert_eq!(query["offsetDirection"], "next");
                self.log_events
                    .iter()
                    .position(|event| event["$metadata"]["id"] == *after)
                    .unwrap()
                    + 1
            } else {
                0
            };
            let count = query["limit"].as_u64().unwrap() as usize;
            let events = self
                .log_events
                .iter()
                .skip(start)
                .take(count)
                .collect::<Vec<_>>();
            return ok(json!({"events":{"events":events}}));
        }
        if method != "GET" {
            self.writes.push(format!("{method} {path}"));
        } else {
            self.reads.push(path.to_owned());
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
        let name = self.worker_name.as_deref().unwrap_or("demo");
        let normalized = path
            .replacen(&format!("scripts/{name}"), "scripts/demo", 1)
            .replacen(&format!("workers/{name}/"), "workers/demo/", 1);
        let normalized = if normalized == format!("workers/{name}") {
            "workers/demo".to_owned()
        } else {
            normalized
        };
        match (method, normalized.as_str()) {
            ("GET", "subdomain") => ok(json!({"subdomain":self.account_subdomain})),
            ("POST", "workers") => {
                assert!(self.metadata.is_none());
                let worker: Value = req.body_json().unwrap();
                assert_eq!(worker["name"], name);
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
                let metadata = upload_metadata(&req.body);
                if let Some(expected) = &self.expected_bindings {
                    assert_eq!(&metadata["bindings"], expected);
                } else {
                    assert_eq!(metadata["assets"]["jwt"], "completed-assets");
                    assert_eq!(
                        metadata["bindings"],
                        json!([{"name":"FLAG","type":"plain_text","text":"false"}])
                    );
                    assert_eq!(metadata["limits"], json!({"cpu_ms":20, "subrequests":8}));
                }
                self.metadata = Some(metadata);
                ok(json!({}))
            }
            ("PATCH", "workers/demo") => {
                let tags = req.body_json::<Value>().unwrap()["tags"].clone();
                self.metadata.as_mut().unwrap()["tags"] = tags.clone();
                ok(json!({"name": name, "tags": tags}))
            }
            ("GET", "workers/demo") => match &self.metadata {
                Some(meta) => ok(json!({
                    "name": name,
                    "tags": meta["tags"],
                    "subdomain": {"enabled": self.public_dev_url, "previews_enabled": false},
                })),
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
            ("GET", "workers/demo/versions/ab12") => ok(json!({
                "annotations":self.metadata.as_ref().unwrap()["annotations"]
            })),
            ("POST", "scripts/demo/subdomain") => {
                let body = req.body_json::<Value>().unwrap();
                assert_eq!(body["previews_enabled"], false);
                self.public_dev_url = body["enabled"].as_bool().unwrap();
                ok(json!({"enabled": self.public_dev_url,"previews_enabled":false}))
            }
            ("GET", "domains") => {
                assert!(
                    req.url.query() == Some("hostname=app.example.com")
                        || req.url.query() == Some(format!("service={name}").as_str())
                );
                ok(json!(self.domain.as_slice()))
            }
            ("PUT", "domains") => {
                let mut domain: Value = req.body_json().unwrap();
                assert_eq!(domain["hostname"], HOST);
                assert_eq!(domain["service"], "demo");
                assert_eq!(domain["zone_id"], ZONE);
                domain["id"] = json!(DOMAIN);
                self.domain = Some(domain);
                ResponseTemplate::new(502)
            }
            ("DELETE", name) if name == format!("domains/{DOMAIN}") => {
                self.domain = None;
                ok(Value::Null)
            }
            ("DELETE", "workers/demo") => {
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

#[tokio::test]
async fn worker_logs_are_explicit_and_limited_to_the_confirmed_version() {
    use spelter::futures::TryStreamExt;
    let (server, cloud) = mock_cloud().await;
    cloud.lock().unwrap().expected_bindings = Some(json!([]));
    let state = MemoryState::new();
    let dir = bundle();
    let options = Options::stage("prod");
    let app = |logging| {
        let code = Artifact::from_path(dir.path()).unwrap();
        Stack::new("web")
            .state(state.clone())
            .provide(Cloudflare::mock(server.uri()))
            .program(move |cx| {
                let script =
                    WorkerScript::new("Worker", ACCOUNT, "demo", code.clone(), "2026-10-01");
                async move {
                    cx.add(if logging { script.logs(true) } else { script });
                    Ok(())
                }
            })
    };
    let program = app(true);
    let (_, approval) = program.save_plan(&options).await.unwrap();
    let (_, without) = app(false).save_plan(&options).await.unwrap();
    assert!(
        approval
            .permissions()
            .unwrap()
            .check(&without.permissions().unwrap())
            .is_err()
    );
    program
        .apply_saved(&approval, approval.digest(), false)
        .await
        .unwrap();
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let event = |id, age: u64, version| {
        json!({
            "timestamp": now - age,
            "$metadata":{"id":id,"requestId":"req","message":"same"},
            "$workers":{"scriptName":"demo","scriptVersion":{"id":version},"event":{"request":"unrelated"}},
            "source":"unrelated"
        })
    };
    {
        let mut service = cloud.lock().unwrap();
        assert_eq!(
            service.metadata.as_ref().unwrap()["observability"],
            json!({
                "enabled":true, "logs":{"enabled":true,"persist":true,"invocation_logs":false}
            })
        );
        service.writes.clear();
        service.log_events = vec![
            event("a", 9000, "ab12"),
            event("b", 6000, "ab12"),
            event("a", 9000, "ab12"),
        ];
    }
    let lines: Vec<_> = program
        .logs(&options, Default::default())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].timestamp < lines[1].timestamp);
    assert!(
        lines
            .iter()
            .all(|l| l.message == "same" && l.source.as_deref() == Some("req"))
    );
    let query = spelter::LogQuery {
        since: Some(std::time::UNIX_EPOCH),
        limit: Some(1),
        tail: true,
    };
    let stream = program.logs(&options, query).await.unwrap();
    assert_eq!(stream.try_collect::<Vec<_>>().await.unwrap().len(), 1);
    let mut empty = event("empty", 2000, "ab12");
    empty["$metadata"]["message"] = Value::Null;
    cloud.lock().unwrap().log_events = vec![
        event("old", 4_000_000, "ab12"),
        empty,
        event("recent", 1000, "ab12"),
    ];
    let lines = program
        .logs(
            &options,
            spelter::LogQuery {
                limit: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0]
            .timestamp
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
        u128::from(now - 1000)
    );
    cloud.lock().unwrap().log_events = Vec::new();
    let query = spelter::LogQuery {
        since: Some(std::time::SystemTime::now() - std::time::Duration::from_secs(100)),
        limit: Some(1),
        tail: true,
    };
    let stream = program.logs(&options, query).await.unwrap();
    let arrives_late = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        cloud.lock().unwrap().log_events = vec![event("late", 45_000, "ab12")];
    };
    let patience = std::time::Duration::from_secs(20);
    let (lines, ()) = tokio::join!(
        tokio::time::timeout(patience, stream.try_collect::<Vec<_>>()),
        arrives_late
    );
    let lines = lines.expect("a line ingested 45 seconds late was skipped");
    assert_eq!(lines.unwrap().len(), 1);
    cloud.lock().unwrap().log_events = vec![event("c", 10000, "foreign")];
    assert!(program.logs(&options, Default::default()).await.is_err());
    assert!(cloud.lock().unwrap().writes.is_empty());
}

#[test]
#[ignore = "compares a binding with Wrangler. Use scripts/check edge"]
fn a_hyperdrive_binding_matches_wrangler_dry_run() {
    let reference = tempfile::tempdir().unwrap();
    let path = reference.path();
    fs::write(path.join("index.js"), "export default {};").unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    let config = json!({
        "name": "demo", "main": "index.js", "compatibility_date": "2026-10-01",
        "hyperdrive": [{"binding": "DB", "id": id}],
    });
    let expected = dry_run(path, &config, &[]);
    let mut ours = serde_json::to_value(Binding::Hyperdrive { id: id.into() }).unwrap();
    ours["name"] = json!("DB");
    assert_eq!(expected["bindings"], json!([ours]));
}

#[tokio::test]
#[ignore = "compares a multipart upload with Wrangler. Use scripts/check edge"]
async fn ai_upload_matches_wrangler_dry_run() {
    let dir = bundle();
    let root = dir.path();
    let code = Artifact::from_path(root).unwrap();
    let reference = tempfile::tempdir().unwrap();
    let path = reference.path();
    fs::copy(root.join("index.js"), path.join("index.js")).unwrap();
    let config = json!({
        "name":"demo", "main":"index.js", "compatibility_date":"2026-10-01",
        "ai":{"binding":"INFERENCE"},
        "ai_search":[{"binding":"HELP","instance_name":"help-center"}],
        "vectorize":[{"binding":"DOCS","index_name":"support"}],
        "observability":{"enabled":true,"logs":{"enabled":true,"persist":true,"invocation_logs":false}}
    });
    let mut expected = dry_run(path, &config, &[]);
    let bindings = expected["bindings"].as_array_mut().unwrap();
    assert_eq!(bindings.len(), 3);
    bindings.sort_by_key(|binding| binding["name"].as_str().unwrap().to_owned());

    let (server, cloud) = mock_cloud().await;
    cloud.lock().unwrap().expected_bindings = Some(expected["bindings"].clone());
    let app = Stack::new("web")
        .state(MemoryState::new())
        .provide(Cloudflare::mock(server.uri()))
        .program(move |cx| {
            cx.add(
                WorkerScript::new("Worker", ACCOUNT, "demo", code.clone(), "2026-10-01")
                    .with_bindings(BTreeMap::from([
                        ("INFERENCE".to_owned(), Binding::Ai {}),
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
                    ]))
                    .logs(true),
            );
            std::future::ready(Ok(()))
        });
    app.deploy(&Options::stage("prod")).await.unwrap();
    let service = cloud.lock().unwrap();
    let actual = service.metadata.as_ref().unwrap();
    for field in ["main_module", "compatibility_date", "observability"] {
        assert_eq!(actual[field], expected[field], "{field}");
    }
}

#[tokio::test]
async fn ai_access_is_reviewed_and_uploaded_as_one_native_binding() {
    let (server, cloud) = mock_cloud().await;
    cloud.lock().unwrap().expected_bindings = Some(json!([{"name":"INFERENCE","type":"ai"}]));
    let state = MemoryState::new();
    let dir = bundle();
    let options = Options::stage("prod");
    let app = |grant| {
        let code = Artifact::from_path(dir.path()).unwrap();
        Stack::new("web")
            .state(state.clone())
            .provide(Cloudflare::mock(server.uri()))
            .program(move |cx| {
                let script =
                    WorkerScript::new("Worker", ACCOUNT, "demo", code.clone(), "2026-10-01");
                async move {
                    cx.add(if grant {
                        script.with_bindings(BTreeMap::from([(
                            "INFERENCE".to_owned(),
                            Binding::Ai {},
                        )]))
                    } else {
                        script
                    });
                    Ok(())
                }
            })
    };
    let (_, initial) = app(false).save_plan(&options).await.unwrap();
    let policy = initial.permissions().unwrap();
    let program = app(true);
    let (_, approval) = program.save_plan(&options).await.unwrap();
    let requested = approval.permissions().unwrap();
    assert_eq!(
        requested.resources["Worker"].access.additional,
        Some(json!({"resources":{"INFERENCE":{"type":"ai"}}}))
    );
    assert!(requested.check(&policy).is_err());
    requested.check(&requested).unwrap();
    assert!(cloud.lock().unwrap().writes.is_empty());
    program
        .apply_saved(&approval, approval.digest(), false)
        .await
        .unwrap();
    assert_eq!(
        program
            .plan(&options)
            .await
            .unwrap()
            .change("Worker")
            .unwrap()
            .action,
        spelter::Action::Noop
    );
    let cloud = cloud.lock().unwrap();
    assert!(cloud.domain.is_none() && !cloud.public_dev_url);
    assert_eq!(
        cloud
            .writes
            .iter()
            .filter(|w| w.as_str() == "PUT scripts/demo")
            .count(),
        1
    );
}

#[test]
fn ai_search_requires_a_single_valid_instance_name_and_a_recent_compatibility_date() {
    let check = |name: &str, date| {
        let binding = Binding::AiSearch {
            instance_name: name.into(),
        };
        validate_bindings(&BTreeMap::from([("HELP".into(), binding)]), date)
    };
    for name in [
        "",
        "ALL",
        "other/instance",
        "a--b",
        "docs-",
        &"a".repeat(65),
    ] {
        assert!(check(name, "2026-03-27").is_err(), "{name}");
    }
    for date in ["2026-03-26", "garbage", "2026-04-31"] {
        assert!(check("help-center", date).is_err(), "{date}");
    }
    check("help_1-center", "2026-03-27").unwrap();
}

#[tokio::test]
async fn vectorize_is_bound_to_the_reviewed_index() {
    let (server, cloud) = mock_cloud().await;
    cloud.lock().unwrap().expected_bindings = Some(json!([
        {"name":"AI","type":"ai"},
        {"name":"DOCS","type":"vectorize","index_name":"support"}
    ]));
    let state = MemoryState::new();
    let dir = bundle();
    let options = Options::stage("prod");
    let app = |index: &'static str| {
        let code = Artifact::from_path(dir.path()).unwrap();
        Stack::new("web")
            .state(state.clone())
            .provide(Cloudflare::mock(server.uri()))
            .program(move |cx| {
                let script =
                    WorkerScript::new("Worker", ACCOUNT, "demo", code.clone(), "2026-10-01")
                        .with_bindings(BTreeMap::from([
                            ("AI".to_owned(), Binding::Ai {}),
                            (
                                "DOCS".to_owned(),
                                Binding::Vectorize {
                                    index_name: index.into(),
                                },
                            ),
                        ]));
                async move {
                    cx.add(script);
                    Ok(())
                }
            })
    };
    assert!(app("").plan(&options).await.is_err());
    let program = app("support");
    let (_, approval) = program.save_plan(&options).await.unwrap();
    let policy = approval.permissions().unwrap();
    let (_, other) = app("other").save_plan(&options).await.unwrap();
    assert!(other.permissions().unwrap().check(&policy).is_err());
    assert!(cloud.lock().unwrap().writes.is_empty());
    program
        .apply_saved(&approval, approval.digest(), false)
        .await
        .unwrap();
    assert!(program.plan(&options).await.unwrap().is_noop());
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
    let graph = app.graph(&opts).await.unwrap();
    assert_eq!(graph.nodes["Worker"].unpinned, ["bundle", "assets"]);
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
        ["POST workers", "DELETE workers/demo"]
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
            "DELETE workers/demo".to_owned()
        ]
    );
}

#[tokio::test]
async fn changed_modules_or_assets_stop_before_the_first_checkpoint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(missing())
        .mount(&server)
        .await;
    let dir = bundle();
    let pinned = Artifact::from_path(dir.path()).unwrap();
    let assets = tempfile::tempdir().unwrap();
    let home = assets.path().join("index.html");
    fs::write(&home, b"home").unwrap();
    let files = Artifact::from_path(assets.path()).unwrap();
    let app = Stack::new("stale")
        .state(MemoryState::new())
        .provide(Cloudflare::mock(server.uri()))
        .program(move |cx| {
            cx.add(
                WorkerScript::new("Worker", ACCOUNT, "demo", pinned.clone(), "2026-10-01")
                    .assets(files.clone()),
            );
            async { Ok(()) }
        });
    let opts = Options::stage("test");
    let (_, review) = app.save_plan(&opts).await.unwrap();
    for path in [dir.path().join("index_bg.wasm"), home] {
        let original = fs::read(&path).unwrap();
        fs::write(&path, b"edit").unwrap();
        let err = app
            .apply_saved(&review, review.digest(), false)
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("artifact changed"), "{err}");
        assert!(app.resources(&opts).await.unwrap().is_empty());
        assert!(app.plan(&opts).await.is_err());
        fs::write(&path, original).unwrap();
    }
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
        let err = service.read(client.api().await.unwrap()).await.unwrap_err();
        assert_ne!(err.kind(), ErrorKind::NotFound);
        assert!(!err.to_string().contains("do not echo"));
    }
}

#[tokio::test]
async fn adoption_refuses_an_existing_script_at_plan_time() {
    let (_server, cloud, app) = fixture().await;
    cloud.lock().unwrap().metadata = Some(json!({"tags":[]}));
    let mut options = Options::stage("test");
    options.adopt = true;
    let error = app.plan(&options).await.err().unwrap().to_string();
    assert!(error.contains("another name"), "{error}");
}

#[tokio::test]
async fn adoption_refuses_an_existing_binding_at_plan_time() {
    let (_server, cloud, app) = fixture().await;
    cloud.lock().unwrap().domain = Some(
        json!({"hostname":HOST,"service":"other","id":DOMAIN,"environment":"production","zone_id":ZONE,"enabled":true}),
    );
    let mut options = Options::stage("test");
    options.adopt = true;
    let error = app.plan(&options).await.err().unwrap().to_string();
    assert!(error.contains("another hostname"), "{error}");
}

#[tokio::test]
async fn a_saved_worker_stays_private_when_the_account_subdomain_changes_during_upload() {
    let server = MockServer::start().await;
    let live = Arc::new(Mutex::new(Cloud {
        account_subdomain: Some("team".into()),
        expected_bindings: Some(json!([])),
        ..Default::default()
    }));
    let handler = live.clone();
    Mock::given(any())
        .respond_with(move |req: &Request| {
            let mut cloud = handler.lock().unwrap();
            let reply = cloud.respond(req);
            if req.method.as_str() == "PUT" {
                cloud.account_subdomain = Some("changed".into());
            }
            reply
        })
        .mount(&server)
        .await;
    let dir = bundle();
    let app = Stack::new("web")
        .state(MemoryState::new())
        .provide(Cloudflare::mock(server.uri()))
        .program(move |cx| {
            let code = Artifact::from_path(dir.path()).unwrap();
            async move {
                cx.add(
                    WorkerScript::new("Worker", ACCOUNT, "demo", code, "2026-10-01")
                        .workers_dev_subdomain("team"),
                );
                Ok(())
            }
        });
    let (_, saved) = app.save_plan(&Options::stage("prod")).await.unwrap();
    let error = app
        .apply_saved(&saved, saved.digest(), false)
        .await
        .unwrap_err()
        .to_string();
    let state = live.lock().unwrap();
    assert!(!state.public_dev_url, "{error}");
    assert!(error.contains("subdomain differs"), "{error}");
}
