//! A simulated Cloudflare account: the REST API of Worker scripts, queues
//! and their consumers, KV namespaces, R2 buckets, D1 databases, Vectorize
//! indexes, domains, AI Search instances and the plain kinds, as
//! Cloudflare's API reference describes them. Tests inspect and edit its
//! state directly, as someone out of band would.
//!
//! The [D1 list schema](https://developers.cloudflare.com/api/d1/methods/list/) omits replication settings. [R2 lists](https://developers.cloudflare.com/api/r2/buckets/methods/list/) use cursors.
//! [Consumer deletion](https://developers.cloudflare.com/api/queues/consumers/methods/delete/) returns no `result`. [Nonempty buckets](https://developers.cloudflare.com/r2/buckets/delete-buckets/#behavior) and
//! [Workers with service references](https://developers.cloudflare.com/api/workers/methods/delete/) cannot be deleted by default. Vectorize
//! [applies metadata changes asynchronously](https://developers.cloudflare.com/api/vectorize/metadata-indexes/methods/create/).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use spelter_image::testing::StandIn;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

mod containers;
pub use containers::Containers;

pub const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A workflow and the states of its instances, by ID.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Workflow {
    pub class_name: String,
    pub script_name: String,
    pub instances: BTreeMap<String, String>,
}

/// The objects of one class of one script.
#[derive(Clone, Debug, PartialEq)]
pub struct ObjectNamespace {
    pub script: String,
    pub class: String,
    pub use_sqlite: bool,
    /// Kept when a later upload leaves the class out of `containers`.
    pub use_containers: bool,
}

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

/// The Worker a queue delivers to.
#[derive(Clone, Debug, PartialEq)]
pub struct Consumer {
    pub id: String,
    pub script: String,
    pub settings: Value,
    pub dead_letter_queue: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bucket {
    pub storage_class: String,
    pub location: Option<String>,
    pub objects: usize,
    /// As the list reports it.
    pub created: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Database {
    pub name: String,
    pub read_replication: bool,
    pub location: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    pub dimensions: u64,
    pub metric: String,
    pub description: Option<String>,
    pub metadata: BTreeMap<String, String>,
    /// As the list reports it.
    pub created: String,
}

/// A Worker script as uploaded.
#[derive(Clone, Debug, Default)]
pub struct Script {
    /// Cloudflare's own ID of the Worker.
    pub id: String,
    /// The metadata as uploaded, without [secret values](https://developers.cloudflare.com/workers/configuration/secrets/#compare-secrets-and-environment-variables).
    pub metadata: Value,
    /// The text of each secret binding the last upload carried.
    pub secrets: BTreeMap<String, String>,
    pub modules: Vec<String>,
    pub workers_dev: bool,
    pub schedules: Vec<String>,
    /// The manifest of the last asset upload session.
    pub assets: Value,
    /// The ID of each Worker it names, as of its upload: it stays tied to that one.
    pub tied: BTreeMap<String, String>,
}

impl Script {
    /// As uploaded, secrets' text included.
    pub fn uploaded(&self) -> Value {
        let mut metadata = self.metadata.clone();
        for binding in metadata["bindings"].as_array_mut().into_iter().flatten() {
            if let Some(text) = binding["name"]
                .as_str()
                .and_then(|name| self.secrets.get(name))
            {
                binding["text"] = Value::String(text.clone());
            }
        }
        metadata
    }

    fn tails(&self) -> impl Iterator<Item = &str> {
        let consumers = self.metadata["tail_consumers"].as_array();
        let consumers = consumers.into_iter().flatten();
        consumers.filter_map(|consumer| consumer["service"].as_str())
    }

    fn calls(&self) -> impl Iterator<Item = &str> {
        self.bound("service", "service")
    }

    fn hosts(&self) -> impl Iterator<Item = &str> {
        self.bound("durable_object_namespace", "script_name")
    }

    fn names(&self) -> Vec<String> {
        let flows = self.bound("workflow", "script_name");
        let all = self.tails().chain(self.calls()).chain(self.hosts());
        all.chain(flows).map(str::to_owned).collect()
    }

    fn bound(&self, kind: &'static str, field: &'static str) -> impl Iterator<Item = &str> {
        let bindings = self.metadata["bindings"].as_array();
        (bindings.into_iter().flatten())
            .filter(move |binding| binding["type"] == kind)
            .filter_map(move |binding| binding[field].as_str())
    }
}

fn collection(template: &str, path: &str) -> Option<(String, String)> {
    let (want, got): (Vec<&str>, Vec<&str>) =
        (template.split('/').collect(), path.split('/').collect());
    let fits = want
        .iter()
        .zip(&got)
        .all(|(want, got)| want.starts_with('{') || want == got);
    if !fits || !(want.len()..=want.len() + 1).contains(&got.len()) {
        return None;
    }
    let one = got.get(want.len()).copied().unwrap_or_default().to_owned();
    Some((got[..want.len()].join("/"), one))
}

fn as_hyperdrive_keeps(item: &mut Value) {
    let caching = &mut item["caching"];
    caching["max_age"] = caching["max_age"].as_u64().unwrap_or(60).into();
    caching["stale_while_revalidate"] = caching["stale_while_revalidate"]
        .as_u64()
        .unwrap_or(15)
        .into();
    let defaults = caching["max_age"] == 60 && caching["stale_while_revalidate"] == 15;
    if caching["disabled"] == true || defaults {
        *caching = json!({"disabled": caching["disabled"] == true});
    }
    if item["origin_connection_limit"].is_null() {
        item["origin_connection_limit"] = json!(60);
    }
}

fn sort(service: &Service, item: &mut Value, written: &Value) {
    for field in service
        .sorted
        .iter()
        .filter(|field| written.get(**field).is_some())
    {
        if let Some(set) = item.get_mut(*field).and_then(Value::as_array_mut) {
            set.sort_by_key(Value::to_string);
        }
    }
}

/// How a Cloudflare collection answers, as seen on the live service.
struct Service {
    path: &'static str,
    id: &'static str,
    created: u16,
    /// A delete of what is gone already.
    gone: (u16, u64),
    /// A read of what is not there.
    missing: (u16, u64),
    /// Names are unique, a second refused with this status and code.
    unique: Option<(u16, u64)>,
    /// IDs are UUIDs.
    uuid: bool,
    /// A delete sets this field, and the object is still read.
    soft: Option<&'static str>,
    /// The collection path is one object, this field of which is put whole.
    document: Option<&'static str>,
    /// A write whose `origin.host` is not a public address is refused with
    /// 400, code 2008.
    public_origin: bool,
    put: bool,
    patch: bool,
    /// Creates take and give an array of one.
    many: bool,
    /// The field that is `pending` after a write and `active` after the
    /// next read of it.
    ready: Option<&'static str>,
    deleted: u16,
    /// Made on create, left out of a list.
    made: &'static [&'static str],
    write_only: &'static [&'static str],
    defaults: &'static [(&'static str, &'static str)],
    /// A delete is refused with 409, code 1005, while it holds secrets.
    holds_secrets: bool,
    /// A second create is refused with 400, code 1003.
    one_per_account: bool,
    /// Read back as `null` when written empty.
    emptied: &'static [&'static str],
    /// Read back sorted when written.
    sorted: &'static [&'static str],
    /// Anything under a parent that does not exist.
    orphaned: (u16, u64),
}

const SEARCHES: &str = "ai-search/namespaces/default/instances";

const SERVICES: &[Service] = &[
    Service {
        path: "flagship/apps",
        id: "id",
        created: 201,
        gone: (404, 0),
        missing: (404, 0),
        unique: None,
        uuid: true,
        soft: None,
        document: None,
        public_origin: false,
        put: true,
        patch: false,
        many: false,
        ready: None,
        deleted: 200,
        made: &[],
        write_only: &[],
        defaults: &[],
        holds_secrets: false,
        one_per_account: false,
        emptied: &[],
        sorted: &[],
        orphaned: (404, 0),
    },
    Service {
        path: "event_subscriptions/subscriptions",
        id: "id",
        created: 200,
        gone: (404, 0),
        missing: (404, 0),
        unique: None,
        uuid: false,
        soft: None,
        document: None,
        public_origin: false,
        put: false,
        patch: true,
        many: false,
        ready: None,
        deleted: 200,
        made: &[],
        write_only: &[],
        defaults: &[],
        holds_secrets: false,
        one_per_account: false,
        emptied: &[],
        sorted: &[],
        orphaned: (404, 0),
    },
    Service {
        path: "connectivity/directory/services",
        id: "service_id",
        created: 200,
        gone: (404, 5104),
        missing: (404, 5104),
        unique: Some((400, 5101)),
        uuid: true,
        soft: None,
        document: None,
        public_origin: false,
        put: true,
        patch: false,
        many: false,
        ready: None,
        deleted: 200,
        made: &[],
        write_only: &[],
        defaults: &[],
        holds_secrets: false,
        one_per_account: false,
        emptied: &[],
        sorted: &[],
        orphaned: (404, 5104),
    },
    Service {
        path: "hyperdrive/configs",
        id: "id",
        created: 200,
        gone: (404, 2006),
        missing: (404, 2006),
        unique: Some((400, 2017)),
        uuid: false,
        soft: None,
        document: None,
        public_origin: true,
        put: false,
        patch: true,
        many: false,
        ready: None,
        deleted: 200,
        made: &[],
        write_only: &["origin.password"],
        defaults: &[],
        holds_secrets: false,
        one_per_account: false,
        emptied: &[],
        sorted: &[],
        orphaned: (404, 2006),
    },
    Service {
        path: "cfd_tunnel",
        id: "id",
        created: 200,
        gone: (404, 1003),
        missing: (404, 1003),
        unique: Some((409, 1013)),
        uuid: true,
        soft: Some("deleted_at"),
        document: None,
        public_origin: false,
        put: false,
        patch: true,
        many: false,
        ready: None,
        deleted: 200,
        made: &[],
        write_only: &[],
        defaults: &[],
        holds_secrets: false,
        one_per_account: false,
        emptied: &[],
        sorted: &[],
        orphaned: (404, 1003),
    },
    Service {
        path: "cfd_tunnel/{tunnel_id}/configurations",
        id: "tunnel_id",
        created: 200,
        gone: (404, 1003),
        missing: (404, 1003),
        unique: None,
        uuid: false,
        soft: None,
        document: Some("config"),
        public_origin: false,
        put: true,
        patch: false,
        many: false,
        ready: None,
        deleted: 200,
        made: &[],
        write_only: &[],
        defaults: &[],
        holds_secrets: false,
        one_per_account: false,
        emptied: &[],
        sorted: &[],
        orphaned: (404, 1003),
    },
    Service {
        path: "secrets_store/stores",
        id: "id",
        created: 200,
        gone: (404, 1001),
        missing: (404, 1001),
        unique: None,
        uuid: false,
        soft: None,
        document: None,
        public_origin: false,
        put: false,
        patch: false,
        many: false,
        ready: None,
        deleted: 200,
        made: &[],
        write_only: &[],
        defaults: &[],
        holds_secrets: true,
        one_per_account: true,
        emptied: &[],
        sorted: &[],
        orphaned: (404, 1001),
    },
    Service {
        path: "secrets_store/stores/{store_id}/secrets",
        id: "id",
        created: 200,
        gone: (404, 1001),
        missing: (404, 1001),
        unique: Some((400, 1003)),
        uuid: false,
        soft: None,
        document: None,
        public_origin: false,
        put: false,
        patch: true,
        many: true,
        ready: Some("status"),
        deleted: 202,
        made: &[],
        write_only: &["value"],
        defaults: &[],
        holds_secrets: false,
        one_per_account: false,
        emptied: &["comment"],
        sorted: &["scopes"],
        orphaned: (404, 1001),
    },
    Service {
        path: "challenges/widgets",
        id: "sitekey",
        created: 200,
        gone: (404, 10407),
        missing: (404, 10407),
        unique: None,
        uuid: false,
        soft: None,
        document: None,
        public_origin: false,
        put: true,
        patch: false,
        many: false,
        ready: None,
        deleted: 200,
        made: &["secret"],
        write_only: &[],
        defaults: &[("region", "world"), ("clearance_level", "no_clearance")],
        holds_secrets: false,
        one_per_account: false,
        emptied: &[],
        sorted: &[],
        orphaned: (404, 1001),
    },
    Service {
        path: "mtls_certificates",
        id: "id",
        created: 201,
        gone: (400, 1407),
        missing: (400, 1472),
        unique: Some((400, 1481)),
        uuid: false,
        soft: None,
        document: None,
        public_origin: false,
        put: false,
        patch: false,
        many: false,
        ready: None,
        deleted: 200,
        made: &[],
        write_only: &["private_key"],
        defaults: &[],
        holds_secrets: false,
        one_per_account: false,
        emptied: &[],
        sorted: &[],
        orphaned: (404, 1001),
    },
];

