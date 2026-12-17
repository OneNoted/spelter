//! A simulated Cloudflare account: the REST API of KV namespaces, queues,
//! R2 buckets, D1 databases, Vectorize indexes, AI Search instances and
//! Secrets Store secrets, as their API reference describes them. Tests
//! inspect and edit its state directly, as someone out of band would.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

use super::resources::{
    CLAIMS_ADOPT, CLAIMS_DATABASE, CLAIMS_INIT, CLAIMS_READ, CLAIMS_RELEASE, CLAIMS_TAKE,
};

pub const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[derive(Clone, Debug, PartialEq)]
pub struct Kv {
    pub title: String,
    pub jurisdiction: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Queue {
    pub name: String,
    pub delivery_delay: Option<u32>,
    pub message_retention_period: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bucket {
    pub storage_class: String,
    pub location: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Database {
    pub name: String,
    pub read_replication: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    pub dimensions: u64,
    pub metric: String,
    pub description: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

/// A Worker script as uploaded.
#[derive(Clone, Debug, Default)]
pub struct Script {
    pub metadata: Value,
    pub modules: Vec<String>,
    pub workers_dev: bool,
    pub schedules: Vec<String>,
}

#[derive(Default)]
pub struct Account {
    pub scripts: BTreeMap<String, Script>,
    /// Queue ID to the scripts that consume it, by consumer ID.
    pub consumers: BTreeMap<String, BTreeMap<String, String>>,
    /// The account's `workers.dev` subdomain.
    pub subdomain: Option<String>,
    /// Active zones, by ID.
    pub zones: BTreeMap<String, String>,
    /// Worker domains: ID to hostname, script and zone.
    pub domains: BTreeMap<String, (String, String, String)>,
    pub kv: BTreeMap<String, Kv>,
    pub queues: BTreeMap<String, Queue>,
    pub buckets: BTreeMap<String, Bucket>,
    pub databases: BTreeMap<String, Database>,
    pub indexes: BTreeMap<String, Index>,
    pub claims: BTreeMap<(String, String), String>,
    pub search_instances: Vec<String>,
    pub secrets: BTreeMap<String, Vec<String>>,
    /// Every write, as `METHOD path`.
    pub writes: Vec<String>,
    next: u64,
}

fn ok(result: Value) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({"success": true, "errors": [], "messages": [], "result": result}))
}

fn fail(status: u16, code: u64) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(
        json!({"success": false, "errors": [{"code": code, "message": "simulated"}], "messages": [], "result": null}),
    )
}

fn query(req: &Request, key: &str) -> Option<String> {
    req.url
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

impl Account {
    fn id(&mut self, width: usize) -> String {
        self.next += 1;
        format!("{:0width$x}", self.next)
    }

    /// The claims database, which the provider creates on first use.
    pub fn user_databases(&self) -> impl Iterator<Item = (&String, &Database)> {
        self.databases
            .iter()
            .filter(|(_, db)| db.name != CLAIMS_DATABASE)
    }

    fn database_json(id: &str, db: &Database) -> Value {
        json!({
            "uuid": id, "name": db.name, "version": "production", "created_at": "2026-12-17T00:00:00Z",
            "read_replication": {"mode": if db.read_replication { "auto" } else { "disabled" }},
        })
    }

    fn consumers_json(&self, id: &str) -> Vec<Value> {
        self.consumers
            .get(id)
            .into_iter()
            .flatten()
            .map(|(consumer, script)| json!({"consumer_id": consumer, "script_name": script, "type": "worker"}))
            .collect()
    }

    fn queue_json(id: &str, q: &Queue) -> Value {
        let mut settings = json!({});
        if let Some(delay) = q.delivery_delay {
            settings["delivery_delay"] = json!(delay);
        }
        if let Some(retention) = q.message_retention_period {
            settings["message_retention_period"] = json!(retention);
        }
        json!({"queue_id": id, "queue_name": q.name, "settings": settings, "consumers": [], "producers": []})
    }

    fn claims_query(&mut self, body: &Value) -> ResponseTemplate {
        let sql = body["sql"].as_str().unwrap_or_default();
        let params: Vec<String> = body["params"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| p.as_str().unwrap_or_default().to_owned())
            .collect();
        let key = |params: &[String]| (params[0].clone(), params[1].clone());
        let results = match sql {
            CLAIMS_INIT => vec![],
            CLAIMS_TAKE => {
                self.claims.entry(key(&params)).or_insert(params[2].clone());
                vec![]
            }
            CLAIMS_ADOPT => {
                self.claims.insert(key(&params), params[2].clone());
                vec![]
            }
            CLAIMS_READ => self
                .claims
                .get(&key(&params))
                .map(|owner| json!({"owner": owner}))
                .into_iter()
                .collect(),
            CLAIMS_RELEASE => {
                if self.claims.get(&key(&params)) == Some(&params[2]) {
                    self.claims.remove(&key(&params));
                }
                vec![]
            }
            other => panic!("unexpected claim query {other}"),
        };
        ok(json!([{"success": true, "results": results, "meta": {}}]))
    }

    pub fn respond(&mut self, req: &Request) -> ResponseTemplate {
        if req.url.path() == "/zones" {
            let name = query(req, "name").unwrap_or_default();
            assert_eq!(query(req, "account.id").as_deref(), Some(ACCOUNT));
            return ok(json!(self
                .zones
                .iter()
                .filter(|(_, zone)| **zone == name)
                .map(|(id, zone)| json!({"id": id, "name": zone, "status": "active", "account": {"id": ACCOUNT}}))
                .collect::<Vec<_>>()));
        }
        let prefix = format!("/accounts/{ACCOUNT}/");
        let Some(path) = req.url.path().strip_prefix(&prefix) else {
            panic!("a request outside the account: {}", req.url.path());
        };
        let path = path.to_owned();
        let method = req.method.as_str().to_owned();
        assert_eq!(
            req.headers["authorization"].to_str().unwrap(),
            "Bearer test-credential"
        );
        if method != "GET" && !path.ends_with("/query") {
            self.writes.push(format!("{method} {path}"));
        }
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let segments: Vec<&str> = path.split('/').collect();
        match (method.as_str(), segments.as_slice()) {
            // KV namespaces.
            ("GET", ["storage", "kv", "namespaces"]) => ok(json!(self
                .kv
                .iter()
                .map(|(id, ns)| json!({"id": id, "title": ns.title, "jurisdiction": ns.jurisdiction}))
                .collect::<Vec<_>>())),
            ("POST", ["storage", "kv", "namespaces"]) => {
                let title = body["title"].as_str().unwrap().to_owned();
                if self.kv.values().any(|ns| ns.title == title) {
                    return fail(400, 10014);
                }
                let id = self.id(32);
                let jurisdiction = body["jurisdiction"].as_str().map(str::to_owned);
                self.kv.insert(id.clone(), Kv { title: title.clone(), jurisdiction: jurisdiction.clone() });
                ok(json!({"id": id, "title": title, "jurisdiction": jurisdiction}))
            }
            ("PUT", ["storage", "kv", "namespaces", id]) => {
                let title = body["title"].as_str().unwrap().to_owned();
                match self.kv.get_mut(*id) {
                    Some(ns) => {
                        ns.title = title;
                        ok(Value::Null)
                    }
                    None => fail(404, 10013),
                }
            }
            ("DELETE", ["storage", "kv", "namespaces", id]) => match self.kv.remove(*id) {
                Some(_) => ok(Value::Null),
                None => fail(404, 10013),
            },
            // Queues.
            ("GET", ["queues"]) => ok(json!(self
                .queues
                .iter()
                .map(|(id, q)| Self::queue_json(id, q))
                .collect::<Vec<_>>())),
            ("POST", ["queues"]) => {
                let name = body["queue_name"].as_str().unwrap().to_owned();
                if self.queues.values().any(|q| q.name == name) {
                    return fail(409, 11009);
                }
                let id = self.id(32);
                let queue = Queue {
                    name,
                    delivery_delay: body["settings"]["delivery_delay"].as_u64().map(|v| v as u32),
                    message_retention_period: body["settings"]["message_retention_period"]
                        .as_u64()
                        .map(|v| v as u32),
                };
                let json = Self::queue_json(&id, &queue);
                self.queues.insert(id, queue);
                ok(json)
            }
            ("PATCH", ["queues", id]) => match self.queues.get_mut(*id) {
                Some(q) => {
                    if let Some(delay) = body["settings"]["delivery_delay"].as_u64() {
                        q.delivery_delay = Some(delay as u32);
                    }
                    if let Some(retention) = body["settings"]["message_retention_period"].as_u64() {
                        q.message_retention_period = Some(retention as u32);
                    }
                    let json = Self::queue_json(id, q);
                    ok(json)
                }
                None => fail(404, 11000),
            },
            ("GET", ["queues", id]) => match self.queues.get(*id) {
                Some(q) => {
                    let mut json = Self::queue_json(id, q);
                    json["consumers"] = json!(self.consumers_json(id));
                    ok(json)
                }
                None => fail(404, 11000),
            },
            ("POST", ["queues", id, "consumers"]) => {
                if !self.queues.contains_key(*id) {
                    return fail(404, 11000);
                }
                let script = body["script_name"].as_str().unwrap().to_owned();
                if !self.scripts.contains_key(&script) {
                    return fail(400, 11001);
                }
                let consumer = self.id(32);
                self.consumers
                    .entry(id.to_string())
                    .or_default()
                    .insert(consumer.clone(), script.clone());
                ok(json!({"consumer_id": consumer, "script_name": script, "type": "worker"}))
            }
            ("DELETE", ["queues", id, "consumers", consumer]) => {
                match self.consumers.get_mut(*id).and_then(|c| c.remove(*consumer)) {
                    Some(_) => ok(Value::Null),
                    None => fail(404, 11000),
                }
            }
            ("DELETE", ["queues", id]) => match self.queues.remove(*id) {
                Some(_) => ok(Value::Null),
                None => fail(404, 11000),
            },
            // R2 buckets.
            ("GET", ["r2", "buckets"]) => {
                let contains = query(req, "name_contains").unwrap_or_default();
                ok(json!({"buckets": self
                    .buckets
                    .iter()
                    .filter(|(name, _)| name.contains(&contains))
                    .map(|(name, b)| json!({"name": name, "storage_class": b.storage_class, "location": b.location}))
                    .collect::<Vec<_>>()}))
            }
            ("POST", ["r2", "buckets"]) => {
                let name = body["name"].as_str().unwrap().to_owned();
                if self.buckets.contains_key(&name) {
                    return fail(409, 10004);
                }
                let bucket = Bucket {
                    storage_class: body["storageClass"].as_str().unwrap_or("Standard").to_owned(),
                    location: body["locationHint"].as_str().map(str::to_owned),
                };
                let json = json!({"name": name, "storage_class": bucket.storage_class, "location": bucket.location});
                self.buckets.insert(name, bucket);
                ok(json)
            }
            ("PATCH", ["r2", "buckets", name]) => {
                let class = req.headers["cf-r2-storage-class"].to_str().unwrap().to_owned();
                match self.buckets.get_mut(*name) {
                    Some(b) => {
                        b.storage_class = class.clone();
                        ok(json!({"name": name, "storage_class": class, "location": b.location}))
                    }
                    None => fail(404, 10006),
                }
            }
            ("DELETE", ["r2", "buckets", name]) => match self.buckets.remove(*name) {
                Some(_) => ok(Value::Null),
                None => fail(404, 10006),
            },
            // D1 databases, including the provider's claims.
            ("GET", ["d1", "database"]) => {
                let name = query(req, "name").unwrap_or_default();
                ok(json!(self
                    .databases
                    .iter()
                    .filter(|(_, db)| db.name.contains(&name))
                    .map(|(id, db)| Self::database_json(id, db))
                    .collect::<Vec<_>>()))
            }
            ("POST", ["d1", "database"]) => {
                let name = body["name"].as_str().unwrap().to_owned();
                if self.databases.values().any(|db| db.name == name) {
                    return fail(400, 7502);
                }
                let id = format!("{:0>8}-0000-4000-8000-{:0>12}", self.id(8), self.next);
                let db = Database {
                    name,
                    read_replication: body["read_replication"]["mode"] == "auto",
                };
                let json = Self::database_json(&id, &db);
                self.databases.insert(id, db);
                ok(json)
            }
            ("POST", ["d1", "database", id, "query"]) => {
                assert_eq!(
                    self.databases.get(*id).map(|db| db.name.as_str()),
                    Some(CLAIMS_DATABASE),
                    "only the claims database is queried"
                );
                self.claims_query(&body)
            }
            ("PATCH", ["d1", "database", id]) => match self.databases.get_mut(*id) {
                Some(db) => {
                    db.read_replication = body["read_replication"]["mode"] == "auto";
                    let json = Self::database_json(id, db);
                    ok(json)
                }
                None => fail(404, 7404),
            },
            ("DELETE", ["d1", "database", id]) => match self.databases.remove(*id) {
                Some(_) => ok(Value::Null),
                None => fail(404, 7404),
            },
            // Vectorize indexes.
            ("GET", ["vectorize", "v2", "indexes"]) => ok(json!(self
                .indexes
                .iter()
                .map(|(name, i)| json!({"name": name, "description": i.description, "config": {"dimensions": i.dimensions, "metric": i.metric}}))
                .collect::<Vec<_>>())),
            ("POST", ["vectorize", "v2", "indexes"]) => {
                let name = body["name"].as_str().unwrap().to_owned();
                if self.indexes.contains_key(&name) {
                    return fail(409, 3002);
                }
                let index = Index {
                    dimensions: body["config"]["dimensions"].as_u64().unwrap(),
                    metric: body["config"]["metric"].as_str().unwrap().to_owned(),
                    description: body["description"].as_str().map(str::to_owned),
                    metadata: BTreeMap::new(),
                };
                self.indexes.insert(name.clone(), index);
                ok(json!({"name": name}))
            }
            ("GET", ["vectorize", "v2", "indexes", name, "metadata_index", "list"]) => {
                match self.indexes.get(*name) {
                    Some(i) => ok(json!({"metadataIndexes": i
                        .metadata
                        .iter()
                        .map(|(p, t)| json!({"propertyName": p, "indexType": t}))
                        .collect::<Vec<_>>()})),
                    None => fail(404, 3000),
                }
            }
            ("POST", ["vectorize", "v2", "indexes", name, "metadata_index", action]) => {
                let Some(index) = self.indexes.get_mut(*name) else {
                    return fail(404, 3000);
                };
                let property = body["propertyName"].as_str().unwrap().to_owned();
                match *action {
                    "create" => {
                        index
                            .metadata
                            .insert(property, body["indexType"].as_str().unwrap().to_owned());
                    }
                    "delete" => {
                        index.metadata.remove(&property);
                    }
                    other => panic!("unexpected metadata index action {other}"),
                }
                ok(json!({"mutationId": "m"}))
            }
            ("DELETE", ["vectorize", "v2", "indexes", name]) => match self.indexes.remove(*name) {
                Some(_) => ok(Value::Null),
                None => fail(404, 3000),
            },
            // Worker scripts.
            ("GET", ["workers", "subdomain"]) => match &self.subdomain {
                Some(subdomain) => ok(json!({"subdomain": subdomain})),
                None => fail(404, 10007),
            },
            ("PUT", ["workers", "scripts", name]) => {
                let text = String::from_utf8_lossy(&req.body).into_owned();
                let metadata = text
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .find(|json| json.get("main_module").is_some())
                    .expect("the upload carries its metadata");
                let modules = text
                    .split("form-data; name=\"")
                    .skip(1)
                    .filter_map(|part| part.split('"').next())
                    .filter(|name| *name != "metadata")
                    .map(str::to_owned)
                    .collect();
                let script = self.scripts.entry(name.to_string()).or_default();
                script.metadata = metadata;
                script.modules = modules;
                ok(json!({}))
            }
            ("GET", ["workers", "scripts", name, "script-settings"]) => match self.scripts.get(*name) {
                Some(script) => ok(json!({"tags": script.metadata["tags"]})),
                None => fail(404, 10007),
            },
            ("GET", ["workers", "scripts", name, "deployments"]) => match self.scripts.get(*name) {
                Some(_) => ok(json!({"deployments": [{"versions": [{"percentage": 100, "version_id": "ab12"}]}]})),
                None => fail(404, 10007),
            },
            ("GET", ["workers", "scripts", name, "versions", _]) => match self.scripts.get(*name) {
                Some(script) => ok(json!({"annotations": script.metadata["annotations"]})),
                None => fail(404, 10007),
            },
            ("GET" | "POST", ["workers", "scripts", name, "subdomain"]) => {
                let Some(script) = self.scripts.get_mut(*name) else {
                    return fail(404, 10007);
                };
                if method == "POST" {
                    assert_eq!(body["previews_enabled"], false);
                    script.workers_dev = body["enabled"].as_bool().unwrap();
                }
                ok(json!({"enabled": script.workers_dev, "previews_enabled": false}))
            }
            ("PUT", ["workers", "scripts", name, "schedules"]) => {
                let Some(script) = self.scripts.get_mut(*name) else {
                    return fail(404, 10007);
                };
                script.schedules = body
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s["cron"].as_str().unwrap().to_owned())
                    .collect();
                ok(json!({"schedules": body}))
            }
            ("DELETE", ["workers", "scripts", name]) => {
                if self.domains.values().any(|(_, service, _)| service == name) {
                    return fail(400, 100117);
                }
                let consumed = self.consumers.values().flat_map(|c| c.values()).any(|s| s == name);
                if consumed {
                    return fail(400, 11002);
                }
                match self.scripts.remove(*name) {
                    Some(_) => ok(Value::Null),
                    None => fail(404, 10007),
                }
            }
            // Worker domains.
            ("GET", ["workers", "domains"]) => {
                let hostname = query(req, "hostname").unwrap_or_default();
                ok(json!(self
                    .domains
                    .iter()
                    .filter(|(_, (host, _, _))| *host == hostname)
                    .map(|(id, (host, service, zone))| json!({"id": id, "hostname": host, "service": service, "zone_id": zone, "environment": "production", "enabled": true}))
                    .collect::<Vec<_>>()))
            }
            ("PUT", ["workers", "domains"]) => {
                let hostname = body["hostname"].as_str().unwrap().to_owned();
                let zone = body["zone_id"].as_str().unwrap().to_owned();
                let zone_name = self.zones.get(&zone).expect("a known zone");
                assert!(hostname == *zone_name || hostname.ends_with(&format!(".{zone_name}")));
                let service = body["service"].as_str().unwrap().to_owned();
                assert!(self.scripts.contains_key(&service), "a domain for a missing Worker");
                let existing = self
                    .domains
                    .iter()
                    .find(|(_, (host, _, _))| *host == hostname)
                    .map(|(id, _)| id.clone());
                let id = existing.unwrap_or_else(|| self.id(32));
                self.domains.insert(id.clone(), (hostname.clone(), service.clone(), zone.clone()));
                ok(json!({"id": id, "hostname": hostname, "service": service, "zone_id": zone, "environment": "production"}))
            }
            ("DELETE", ["workers", "domains", id]) => match self.domains.remove(*id) {
                Some(_) => ok(Value::Null),
                None => fail(404, 100116),
            },
            // Looked up, never managed.
            ("GET", ["ai-search", "namespaces", "default", "instances"]) => ok(json!(self
                .search_instances
                .iter()
                .map(|id| json!({"id": id}))
                .collect::<Vec<_>>())),
            ("GET", ["secrets_store", "stores", store, "secrets"]) => ok(json!(self
                .secrets
                .get(*store)
                .into_iter()
                .flatten()
                .map(|name| json!({"id": name, "name": name, "status": "active"}))
                .collect::<Vec<_>>())),
            _ => panic!("unexpected Cloudflare call {method} {path}"),
        }
    }
}

/// A simulated account behind a local server.
pub async fn account() -> (MockServer, Arc<Mutex<Account>>) {
    let server = MockServer::start().await;
    let account = Arc::new(Mutex::new(Account::default()));
    let handler = account.clone();
    Mock::given(any())
        .respond_with(move |req: &Request| handler.lock().unwrap().respond(req))
        .mount(&server)
        .await;
    (server, account)
}