#[derive(Clone, Copy, Debug)]
pub enum Deletion {
    Refused,
    GoneAlready,
    /// Answered 202 with no body, the object still there for this many reads.
    Accepted(usize),
}

#[derive(Default)]
pub struct Account {
    /// Refuses this method on a script, or on what is below it.
    pub refuses: Option<(&'static str, &'static str)>,
    pub scripts: BTreeMap<String, Script>,
    /// Queue ID to the Worker it delivers to. A queue has [one consumer](https://developers.cloudflare.com/queues/reference/how-queues-works/#create-a-consumer-worker).
    pub consumers: BTreeMap<String, Consumer>,
    /// The account's `workers.dev` subdomain.
    pub subdomain: Option<String>,
    /// By ID.
    pub zones: BTreeMap<String, String>,
    /// By ID: hostname, script and zone.
    pub domains: BTreeMap<String, (String, String, String)>,
    pub kv: BTreeMap<String, Kv>,
    pub queues: BTreeMap<String, Queue>,
    pub buckets: BTreeMap<String, Bucket>,
    pub databases: BTreeMap<String, Database>,
    pub refuse_uploads: bool,
    /// How many more uploads it takes.
    pub uploads_left: Option<usize>,
    /// How many Workers got the empty code.
    pub empty: usize,
    /// Somebody else always has the name first.
    pub taken: bool,
    /// It goes right after it kept another Worker from being deleted.
    pub leaves: Option<String>,
    sql: BTreeMap<String, Arc<Mutex<rusqlite::Connection>>>,
    pub migration_replies_are_lost: bool,
    pub indexes: BTreeMap<String, Index>,
    /// Metadata index changes Vectorize accepted and has not applied: index,
    /// property, and new type or `None` to remove it.
    pub pending_metadata: Vec<(String, String, Option<String>)>,
    searches_deleting: Vec<(String, u64)>,
    searches_read: BTreeMap<String, Value>,
    pub search_changing: bool,
    /// As `METHOD path`.
    pub writes: Vec<String>,
    /// By path.
    pub reads: Vec<String>,
    /// By ID.
    pub namespaces: BTreeMap<String, ObjectNamespace>,
    /// Another owner takes the Worker while its assets upload.
    pub taken_during_asset_upload: bool,
    /// Objects of the kinds described by `plain::Plain`, by collection.
    pub plain: BTreeMap<String, Vec<Value>>,
    /// Make the next plain object and lose the reply.
    pub lose_next_create: bool,
    /// Answer the next plain delete with a refusal, the object kept, or
    /// gone already.
    pub next_delete: Option<Deletion>,
    /// The most a plain list gives in one page, whatever it is asked.
    pub per_page_cap: Option<usize>,
    /// A plain list answers every page with the first.
    pub ignores_page: bool,
    /// Every read of one plain object gets this status and code.
    pub reads_answer: Option<(u16, u64)>,
    /// How many reads of a plain object show it still pending after a write.
    pub pending_reads: u64,
    /// Workflows by name. Deleting a script keeps its workflows, as seen on the live account.
    pub workflows: BTreeMap<String, Workflow>,
    /// The next request whose `METHOD path` starts with this fails with a 500.
    pub fail_once: Option<String>,
    pub mtls_busy: u32,
    pub containers: Containers,
    /// Something runs the connector of every tunnel.
    pub connected: bool,
    /// The connector runs, and a private database does not answer it.
    pub database_down: bool,
    /// How many configurations over a private database Cloudflare still
    /// refuses, as it does for some seconds after it made the
    /// service.
    pub unreached: u32,
    /// Lists of this collection answer 403, code 10000.
    pub hidden: Option<&'static str>,
    next: u64,
}

fn ok(result: Value) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({"success": true, "errors": [], "messages": [], "result": result}))
}

fn done() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"success": true, "errors": [], "messages": []}))
}

impl Account {
    /// The rows of the last statement, on the database with this ID.
    pub fn query(&mut self, database: &str, sql: &str) -> spelter::Result<Vec<Value>> {
        let connection = self.sql.entry(database.to_owned()).or_insert_with(|| {
            let opened = crate::d1::memory::open().expect("SQLite opens in memory");
            Arc::new(Mutex::new(opened))
        });
        let connection = connection.lock().unwrap();
        crate::d1::memory::query(&connection, sql, &[])
    }
}

fn fail(status: u16, code: u64) -> ResponseTemplate {
    fail_saying(status, code, "simulated")
}

fn fail_saying(status: u16, code: u64, said: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(
        json!({"success": false, "errors": [{"code": code, "message": said}], "messages": [], "result": null}),
    )
}

fn query(req: &Request, key: &str) -> Option<String> {
    req.url
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn page(
    req: &Request,
    items: Vec<Value>,
    default: usize,
    (low, high): (usize, usize),
) -> Option<ResponseTemplate> {
    let per_page = query(req, "per_page")
        .map(|n| n.parse().unwrap())
        .unwrap_or(default);
    if !(low..=high).contains(&per_page) {
        return None;
    }
    let page: usize = query(req, "page").map(|n| n.parse().unwrap()).unwrap_or(1);
    let total = items.len();
    let slice: Vec<Value> = items
        .into_iter()
        .skip((page.max(1) - 1) * per_page)
        .take(per_page)
        .collect();
    Some(ResponseTemplate::new(200).set_body_json(json!({
        "success": true, "errors": [], "messages": [], "result": slice,
        "result_info": {"page": page, "per_page": per_page, "count": slice.len(), "total_count": total},
    })))
}

/// The `n`th second of the simulated day.
pub fn created_at(n: u64) -> String {
    format!(
        "2026-12-17T{:02}:{:02}:{:02}.000Z",
        n / 3600 % 24,
        n / 60 % 60,
        n % 60
    )
}

/// A refusal of an upload's exports, with the details Cloudflare gives
/// for the class, among them the [scripts that still bind it](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/).
fn unreconciled(scenario: &str, class: &str, scripts: Vec<String>) -> ResponseTemplate {
    let detail = json!({"scenario": scenario, "class": class, "message": "simulated", "referencing_scripts": scripts});
    ResponseTemplate::new(400).set_body_json(json!({
        "success": false, "messages": [], "result": null,
        "errors": [{"code": 100402, "message": "simulated", "meta": {"details": [detail]}}],
    }))
}

impl Account {
    /// Applies an upload's [exports](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/#the-declarative-exports-field)
    /// to the script's namespaces as Cloudflare did when checked live:
    /// a tombstone without its type is refused with 100404; a provisioned
    /// class the upload leaves out, a live class not in its code, or a
    /// deleted class another script binds, with 100402.
    /// Which Workers still reach one that was deleted since, though its name is taken again.
    pub fn stranded(&self) -> Vec<&str> {
        let mut stranded = Vec::new();
        for (name, script) in &self.scripts {
            let gone = |(name, id): (&String, &String)| {
                (self.scripts.get(name)).is_none_or(|there| there.id != *id)
            };
            if script.tied.iter().any(gone) {
                stranded.push(name.as_str());
            }
        }
        stranded
    }

    /// What Cloudflare says of a binding to a Worker that is not there, has no code
    /// or does not export the class.
    fn unbound(&self, script: &str, bindings: &Value) -> Option<ResponseTemplate> {
        for binding in bindings.as_array().into_iter().flatten() {
            let service = binding["type"] == "service";
            let field = if service { "service" } else { "script_name" };
            let Some(target) = binding[field].as_str().filter(|target| *target != script) else {
                continue;
            };
            let there = self.scripts.get(target);
            let code = there.is_some_and(|there| there.metadata.get("main_module").is_some());
            let refused = match binding["type"].as_str() {
                Some("service") if there.is_none() => 10143,
                Some("service") if !code => 10145,
                Some("durable_object_namespace") if !code => 10061,
                Some("durable_object_namespace") => {
                    let hosted = (self.namespaces.values())
                        .any(|n| n.script == target && binding["class_name"] == *n.class);
                    if hosted {
                        continue;
                    }
                    10061
                }
                _ => continue,
            };
            return Some(fail(400, refused));
        }
        None
    }

    fn reconcile(&mut self, script: &str, exports: &Value, code: &str) -> Option<ResponseTemplate> {
        let entries = exports.as_object().cloned().unwrap_or_default();
        if entries.values().any(|entry| entry.get("type").is_none()) {
            return Some(fail(400, 100404));
        }
        let in_code: Vec<&str> = (code.split("export const ").skip(1))
            .filter_map(|rest| Some(rest.split_once(" = durable(")?.0))
            .collect();
        let mut namespaces = self.namespaces.clone();
        let mine: Vec<(String, String)> = (namespaces.iter())
            .filter(|(_, namespace)| namespace.script == script)
            .map(|(id, namespace)| (id.clone(), namespace.class.clone()))
            .collect();
        for (id, class) in mine {
            let Some(entry) = entries.get(&class) else {
                let missing = match in_code.contains(&class.as_str()) {
                    true => "provisioned_class_missing_from_config",
                    false => "orphaned_provisioned_namespace",
                };
                return Some(unreconciled(missing, &class, vec![]));
            };
            match entry["state"].as_str() {
                Some("deleted") => {
                    let binds = |b: &Value| b["class_name"] == class && b["script_name"] == script;
                    let binders: Vec<String> = (self.scripts.iter())
                        .filter(|(_, other)| {
                            let bindings = other.metadata["bindings"].as_array();
                            bindings.into_iter().flatten().any(binds)
                        })
                        .map(|(name, _)| name.clone())
                        .collect();
                    if !binders.is_empty() {
                        let blocked = "tombstone_delete_blocked_by_external_bindings";
                        return Some(unreconciled(blocked, &class, binders));
                    }
                    namespaces.remove(&id);
                }
                Some("renamed") => {
                    let to = entry["renamed_to"].as_str().unwrap_or_default();
                    namespaces.get_mut(&id).unwrap().class = to.to_owned();
                }
                _ if !in_code.contains(&class.as_str()) => {
                    return Some(unreconciled("config_export_not_in_code", &class, vec![]));
                }
                _ => {}
            }
        }
        for (class, entry) in &entries {
            let live = entry["state"]
                .as_str()
                .is_none_or(|state| state == "created");
            let made = |n: &ObjectNamespace| n.script == script && n.class == *class;
            if live && !namespaces.values().any(made) {
                if !in_code.contains(&class.as_str()) {
                    return Some(unreconciled("config_export_not_in_code", class, vec![]));
                }
                let namespace = ObjectNamespace {
                    script: script.to_owned(),
                    class: class.clone(),
                    use_sqlite: entry["storage"] == "sqlite",
                    use_containers: false,
                };
                namespaces.insert(self.id(32), namespace);
            }
        }
        self.namespaces = namespaces;
        None
    }

    fn plain(
        &mut self,
        method: &str,
        path: &str,
        req: &Request,
        body: &Value,
    ) -> Option<ResponseTemplate> {
        if let Some(rest) = path.strip_prefix("flagship/apps") {
            let parts: Vec<&str> = rest.split('/').skip(1).collect();
            if let Some(answer) = self.flags(method, &parts, req, body) {
                return Some(answer);
            }
        }
        let (service, collection, one) = SERVICES.iter().find_map(|service| {
            let (collection, one) = collection(service.path, path)?;
            Some((service, collection, one))
        })?;
        let parents: Vec<(String, Value)> = (service.path.split('/').zip(collection.split('/')))
            .filter_map(|(hole, value)| {
                let hole = hole.strip_prefix('{')?.strip_suffix('}')?;
                Some((hole.to_owned(), json!(value)))
            })
            .collect();
        let orphan = service
            .path
            .split('/')
            .zip(collection.split('/'))
            .enumerate()
            .find_map(|(at, (hole, value))| {
                hole.starts_with('{').then(|| {
                    let parent = collection.split('/').take(at).collect::<Vec<_>>().join("/");
                    let key = SERVICES
                        .iter()
                        .find(|s| s.path == parent)
                        .map_or("id", |s| s.id);
                    let items = self.plain.get(&parent).into_iter().flatten();
                    !items.into_iter().any(|item| item[key] == value)
                })
            });
        if orphan == Some(true) {
            let (status, code) = service.orphaned;
            return Some(fail(status, code));
        }
        let id = (method == "POST").then(|| match service.uuid {
            true => {
                let n = self.id(12);
                format!("c0ffee00-0000-4000-8000-{n}")
            }
            false => self.id(32),
        });
        let now = (method == "DELETE" && service.soft.is_some()).then(|| self.now());
        let lose = method == "POST" && std::mem::take(&mut self.lose_next_create);
        let deletion = (method == "DELETE")
            .then(|| self.next_delete.take())
            .flatten();
        let holding = service.holds_secrets
            && (self.plain.get(&format!("{collection}/{one}/secrets")))
                .is_some_and(|s| !s.is_empty());
        let cap = self.per_page_cap;
        let reads_answer = self.reads_answer;
        let pending_reads = self.pending_reads;
        let ignores_page = self.ignores_page;
        let (connected, database_down) = (self.connected, self.database_down);
        let unreached = self.unreached;
        if connected && !database_down && body["origin"]["service_id"].is_string() {
            self.unreached = unreached.saturating_sub(1);
        }
        if method == "GET" && one.is_empty() && self.hidden == Some(service.path) {
            return Some(fail(403, 10000));
        }
        let shown = |mut item: Value, listed: bool| {
            let hidden = service
                .write_only
                .iter()
                .chain(if listed { service.made } else { &[] })
                .chain(&["settling"]);
            for field in hidden {
                let (outer, inner) = field.split_once('.').unwrap_or(("", field));
                let held = if outer.is_empty() {
                    &mut item
                } else {
                    &mut item[outer]
                };
                held.as_object_mut().map(|fields| fields.remove(inner));
            }
            item
        };
        if service.path == "event_subscriptions/subscriptions" {
            assert!(
                method != "PATCH" || body.get("source").is_none(),
                "the source of a subscription cannot be changed: {body}"
            );
            let source = &body["source"]["workflow_name"];
            let said = match source.as_str().filter(|_| method == "POST") {
                Some(name) if !self.workflows.contains_key(name) => {
                    Some((404, "Resource does not exist on source workflows.workflow"))
                }
                Some(_) => (self.plain.get(service.path).into_iter().flatten())
                    .any(|other| other["source"]["workflow_name"] == *source)
                    .then_some((
                        405,
                        "We currently do not support multiple subscriptions on the same resource.",
                    )),
                None => None,
            };
            if let Some((status, said)) = said {
                return Some(ResponseTemplate::new(status).set_body_json(json!({
                    "success": false, "messages": [], "result": null, "errors": [{"message": said}],
                })));
            }
        }
        let items = self.plain.entry(collection).or_default();
        let at = items
            .iter()
            .position(|item| item[service.id] == one.as_str());
        let (gone, code) = service.gone;
        let (absent, unknown) = service.missing;
        if let (Some((status, code)), "GET", false) = (reads_answer, method, one.is_empty()) {
            return Some(fail(status, code));
        }
        if let Some(field) = service.document {
            let parent = parents
                .first()
                .map(|(_, id)| id.clone())
                .unwrap_or_default();
            if items.is_empty() {
                items.push(json!({"version": 0, field: null}));
            }
            let held = &mut items[0];
            if method == "PUT" {
                let document = body[field].clone();
                let rules = document["ingress"].as_array().into_iter().flatten();
                if rules.filter(|rule| rule.get("hostname").is_none()).count() > 1 {
                    return Some(fail(400, 1000));
                }
                held[field] = document;
                held["version"] = json!(held["version"].as_u64().unwrap_or_default() + 1);
            }
            let mut answer = held.clone();
            answer[service.id] = parent;
            answer["source"] = json!("cloudflare");
            return Some(ok(answer));
        }
        if service.path == "connectivity/directory/services" && ["POST", "PUT"].contains(&method) {
            let place = |item: &Value| {
                let host = &item["host"];
                let named = ["hostname", "ipv4", "ipv6"].map(|field| host[field].clone());
                let networks = ["network", "resolver_network"];
                let tunnels = networks.map(|field| host[field]["tunnel_id"].clone());
                let ports =
                    ["http_port", "https_port", "tcp_port"].map(|field| item[field].clone());
                (named, tunnels, ports)
            };
            let others = items.iter().filter(|item| item[service.id] != one.as_str());
            let mut others = others.filter(|item| item["name"] != body["name"]);
            if others.any(|item| place(item) == place(body)) {
                let said = "request contained invalid parameters: Service already exists for port tcp:5432 on db.internal";
                return Some(fail_saying(400, 5101, said));
            }
            let mut others = items.iter().filter(|item| item[service.id] != one.as_str());
            if others.any(|item| item["name"] == body["name"]) {
                let said = "request contained invalid parameters: Service name 'db' already exists";
                return Some(fail_saying(400, 5101, said));
            }
        }
        let live = |item: &Value| service.soft.is_none_or(|field| item[field].is_null());
        let host = body["origin"]["host"]
            .as_str()
            .unwrap_or("public.example.com");
        let private = ["localhost", "127.", "10.", "192.168."];
        if service.public_origin && private.iter().any(|p| host.starts_with(p)) {
            return Some(fail(400, 2009));
        }
        if service.public_origin && body["origin"]["service_id"].is_string() {
            let word = match (connected, database_down, unreached) {
                (false, ..) => Some("destination_unavailable"),
                (_, true, _) => Some("connection_timeout"),
                (_, _, 1..) => Some("http_request_error"),
                _ => None,
            };
            if let Some(word) = word {
                let said = format!(
                    "Failed to connect to the provided database: Server connection attempt failed: {word}"
                );
                return Some(fail_saying(400, 2015, &said));
            }
        }
        if service.public_origin && host.starts_with("nowhere.") {
            return Some(fail(400, 2008));
        }
        if service.public_origin && body["origin"]["password"] == "wrong" {
            return Some(fail(400, 2013));
        }
        Some(match (method, one.as_str(), at) {
            ("GET", "", _) => {
                let number = |key, default| {
                    query(req, key)
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(default)
                };
                let (page, asked): (usize, usize) = (number("page", 1), number("per_page", 20));
                let page = if ignores_page { 1 } else { page };
                let per_page = cap.map_or(asked, |cap| asked.min(cap));
                let search = query(req, "search").unwrap_or_default();
                let only_live = query(req, "is_deleted").as_deref() == Some("false");
                let found: Vec<&Value> = (items.iter())
                    .filter(|item| !only_live || live(item))
                    .filter(|item| {
                        item["name"]
                            .as_str()
                            .is_none_or(|name| name.contains(&search))
                    })
                    .collect();
                let listed: Vec<Value> = (found.iter().skip((page - 1) * per_page).take(per_page))
                    .map(|item| shown((*item).clone(), true))
                    .collect();
                let info = json!({"page": page, "per_page": per_page, "count": listed.len(), "total_count": found.len(), "total_pages": found.len().div_ceil(per_page).max(1)});
                ResponseTemplate::new(200).set_body_json(json!({"success": true, "errors": [], "messages": [], "result": listed, "result_info": info}))
            }
            ("POST", "", _) if service.many && body.as_array().is_none_or(|all| all.len() != 1) => {
                panic!("a create of one in an array is all the simulator takes: {body}")
            }
            ("POST", "", _) if service.one_per_account && !items.is_empty() => fail(400, 1003),
            ("POST", "", _)
                if let Some((status, code)) = service.unique
                    && items.iter().filter(|item| live(item)).any(|item| {
                        item["name"] == if service.many { &body[0] } else { body }["name"]
                    }) =>
            {
                fail(status, code)
            }
            ("POST", "", _) => {
                let mut item = if service.many { &body[0] } else { body }.clone();
                if let Some(field) = service.soft {
                    item[field] = Value::Null;
                }
                if let Some(field) = service.ready {
                    item[field] = json!("pending");
                    item["settling"] = json!(pending_reads);
                }
                for field in service.emptied {
                    if item[*field] == "" {
                        item[*field] = Value::Null;
                    }
                }
                let written = item.clone();
                sort(service, &mut item, &written);
                if service.public_origin {
                    as_hyperdrive_keeps(&mut item);
                }
                for (field, value) in service.defaults {
                    if item.get(*field).is_none_or(Value::is_null) {
                        item[*field] = json!(value);
                    }
                }
                item[service.id] = json!(id);
                for (hole, value) in &parents {
                    item[hole] = value.clone();
                }
                for field in service.made {
                    item[*field] = json!(format!("made-{}", id.as_deref().unwrap_or_default()));
                }
                items.push(item.clone());
                let made = shown(item, false);
                let made = if service.many { json!([made]) } else { made };
                match lose {
                    true => fail(500, 10000),
                    false => ResponseTemplate::new(service.created).set_body_json(
                        json!({"success": true, "errors": [], "messages": [], "result": made}),
                    ),
                }
            }
            ("GET", _, Some(at)) if items[at].get("lingering").is_some() => {
                let left = items[at]["lingering"].as_u64().unwrap_or_default();
                if left == 0 {
                    items.remove(at);
                    fail(absent, unknown)
                } else {
                    items[at]["lingering"] = json!(left - 1);
                    let mut item = shown(items[at].clone(), false);
                    item.as_object_mut()
                        .map(|fields| fields.remove("lingering"));
                    ok(item)
                }
            }
            ("GET", _, Some(at)) => {
                let item = shown(items[at].clone(), false);
                if let Some(field) = service.ready {
                    match items[at]["settling"].as_u64().unwrap_or_default() {
                        0 => items[at][field] = json!("active"),
                        left => items[at]["settling"] = json!(left - 1),
                    }
                }
                ok(item)
            }
            ("GET", _, None) => fail(absent, unknown),
            ("PUT", _, Some(at)) if service.put => {
                let item = &mut items[at];
                for (field, value) in body.as_object().into_iter().flatten() {
                    item[field] = value.clone();
                }
                ok(shown(item.clone(), false))
            }
            ("PATCH", _, Some(_)) if service.path == "cfd_tunnel" && body["name"].is_null() => {
                fail(404, 1002)
            }
            ("PATCH", _, Some(at)) if service.patch => {
                let item = &mut items[at];
                for (field, value) in body.as_object().into_iter().flatten() {
                    if service.path == "cfd_tunnel" && field == "config_src"
                        || field == "origin_connection_limit" && value.is_null()
                    {
                        continue;
                    }
                    item[field] = match (
                        service.emptied.contains(&field.as_str()) && value == "",
                        value,
                    ) {
                        (true, _) => Value::Null,
                        (false, Value::Object(fields))
                            if field == "origin" && item[field].is_object() =>
                        {
                            let mut merged = item[field].clone();
                            let merging = merged.as_object_mut().unwrap();
                            if fields.contains_key("service_id") {
                                merging
                                    .retain(|field, _| !["host", "port"].contains(&field.as_str()));
                            } else if fields.contains_key("host") {
                                merging.remove("service_id");
                            }
                            merging.extend(fields.clone());
                            merged
                        }
                        (false, value) => value.clone(),
                    };
                }
                sort(service, item, body);
                if service.public_origin {
                    as_hyperdrive_keeps(item);
                }
                if let Some(field) = service.ready {
                    item[field] = json!("pending");
                    item["settling"] = json!(pending_reads);
                }
                ok(shown(item.clone(), false))
            }
            ("DELETE", _, Some(_)) if holding => fail(409, 1005),
            ("DELETE", _, Some(_)) if service.path == "cfd_tunnel" && connected => fail_saying(
                400,
                1022,
                "This tunnel has active connections. Please stop all cloudflared replicas, or wait a few minutes for connections to close, then try again.",
            ),
            ("DELETE", _, Some(at)) if let Some(field) = service.soft => {
                if items[at][field].is_null() {
                    items[at][field] = json!(now.clone());
                }
                ok(items[at].clone())
            }
            ("DELETE", _, Some(at)) => match deletion {
                Some(Deletion::Refused) => fail(400, 1000),
                Some(Deletion::Accepted(lingering)) => {
                    items[at]["lingering"] = json!(lingering);
                    ResponseTemplate::new(202)
                }
                Some(Deletion::GoneAlready) => {
                    items.remove(at);
                    fail(gone, code)
                }
                None if service.deleted == 202 => {
                    items.remove(at);
                    ResponseTemplate::new(202)
                }
                None => ok(json!({service.id: items.remove(at)[service.id]})),
            },
            ("DELETE", _, None) => fail(gone, code),
            _ => panic!("the simulator has no {method} for {path}"),
        })
    }

    /// An AI Search instance that somebody made.
    pub fn keep_search(&mut self, name: &str) {
        let made = json!({
            "id": name, "created_at": self.now(), "created_by": "someone@example.com",
            "chunk_size": 1024, "chunk_overlap": 10, "custom_metadata": [], "reranking": false,
            "index_method": {"vector": true, "keyword": true}, "sync_interval": 86400,
            "embedding_model": "@cf/qwen/qwen3-embedding-0.6b", "type": null, "source": null, "source_params": null,
        });
        self.plain
            .entry(SEARCHES.to_owned())
            .or_default()
            .push(made);
    }

    fn searches(
        &mut self,
        method: &str,
        parts: &[&str],
        req: &Request,
        body: &Value,
    ) -> ResponseTemplate {
        let lose = method == "POST" && std::mem::take(&mut self.lose_next_create);
        let all = self.plain.entry(SEARCHES.to_owned()).or_default();
        let at = |id: &str| all.iter().position(|one| one["id"] == id);
        match (method, parts) {
            ("GET", []) => {
                let asked = query(req, "search").unwrap_or_default();
                let mut found = all.clone();
                found.retain(|one| one["id"].as_str().unwrap().contains(&asked));
                page(req, found, 20, (1, 100)).unwrap()
            }
            ("POST", []) => {
                let id = body["id"].as_str().unwrap().to_owned();
                if body["source"] == "https://example.com" {
                    return fail_saying(400, 7103, "sitemap_requires_owned_zone");
                }
                if at(&id).is_some() {
                    return fail_saying(400, 7022, "ai_search_with_this_name_already_exist");
                }
                let mut deleting = self.searches_deleting.iter();
                if let Some(at) = deleting.position(|(name, _)| *name == id) {
                    return match self.searches_deleting.remove(at).1 {
                        7022 => fail_saying(400, 7022, "ai_search_with_this_name_already_exist"),
                        code => fail_saying(409, code, "ai_search_instance_deletion_in_progress"),
                    };
                }
                self.keep_search(&id);
                let made = self.plain.get_mut(SEARCHES).unwrap().last_mut().unwrap();
                for (field, value) in body.as_object().unwrap() {
                    made[field] = value.clone();
                }
                match lose {
                    true => fail(500, 10000),
                    false => ResponseTemplate::new(201).set_body_json(
                        json!({"success": true, "errors": [], "messages": [], "result": made}),
                    ),
                }
            }
            ("GET", [id]) => {
                let now = at(id).map(|at| all[at].clone());
                match self.searches_read.get(*id).cloned().or(now) {
                    Some(read) => {
                        self.searches_read.insert((*id).to_owned(), read.clone());
                        ok(read)
                    }
                    None => fail_saying(404, 7002, "ai_search_not_found"),
                }
            }
            (_, [id]) => match (method, at(id)) {
                (_, None) => fail_saying(404, 7002, "ai_search_not_found"),
                ("PUT", Some(at)) => {
                    for (field, value) in body.as_object().unwrap() {
                        assert!(all[at].get(field).is_some(), "AI Search has no {field}");
                        assert!(
                            !["id", "type"].contains(&field.as_str()),
                            "{field} is not in the update"
                        );
                        if field == "embedding_model" && all[at][field] != *value {
                            return fail_saying(
                                400,
                                7001,
                                "embedding_model cannot be changed on an existing instance; create a new instance to use a different embedding model",
                            );
                        }
                        all[at][field] = value.clone();
                    }
                    ok(all[at].clone())
                }
                ("DELETE", Some(at)) => {
                    if std::mem::take(&mut self.search_changing) {
                        let said = "instance_status_modified_concurrently_please_retry";
                        return fail_saying(409, 7104, said);
                    }
                    let again = [7022, 7124].map(|code| ((*id).to_owned(), code));
                    self.searches_deleting.extend(again);
                    ok(all.remove(at))
                }
                _ => panic!("AI Search has no {method} for an instance"),
            },
            _ => panic!("the simulator has no {method} for {parts:?} of AI Search"),
        }
    }

    /// What the flags of an app answer, and where an app differs from other
    /// kinds.
    fn flags(
        &mut self,
        method: &str,
        parts: &[&str],
        req: &Request,
        body: &Value,
    ) -> Option<ResponseTemplate> {
        let said = |status: u16, said: &str| {
            Some(ResponseTemplate::new(status).set_body_json(json!({
                "success": false, "messages": [], "result": null, "errors": [{"message": said}],
            })))
        };
        let apps = self.plain.entry("flagship/apps".to_owned()).or_default();
        let known = parts
            .first()
            .is_none_or(|app| apps.iter().any(|a| a["id"] == *app));
        if !known {
            return said(404, "App not found");
        }
        let (app, key) = match (method, parts) {
            ("GET", []) => return Some(ok(json!(apps))),
            ("DELETE", [app]) => {
                let bound = |script: &Script| {
                    let bindings = script.metadata["bindings"].as_array().into_iter().flatten();
                    bindings
                        .into_iter()
                        .any(|b| b["type"] == "flagship" && b["app_id"] == *app)
                };
                let scripts: Vec<&str> = (self.scripts.iter())
                    .filter(|(_, script)| bound(script))
                    .map(|(name, _)| name.as_str())
                    .collect();
                if !scripts.is_empty() {
                    let scripts = scripts.join(", ");
                    return said(
                        409,
                        &format!(
                            "Cannot delete app '{app}': it is referenced by Worker script(s): {scripts}"
                        ),
                    );
                }
                self.plain.remove(&format!("flagship/apps/{app}/flags"));
                return None;
            }
            (_, [app, "flags"]) => (app, ""),
            (_, [app, "flags", key]) => (app, *key),
            _ => return None,
        };
        let page = self.per_page_cap.unwrap_or(200);
        let lose = method == "POST" && std::mem::take(&mut self.lose_next_create);
        let flags = self
            .plain
            .entry(format!("flagship/apps/{app}/flags"))
            .or_default();
        let at = flags.iter().position(|flag| flag["key"] == key);
        if ["POST", "PUT"].contains(&method) {
            if !body["rules"].is_array() {
                return said(
                    400,
                    "Validation error: Invalid input: expected array, received undefined",
                );
            }
            let served = body["rules"].as_array().into_iter().flatten();
            let served = served.map(|rule| &rule["serve_variation"]);
            for name in served.chain([&body["default_variation"]]) {
                assert!(
                    body["variations"].get(name.as_str().unwrap()).is_some(),
                    "{body}"
                );
            }
        }
        match (method, at) {
            ("GET", None) if key.is_empty() => {
                let from: usize = query(req, "cursor").map_or(0, |at| at.parse().unwrap());
                let listed: Vec<Value> = flags.iter().skip(from).take(page).cloned().collect();
                let next = from + listed.len();
                let cursor = (next < flags.len()).then(|| next.to_string());
                Some(ResponseTemplate::new(200).set_body_json(json!({
                    "success": true, "errors": [], "messages": [], "result": listed,
                    "result_info": {"count": listed.len(), "cursor": cursor},
                })))
            }
            ("POST", _) if flags.iter().any(|flag| flag["key"] == body["key"]) => {
                said(409, "Flag already exists")
            }
            ("POST", _) => {
                flags.push(body.clone());
                match lose {
                    true => Some(fail(500, 10000)),
                    false => Some(ResponseTemplate::new(201).set_body_json(
                        json!({"success": true, "errors": [], "messages": [], "result": body}),
                    )),
                }
            }
            (_, None) => said(404, "Flag not found"),
            ("PUT", Some(at)) => {
                flags[at] = body.clone();
                Some(ok(body.clone()))
            }
            ("DELETE", Some(at)) => Some(ok(flags.remove(at))),
            (_, Some(at)) => Some(ok(flags[at].clone())),
        }
    }

    /// One made by hand in a Secrets Store, which is made if missing.
    pub fn keep_secret(&mut self, store: &str, name: &str) {
        let stores = self
            .plain
            .entry("secrets_store/stores".to_owned())
            .or_default();
        if !stores.iter().any(|made| made["id"] == store) {
            stores.push(json!({"id": store, "name": "default_secrets_store"}));
        }
        let id = self.id(32);
        let secret = json!({"id": id, "name": name, "store_id": store, "status": "active", "scopes": ["workers"]});
        let secrets = format!("secrets_store/stores/{store}/secrets");
        self.plain.entry(secrets).or_default().push(secret);
    }

    fn id(&mut self, width: usize) -> String {
        self.next += 1;
        format!("{:0width$x}", self.next)
    }

    /// Later than every one before.
    pub fn now(&mut self) -> String {
        self.next += 1;
        created_at(self.next)
    }

    fn bucket_json(name: &str, b: &Bucket) -> Value {
        json!({"name": name, "storage_class": b.storage_class, "location": b.location, "creation_date": b.created})
    }

    fn database_json(id: &str, db: &Database) -> Value {
        json!({
            "uuid": id, "name": db.name, "version": "production", "created_at": "2026-12-17T00:00:00Z",
            "read_replication": {"mode": if db.read_replication { "auto" } else { "disabled" }},
        })
    }

    fn listed_database_json(id: &str, db: &Database) -> Value {
        json!({"uuid": id, "name": db.name, "version": "production", "created_at": "2026-12-17T00:00:00Z", "file_size": 0})
    }

    fn consumer_json(&self, queue: &str) -> Option<Value> {
        let consumer = self.consumers.get(queue)?;
        Some(json!({
            "consumer_id": consumer.id,
            "script": consumer.script,
            "type": "worker",
            "queue_name": self.queues.get(queue).map(|q| q.name.clone()),
            "settings": consumer.settings,
            "dead_letter_queue": consumer.dead_letter_queue.clone().unwrap_or_default(),
        }))
    }

    fn queue_json(&self, id: &str, q: &Queue) -> Value {
        let mut settings = json!({});
        if let Some(delay) = q.delivery_delay {
            settings["delivery_delay"] = json!(delay);
        }
        if let Some(retention) = q.message_retention_period {
            settings["message_retention_period"] = json!(retention);
        }
        let consumers: Vec<Value> = self.consumer_json(id).into_iter().collect();
        json!({
            "queue_id": id, "queue_name": q.name, "settings": settings,
            "consumers_total_count": consumers.len(), "consumers": consumers, "producers": [],
        })
    }

    fn consumer_from(id: String, body: &Value) -> Consumer {
        Consumer {
            id,
            script: body["script_name"].as_str().unwrap().to_owned(),
            settings: body.get("settings").cloned().unwrap_or(json!({})),
            dead_letter_queue: body["dead_letter_queue"].as_str().map(str::to_owned),
        }
    }

    fn check_consumer(&self, body: &Value) -> Option<ResponseTemplate> {
        assert_eq!(body["type"], "worker");
        let script = body["script_name"].as_str().unwrap();
        if !self.scripts.contains_key(script) {
            return Some(fail(400, 11001));
        }
        let limits = [
            ("batch_size", 1, 100),
            ("max_retries", 0, 100),
            ("max_wait_time_ms", 0, 60_000),
            ("retry_delay", 0, 86_400),
            ("max_concurrency", 1, 250),
        ];
        for (key, low, high) in limits {
            if let Some(value) = body["settings"][key].as_u64()
                && !(low..=high).contains(&value)
            {
                return Some(fail(400, 11004));
            }
        }
        if let Some(name) = body["dead_letter_queue"].as_str()
            && !self.queues.values().any(|q| q.name == name)
        {
            return Some(fail(404, 11000));
        }
        None
    }

    pub fn respond(&mut self, req: &Request) -> ResponseTemplate {
        if req.url.path().starts_with("/v2/") {
            if req.method.as_str() == "DELETE" {
                self.writes.push(format!("DELETE {}", req.url.path()));
            }
            if self.containers.hides_images && req.url.path().ends_with("/tags/list") {
                return fail(500, 1000);
            }
            return self.containers.registry.answer(req);
        }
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
        if req.url.path() == format!("{prefix}workers/assets/upload") {
            assert_eq!(query(req, "base64").as_deref(), Some("true"));
            let session = req.headers["authorization"].to_str().unwrap();
            self.writes.push("POST workers/assets/upload".into());
            let name = session.trim_start_matches("Bearer session-");
            if self.taken_during_asset_upload
                && let Some(script) = self.scripts.get_mut(name)
            {
                script.metadata["tags"] = json!(["someone-else"]);
            }
            return ok(json!({"jwt": session.replace("Bearer session", "completed")}));
        }
        let Some(path) = req.url.path().strip_prefix(&prefix) else {
            panic!("a request outside the account: {}", req.url.path());
        };
        let path = path.to_owned();
        let method = req.method.as_str().to_owned();
        assert_eq!(
            req.headers["authorization"].to_str().unwrap(),
            "Bearer test-credential"
        );
        if method == "DELETE" && path.starts_with("mtls_certificates/") && self.mtls_busy > 0 {
            self.mtls_busy -= 1;
            return fail(400, 1476);
        }
        if method == "DELETE"
            && let Some(id) = path.strip_prefix("mtls_certificates/")
            && self
                .scripts
                .values()
                .any(|s| s.metadata.to_string().contains(id))
        {
            return fail(400, 1476);
        }
        let failing = self.fail_once.as_deref();
        if failing.is_some_and(|failing| format!("{method} {path}").starts_with(failing)) {
            self.fail_once = None;
            return fail(500, 10013);
        }
        if method != "GET" {
            self.writes.push(format!("{method} {path}"));
        } else {
            self.reads.push(path.clone());
        }
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        if let Some(rest) = path.strip_prefix(SEARCHES) {
            let parts: Vec<&str> = rest.split('/').skip(1).collect();
            return self.searches(&method, &parts, req, &body);
        }
        if let Some(answer) = self.plain(&method, &path, req, &body) {
            return answer;
        }
        let segments: Vec<&str> = path.split('/').collect();
        let refused = || fail(400, 10001);
        if let ["workers", "scripts", _, below @ ..] = segments.as_slice()
            && self.refuses == Some((method.as_str(), below.first().unwrap_or(&"")))
        {
            return fail(400, 10021);
        }
        match (method.as_str(), segments.as_slice()) {
            (_, ["containers", "applications", rest @ ..]) => {
                let (id, now) = (self.id(12), self.now());
                let namespaces = &self.namespaces;
                let enabled = |id: &str| namespaces.get(id).is_some_and(|n| n.use_containers);
                self.containers.respond(&method, rest, &body, enabled, id, now)
            }
            ("POST", ["containers", "registries", "registry.cloudflare.com", "credentials"]) => {
                assert_eq!(body["expiration_minutes"], 15);
                ok(json!({"username": StandIn::USERNAME, "password": StandIn::PASSWORD}))
            }
            ("GET", ["workers", "durable_objects", "namespaces"]) => {
                let all = self.namespaces.iter();
                let all = all.map(|(id, n)| {
                    let mut item = json!({
                        "id": id, "name": format!("{}_{}", n.script, n.class), "script": n.script,
                        "class": n.class, "use_sqlite": n.use_sqlite,
                    });
                    if n.use_containers {
                        item["use_containers"] = json!(true);
                    }
                    item
                });
                page(req, all.collect(), 20, (1, 1000)).unwrap_or_else(refused)
            }
            ("GET", ["storage", "kv", "namespaces"]) => {
                let items = self
                    .kv
                    .iter()
                    .map(|(id, ns)| json!({"id": id, "title": ns.title, "jurisdiction": ns.jurisdiction}))
                    .collect();
                page(req, items, 20, (1, 1000)).unwrap_or_else(refused)
            }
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
                        ok(json!({}))
                    }
                    None => fail(404, 10013),
                }
            }
            ("DELETE", ["storage", "kv", "namespaces", id]) => match self.kv.remove(*id) {
                Some(_) => ok(json!({})),
                None => fail(404, 10013),
            },
            ("GET", ["queues"]) => {
                let names: Vec<String> = req
                    .url
                    .query_pairs()
                    .filter(|(k, _)| k == "name")
                    .map(|(_, v)| v.into_owned())
                    .collect();
                let items = self
                    .queues
                    .iter()
                    .filter(|(_, q)| names.is_empty() || names.contains(&q.name))
                    .map(|(id, q)| self.queue_json(id, q))
                    .collect();
                page(req, items, 100, (1, 500)).unwrap_or_else(refused)
            }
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
                let json = self.queue_json(&id, &queue);
                self.queues.insert(id, queue);
                ok(json)
            }
            ("PATCH", ["queues", id]) => {
                let Some(q) = self.queues.get_mut(*id) else {
                    return fail(404, 11000);
                };
                if let Some(delay) = body["settings"]["delivery_delay"].as_u64() {
                    q.delivery_delay = Some(delay as u32);
                }
                if let Some(retention) = body["settings"]["message_retention_period"].as_u64() {
                    q.message_retention_period = Some(retention as u32);
                }
                let q = q.clone();
                ok(self.queue_json(id, &q))
            }
            ("GET", ["queues", id]) => match self.queues.get(*id) {
                Some(q) => ok(self.queue_json(id, q)),
                None => fail(404, 11000),
            },
            ("DELETE", ["queues", id])
                if self.queues.get(*id).is_some_and(|queue| {
                    let mut scripts = self.scripts.values();
                    scripts.any(|script| script.bound("queue", "queue_name").any(|q| q == queue.name))
                }) =>
            {
                fail(400, 11005)
            }
            ("DELETE", ["queues", id]) => match self.queues.remove(*id) {
                Some(_) => {
                    self.consumers.remove(*id);
                    done()
                }
                None => fail(404, 11000),
            },
            ("GET", ["queues", id, "consumers"]) => {
                if !self.queues.contains_key(*id) {
                    return fail(404, 11000);
                }
                ok(json!(self.consumer_json(id).into_iter().collect::<Vec<_>>()))
            }
            ("POST", ["queues", id, "consumers"]) => {
                if !self.queues.contains_key(*id) {
                    return fail(404, 11000);
                }
                if let Some(refusal) = self.check_consumer(&body) {
                    return refusal;
                }
                if self.consumers.contains_key(*id) {
                    return fail(409, 11007);
                }
                let consumer = self.id(32);
                self.consumers
                    .insert(id.to_string(), Self::consumer_from(consumer, &body));
                ok(self.consumer_json(id).unwrap())
            }
            ("PUT", ["queues", id, "consumers", consumer]) => {
                if !self.queues.contains_key(*id) {
                    return fail(404, 11000);
                }
                if let Some(refusal) = self.check_consumer(&body) {
                    return refusal;
                }
                if self.consumers.get(*id).is_some_and(|c| c.id != *consumer) {
                    return fail(409, 11007);
                }
                self.consumers
                    .insert(id.to_string(), Self::consumer_from(consumer.to_string(), &body));
                ok(self.consumer_json(id).unwrap())
            }
            ("DELETE", ["queues", id, "consumers", consumer]) => {
                match self.consumers.get(*id) {
                    Some(c) if c.id == *consumer => {
                        self.consumers.remove(*id);
                        done()
                    }
                    _ => fail(404, 11000),
                }
            }
            ("GET", ["r2", "buckets"]) => {
                let contains = query(req, "name_contains").unwrap_or_default();
                let per_page: usize = query(req, "per_page").map_or(20, |n| n.parse().unwrap());
                if !(1..=1000).contains(&per_page) {
                    return refused();
                }
                let after = query(req, "cursor").unwrap_or_default();
                let matching: Vec<(&String, &Bucket)> = self
                    .buckets
                    .iter()
                    .filter(|(name, _)| name.contains(&contains))
                    .collect();
                let page: Vec<Value> = matching
                    .iter()
                    .filter(|(name, _)| after.is_empty() || name.as_str() > after.as_str())
                    .take(per_page)
                    .map(|(name, b)| Self::bucket_json(name, b))
                    .collect();
                let last = page.last().and_then(|b| b["name"].as_str()).unwrap_or_default();
                let more = matching.iter().any(|(name, _)| name.as_str() > last) && page.len() == per_page;
                ResponseTemplate::new(200).set_body_json(json!({
                    "success": true, "errors": [], "messages": [],
                    "result": {"buckets": page},
                    "result_info": {
                        "cursor": if more { last } else { "" },
                        "per_page": per_page,
                        "total_count": self.buckets.len(),
                    },
                }))
            }
            ("POST", ["r2", "buckets"]) => {
                let name = body["name"].as_str().unwrap().to_owned();
                if self.buckets.contains_key(&name) {
                    return fail(409, 10004);
                }
                let bucket = Bucket {
                    storage_class: body["storageClass"].as_str().unwrap_or("Standard").to_owned(),
                    location: body["locationHint"].as_str().map(str::to_owned),
                    objects: 0,
                    created: self.now(),
                };
                let json = Self::bucket_json(&name, &bucket);
                self.buckets.insert(name, bucket);
                ok(json)
            }
            ("PATCH", ["r2", "buckets", name]) => {
                let class = req.headers["cf-r2-storage-class"].to_str().unwrap().to_owned();
                match self.buckets.get_mut(*name) {
                    Some(b) => {
                        b.storage_class = class;
                        ok(Self::bucket_json(name, b))
                    }
                    None => fail(404, 10006),
                }
            }
            ("DELETE", ["r2", "buckets", name]) => match self.buckets.get(*name) {
                Some(bucket) if bucket.objects > 0 => fail(409, 10008),
                Some(_) => {
                    self.buckets.remove(*name);
                    ok(json!({}))
                }
                None => fail(404, 10006),
            },
            ("GET", ["d1", "database"]) => {
                let name = query(req, "name").unwrap_or_default();
                let items = self
                    .databases
                    .iter()
                    .filter(|(_, db)| db.name.contains(&name))
                    .map(|(id, db)| Self::listed_database_json(id, db))
                    .collect();
                page(req, items, 1000, (10, 10_000)).unwrap_or_else(refused)
            }
            ("GET", ["d1", "database", id]) => match self.databases.get(*id) {
                Some(db) => ok(Self::database_json(id, db)),
                None => fail(404, 7404),
            },
            ("POST", ["d1", "database"]) => {
                let name = body["name"].as_str().unwrap().to_owned();
                if self.databases.values().any(|db| db.name == name) {
                    return fail(400, 7502);
                }
                let id = format!("{:0>8}-0000-4000-8000-{:0>12}", self.id(8), self.next);
                let db = Database {
                    name,
                    read_replication: body["read_replication"]["mode"] == "auto",
                    location: body["primary_location_hint"].as_str().map(str::to_owned),
                };
                let json = Self::database_json(&id, &db);
                self.databases.insert(id, db);
                ok(json)
            }
            ("GET", ["d1", "database", _, "time_travel", "bookmark"]) => {
                ok(json!({"bookmark": format!("bookmark-{}", self.next)}))
            }
            ("POST", ["d1", "database", id, "query"]) => {
                if !self.databases.contains_key(*id) {
                    return fail(404, 7404);
                }
                let sql = body["sql"].as_str().unwrap_or_default();
                match self.query(id, sql) {
                    Ok(_) if self.migration_replies_are_lost && sql.contains("INSERT") => {
                        ResponseTemplate::new(502)
                    }
                    Ok(rows) => ok(json!([{"results": rows, "success": true, "meta": {}}])),
                    Err(refused) => {
                        let message = refused.to_string().replace("D1_ERROR: ", "");
                        fail_saying(400, 7500, &message)
                    }
                }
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
            ("GET", ["vectorize", "v2", "indexes"]) => ok(json!(self
                .indexes
                .iter()
                .map(|(name, i)| json!({"name": name, "description": i.description, "config": {"dimensions": i.dimensions, "metric": i.metric}, "created_on": i.created, "modified_on": i.created}))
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
                    created: self.now(),
                };
                let json = json!({"name": name, "description": index.description, "config": {"dimensions": index.dimensions, "metric": index.metric}, "created_on": index.created, "modified_on": index.created});
                self.indexes.insert(name, index);
                ok(json)
            }
            ("GET", ["vectorize", "v2", "indexes", name, "metadata_index", "list"]) => {
                let Some(index) = self.indexes.get(*name) else {
                    return fail(404, 3000);
                };
                let listed = ok(json!({"metadataIndexes": index
                    .metadata
                    .iter()
                    .map(|(p, t)| json!({"propertyName": p, "indexType": t}))
                    .collect::<Vec<_>>()}));
                for (index, property, kind) in std::mem::take(&mut self.pending_metadata) {
                    if let Some(index) = self.indexes.get_mut(&index) {
                        match kind {
                            Some(kind) => index.metadata.insert(property, kind),
                            None => index.metadata.remove(&property),
                        };
                    }
                }
                listed
            }
            ("POST", ["vectorize", "v2", "indexes", name, "metadata_index", action]) => {
                if !self.indexes.contains_key(*name) {
                    return fail(404, 3000);
                }
                let property = body["propertyName"].as_str().unwrap().to_owned();
                let kind = match *action {
                    "create" => Some(body["indexType"].as_str().unwrap().to_owned()),
                    "delete" => None,
                    other => panic!("unexpected metadata index action {other}"),
                };
                self.pending_metadata.push((name.to_string(), property, kind));
                let mutation = format!("{:0>8}-0000-4000-8000-{:0>12}", self.id(8), self.next);
                ok(json!({"mutationId": mutation}))
            }
            ("DELETE", ["vectorize", "v2", "indexes", name]) => match self.indexes.remove(*name) {
                Some(_) => ok(Value::Null),
                None => fail(404, 3000),
            },
            ("GET", ["workflows"]) => {
                let per_page: usize = query(req, "per_page").map_or(10, |n| n.parse().unwrap());
                let page: usize = query(req, "page").map_or(1, |n| n.parse().unwrap());
                if !(1..=100).contains(&per_page) || page == 0 {
                    return refused();
                }
                let listed: Vec<Value> = (self.workflows.iter())
                    .skip((page - 1) * per_page)
                    .take(per_page)
                    .map(|(name, w)| json!({"name": name, "class_name": w.class_name, "script_name": w.script_name}))
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({
                    "success": true, "errors": [], "messages": [], "result": listed,
                    "result_info": {"count": listed.len(), "per_page": per_page, "page": page, "total_count": self.workflows.len()},
                }))
            }
            ("PUT", ["workflows", name]) => {
                let workflow = self.workflows.entry(name.to_string()).or_default();
                workflow.class_name = body["class_name"].as_str().unwrap_or_default().to_owned();
                workflow.script_name = body["script_name"].as_str().unwrap_or_default().to_owned();
                ok(json!({"name": name, "class_name": workflow.class_name, "script_name": workflow.script_name}))
            }
            ("GET", ["workflows", name]) => match self.workflows.get(*name) {
                Some(workflow) => ok(json!({"name": name, "class_name": workflow.class_name, "script_name": workflow.script_name})),
                None => fail(404, 10200),
            },
            ("DELETE", ["workflows", name]) => match self.workflows.remove(*name) {
                Some(_) => ok(json!({"status": "ok"})),
                None => fail(404, 10200),
            },
            ("GET", ["workflows", name, "instances"]) => {
                let Some(workflow) = self.workflows.get(*name) else {
                    return fail(404, 10200);
                };
                let per_page: usize = query(req, "per_page").map_or(50, |n| n.parse().unwrap());
                if !(1..=100).contains(&per_page) {
                    return refused();
                }
                let after = query(req, "cursor").unwrap_or_default();
                let page: Vec<(&String, &String)> = (workflow.instances.iter())
                    .filter(|(id, _)| after.is_empty() || id.as_str() > after.as_str())
                    .take(per_page)
                    .collect();
                let last = page.last().map(|(id, _)| id.as_str()).filter(|_| page.len() == per_page);
                ResponseTemplate::new(200).set_body_json(json!({
                    "success": true, "errors": [], "messages": [],
                    "result": page.iter().map(|(id, status)| json!({"id": id, "status": status})).collect::<Vec<_>>(),
                    "result_info": {"count": page.len(), "cursor": last.unwrap_or_default()},
                }))
            }
            ("GET", ["workers", "subdomain"]) => match &self.subdomain {
                Some(subdomain) => ok(json!({"subdomain": subdomain})),
                None => fail(404, 10007),
            },
            ("PUT", ["workers", "scripts", _]) if self.refuse_uploads => fail(500, 10013),
            ("PUT", ["workers", "scripts", name]) => {
                if self.uploads_left == Some(0) {
                    return fail(400, 10013);
                }
                self.uploads_left = self.uploads_left.map(|left| left - 1);
                let text = String::from_utf8_lossy(&req.body).into_owned();
                let mut metadata = text
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .find(|json| json.get("main_module").is_some())
                    .expect("the upload carries its metadata");
                let flags = metadata["compatibility_flags"].as_array().into_iter().flatten();
                if let Some(flag) = flags.filter_map(Value::as_str).find(|flag| *flag != "nodejs_compat") {
                    return ResponseTemplate::new(400).set_body_json(json!({
                        "success": false, "messages": [], "result": null,
                        "errors": [{"code": 10021, "message": format!("No such compatibility flag: {flag}")}],
                    }));
                }
                let tails = metadata["tail_consumers"].as_array().into_iter().flatten();
                if (tails.filter_map(|tail| tail["service"].as_str())).any(|tail| !self.scripts.contains_key(tail)) {
                    return fail(404, 10203);
                }
                if let Some(refused) = self.unbound(name, &metadata["bindings"]) {
                    return refused;
                }
                let services = self.plain.get("connectivity/directory/services");
                let services: Vec<&Value> = services.into_iter().flatten().collect();
                let bound = metadata["bindings"].as_array().into_iter().flatten();
                if (bound.filter(|binding| binding["type"] == "vpc_service"))
                    .any(|binding| !services.iter().any(|s| s["service_id"] == binding["service_id"]))
                {
                    return fail(400, 10180);
                }
                let mut secrets = BTreeMap::new();
                for binding in metadata["bindings"].as_array_mut().into_iter().flatten() {
                    if binding["type"] == "secret_text" {
                        let text = binding
                            .as_object_mut()
                            .and_then(|b| b.remove("text"))
                            .expect("a secret binding carries its text");
                        secrets.insert(
                            binding["name"].as_str().unwrap().to_owned(),
                            text.as_str().unwrap().to_owned(),
                        );
                    }
                }
                for binding in metadata["bindings"].as_array().into_iter().flatten() {
                    if binding["type"] == "d1" {
                        assert!(
                            binding.get("database_id").is_some() && binding.get("id").is_none(),
                            "a D1 binding names its database with database_id"
                        );
                    }
                }
                let modules = text
                    .split("form-data; name=\"")
                    .skip(1)
                    .filter_map(|part| part.split('"').next())
                    .filter(|name| *name != "metadata")
                    .map(str::to_owned)
                    .collect();
                if let Some(refused) = self.reconcile(name, &metadata["exports"], &text) {
                    return refused;
                }
                for class in metadata["containers"].as_array().into_iter().flatten() {
                    for namespace in self.namespaces.values_mut() {
                        namespace.use_containers |=
                            namespace.script == *name && class["class_name"] == namespace.class;
                    }
                }
                let id = self.id(32);
                let new = || Script { id, ..Script::default() };
                let script = self.scripts.entry(name.to_string()).or_insert_with(new);
                let kept: Vec<Value> = script.metadata["bindings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|old| old["type"] == "secret_text")
                    .filter(|old| !secrets.contains_key(old["name"].as_str().unwrap()))
                    .cloned()
                    .collect();
                script.secrets.extend(secrets);
                if !kept.is_empty() {
                    let bindings = metadata["bindings"].as_array_mut();
                    bindings.expect("bindings").extend(kept);
                }
                script.metadata = metadata;
                script.modules = modules;
                let names = script.names();
                let there = |name: String| Some((name.clone(), self.scripts.get(&name)?.id.clone()));
                let tied = names.into_iter().filter_map(there).collect();
                let script = self.scripts.get_mut(*name).unwrap();
                script.tied = tied;
                if text.contains("this Worker is being deployed") {
                    assert_eq!(script.metadata["bindings"], json!([]));
                    self.empty += 1;
                }
                ok(json!({}))
            }
            ("POST", ["workers", "workers"]) => {
                let name = body["name"].as_str().unwrap().to_owned();
                if self.taken || self.scripts.contains_key(&name) {
                    return fail_saying(409, 10040, "already exists");
                }
                let id = self.id(32);
                let answer = json!({"id": id, "name": name, "tags": body["tags"]});
                let metadata = json!({"tags": body["tags"]});
                self.scripts.insert(name, Script { id, metadata, ..Script::default() });
                ok(answer)
            }
            ("POST", ["workers", "scripts", name, "assets-upload-session"]) => {
                let id = self.id(32);
                let new = || Script { id, ..Script::default() };
                let script = self.scripts.entry(name.to_string()).or_insert_with(new);
                script.assets = body["manifest"].clone();
                let hashes: Vec<Value> = (body["manifest"].as_object().into_iter())
                    .flat_map(|files| files.values().map(|file| file["hash"].clone()))
                    .collect();
                ok(json!({"jwt": format!("session-{name}"), "buckets": [hashes]}))
            }
            ("GET", ["workers", "scripts", name, "secrets"]) => match self.scripts.get(*name) {
                Some(script) => ok(script
                    .secrets
                    .keys()
                    .map(|name| json!({"name": name, "type": "secret_text"}))
                    .collect()),
                None => fail(404, 10007),
            },
            ("DELETE", ["workers", "scripts", name, "secrets", secret]) => {
                assert_eq!(query(req, "url_encoded").as_deref(), Some("true"));
                let Some(script) = self.scripts.get_mut(*name) else {
                    return fail(404, 10007);
                };
                script.secrets.remove(*secret);
                if let Some(bindings) = script.metadata["bindings"].as_array_mut() {
                    bindings.retain(|binding| binding["name"] != *secret);
                }
                script.metadata["annotations"] = json!({"workers/triggered_by": "secret"});
                ok(Value::Null)
            }
            ("GET", ["workers", "scripts", name, "deployments"]) => match self.scripts.get(*name) {
                Some(script) if script.metadata.get("main_module").is_none() => {
                    ok(json!({"deployments": []}))
                }
                Some(_) => ok(json!({"deployments": [{"versions": [{"percentage": 100, "version_id": "ab12"}]}]})),
                None => fail(404, 10007),
            },
            ("GET", ["workers", "workers", name]) => match self.scripts.get(*name) {
                Some(script) => ok(json!({
                    "id": script.id, "name": name,
                    "tags": script.metadata.get("tags").cloned().unwrap_or(json!([])),
                    "subdomain": {"enabled": script.workers_dev, "previews_enabled": false},
                    "tail_consumers": script.tails().map(|name| json!({"name": name})).collect::<Vec<_>>(),
                    "created_on": "2026-12-17T00:00:00Z", "updated_on": "2026-12-17T00:00:00Z",
                })),
                None => fail(404, 10007),
            },
            ("PATCH", ["workers", "workers", name]) => {
                let Some(script) = self.scripts.get_mut(*name) else {
                    return fail(404, 10007);
                };
                if body["tags"].as_array().is_some_and(|tags| tags.len() > 10) {
                    return fail(403, 100103);
                }
                script.metadata["tags"] = body["tags"].clone();
                ok(json!({"id": script.id, "name": name, "tags": body["tags"]}))
            }
            ("GET", ["workers", "workers", name, "versions", id]) => match self.scripts.get(*name) {
                Some(script) => ok(json!({
                    "id": id, "number": 1, "annotations": script.metadata["annotations"],
                    "bindings": script.metadata["bindings"],
                })),
                None => fail(404, 10007),
            },
            // Wrangler still posts to this deprecated endpoint.
            // https://developers.cloudflare.com/api/workers/legacy/scripts/subdomain/methods/create/
            // https://github.com/cloudflare/workers-sdk/blob/b1ced56e11378efe3742c6eb51f96e70d572f0a4/packages/deploy-helpers/src/triggers/deploy.ts#L824-L840
            ("POST", ["workers", "scripts", name, "subdomain"]) => {
                let Some(script) = self.scripts.get_mut(*name) else {
                    return fail(404, 10007);
                };
                assert_eq!(body["previews_enabled"], false);
                script.workers_dev = body["enabled"].as_bool().unwrap();
                ok(json!({"enabled": script.workers_dev, "previews_enabled": false}))
            }
            ("GET", ["workers", "scripts", name, "schedules"]) => match self.scripts.get(*name) {
                Some(script) => ok(json!({"schedules": script
                    .schedules
                    .iter()
                    .map(|cron| json!({"cron": cron}))
                    .collect::<Vec<_>>()})),
                None => fail(404, 10007),
            },
            ("PUT", ["workers", "scripts", name, "schedules"]) => {
                let Some(script) = self.scripts.get_mut(*name) else {
                    return fail(404, 10007);
                };
                let crons: Vec<String> = (body.as_array().unwrap().iter())
                    .map(|s| s["cron"].as_str().unwrap().to_owned())
                    .collect();
                if let Some(wrong) = crons.iter().find(|c| c.split_whitespace().count() != 5) {
                    return fail_saying(400, 10100, &format!("invalid cron string: {wrong}"));
                }
                script.schedules = crons;
                ok(json!({"schedules": body}))
            }
            ("GET", ["workers", "scripts", name, "references"]) if !self.scripts.contains_key(*name) => {
                fail(404, 10007)
            }
            ("GET", ["workers", "scripts", name, "references"]) => {
                let users = |by: fn(&Script) -> Vec<&str>| -> Vec<Value> {
                    let all = self.scripts.iter().filter(|(_, script)| by(script).contains(name));
                    all.map(|(user, _)| json!({"name": "O", "service": user})).collect()
                };
                ok(json!({
                    "services": {"incoming": users(|s| s.calls().collect()), "outgoing": []},
                    "durable_objects": users(|s| s.hosts().collect()),
                    "domains": [],
                }))
            }
            ("GET", ["workers", "tails", "by-consumer", name]) => {
                let tailed = (self.scripts.iter()).filter(|(_, s)| s.tails().any(|s| s == *name));
                ok(json!(tailed.map(|(user, _)| json!({"producer": {"script": user}})).collect::<Vec<_>>()))
            }
            ("DELETE", ["workers", "workers", name]) if query(req, "force").is_some() => {
                if self.consumers.values().any(|c| c.script == *name) {
                    return fail(403, 10064);
                }
                self.namespaces.retain(|_, namespace| namespace.script != *name);
                match self.scripts.remove(*name) {
                    Some(_) => ok(Value::Null),
                    None => fail(404, 10007),
                }
            }
            ("DELETE", ["workers", "workers", name]) => {
                if self.domains.values().any(|(_, service, _)| service == name) {
                    return fail(400, 100117);
                }
                if self.consumers.values().any(|c| c.script == *name) {
                    return fail(400, 11002);
                }
                if self.scripts.values().any(|script| script.tails().any(|s| s == *name)) {
                    return fail(422, 100109);
                }
                let used = |by: fn(&Script) -> Vec<&str>| {
                    let mut others = self.scripts.iter().filter(|(other, _)| other != name);
                    others.any(|(_, script)| by(script).contains(name))
                };
                if used(|script| script.calls().collect()) {
                    if let Some(leaves) = &self.leaves {
                        self.scripts.remove(leaves);
                    }
                    return fail(400, 10142);
                }
                if used(|script| script.hosts().collect()) {
                    return fail(403, 10064);
                }
                self.namespaces.retain(|_, namespace| namespace.script != *name);
                match self.scripts.remove(*name) {
                    Some(_) => ok(Value::Null),
                    None => fail(404, 10007),
                }
            }
            ("GET", ["workers", "domains"]) => {
                let hostname = query(req, "hostname");
                let service = query(req, "service");
                ok(json!(self
                    .domains
                    .iter()
                    .filter(|(_, (host, s, _))| hostname.as_ref().is_none_or(|h| h == host) && service.as_ref().is_none_or(|v| v == s))
                    .map(|(id, (host, service, zone))| json!({"id": id, "hostname": host, "service": service, "zone_id": zone, "zone_name": self.zones.get(zone), "enabled": true}))
                    .collect::<Vec<_>>()))
            }
            ("PUT", ["workers", "domains"]) => {
                let hostname = body["hostname"].as_str().unwrap().to_owned();
                let zone = body["zone_id"].as_str().unwrap().to_owned();
                let zone_name = self.zones.get(&zone).expect("a known zone").clone();
                assert!(hostname == zone_name || hostname.ends_with(&format!(".{zone_name}")));
                if let Some(name) = body["zone_name"].as_str() {
                    assert_eq!(name, zone_name, "the zone name matches its ID");
                }
                assert!(body.get("environment").is_none(), "environment is deprecated");
                assert_eq!(body["enabled"], true, "a domain routes its hostname");
                assert_eq!(body["previews_enabled"], false, "a domain routes no previews");
                let service = body["service"].as_str().unwrap().to_owned();
                assert!(self.scripts.contains_key(&service), "a domain for a missing Worker");
                let existing = self
                    .domains
                    .iter()
                    .find(|(_, (host, _, _))| *host == hostname)
                    .map(|(id, _)| id.clone());
                let id = existing.unwrap_or_else(|| self.id(32));
                self.domains.insert(id.clone(), (hostname.clone(), service.clone(), zone.clone()));
                ok(json!({"id": id, "hostname": hostname, "service": service, "zone_id": zone, "zone_name": zone_name, "enabled": true}))
            }
            ("DELETE", ["workers", "domains", id]) => match self.domains.remove(*id) {
                Some(_) => done(),
                None => fail(404, 100116),
            },
            ("GET", ["cfd_tunnel", tunnel, "token"]) => {
                let tunnels = self.plain.get("cfd_tunnel").into_iter().flatten();
                match tunnels.into_iter().find(|t| t["id"] == *tunnel) {
                    Some(_) => ok(json!(format!("tunnel-token-{tunnel}"))),
                    None => fail(404, 1003),
                }
            }
            _ => panic!("unexpected Cloudflare call {method} {path}"),
        }
    }
}

const INDEX: &str = "import * as b from './bindings.js';";
const BINDINGS: &str = "export function fetch() {}";

pub fn write_module(dir: &std::path::Path, wasm: &[u8]) {
    std::fs::write(dir.join("index.js"), INDEX).unwrap();
    std::fs::write(dir.join("bindings.js"), BINDINGS).unwrap();
    std::fs::write(dir.join("index_bg.wasm"), wasm).unwrap();
}

/// Runs `deploy` with a module for a handler that is given `B`, without
/// compiling the program.
pub async fn prebuilt<B: spelter::Bindings<crate::worker::Worker>, T>(
    deploy: impl Future<Output = T>,
) -> T {
    with_module(&[&B::CONTRACT], deploy).await
}

pub async fn with_module<T>(
    contracts: &[&spelter::BindingContract],
    deploy: impl Future<Output = T>,
) -> T {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    for contract in contracts {
        wasm.extend_from_slice(&crate::build::evidence(contract)[8..]);
    }
    let modules = std::env::current_exe().unwrap().with_file_name("modules");
    let all = [INDEX.as_bytes(), BINDINGS.as_bytes(), &wasm].concat();
    let kept = modules.join(spelter::Artifact::content_digest(all));
    if !kept.is_dir() {
        std::fs::create_dir_all(&modules).unwrap();
        let new = tempfile::tempdir_in(&modules).unwrap();
        write_module(new.path(), &wasm);
        let _ = std::fs::rename(new.path(), &kept);
    }
    let module = spelter::Artifact::from_path(&kept).unwrap();
    crate::build::PREBUILT.scope(module, deploy).await
}

/// Behind a local server.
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

#[test]
fn a_path_fits_a_template_with_a_parent_and_names_the_object() {
    let secrets = "secrets_store/stores/{store_id}/secrets";
    let fits = |template, path| collection(template, path);
    assert_eq!(
        fits(secrets, "secrets_store/stores/s1/secrets"),
        Some(("secrets_store/stores/s1/secrets".into(), String::new()))
    );
    assert_eq!(
        fits(secrets, "secrets_store/stores/s1/secrets/k1"),
        Some(("secrets_store/stores/s1/secrets".into(), "k1".into()))
    );
    assert_eq!(
        fits("secrets_store/stores", "secrets_store/stores/s1/secrets"),
        None
    );
    assert_eq!(
        fits("secrets_store/stores", "secrets_store/stores/s1"),
        Some(("secrets_store/stores".into(), "s1".into()))
    );
}
