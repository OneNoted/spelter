use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
};

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter_core::{
    BoxFuture, Error, Lock, Result, Row, Sealed, StateArchive, StateStore, WrappedKey,
};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

use super::{Cloudflare, api::Api};

static QUERIES: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("queries.json")).expect("checked D1 statements")
});

#[derive(Deserialize)]
struct Database {
    name: String,
    uuid: String,
}

#[derive(Deserialize)]
struct Statement {
    success: bool,
    #[serde(default)]
    results: Vec<Value>,
}

enum Access {
    Account {
        cloud: Cloudflare,
        zone: Option<String>,
        name: String,
        path: OnceCell<String>,
    },
    Github(Api),
}

impl Access {
    async fn query(&self, op: &str, params: &[&str]) -> Result<Vec<Value>> {
        let statements: Vec<Statement> =
            match self {
                Self::Account {
                    cloud,
                    zone,
                    name,
                    path,
                } => {
                    let api = cloud.api().await?;
                    let endpoint = path
                    .get_or_try_init(|| async {
                        let account = match zone {
                            Some(zone) => cloud
                            .resolve_zone(
                                zone,
                                std::env::var("CLOUDFLARE_ACCOUNT_ID").ok(),
                                std::env::var("CLOUDFLARE_ZONE_ID").ok(),
                            )
                            .await?
                            .account,
                            None => super::selected_account()?,
                        };
                        let prefix = format!("/accounts/{account}/d1/database");
                        let request = api.request(Method::GET, &prefix).query(&[("name", name)]);
                        let databases: Vec<Database> = api.send(request).await?;
                        let mut matches = databases.into_iter().filter(|d| d.name == *name);
                        let (Some(db), None) = (matches.next(), matches.next()) else {
                            return Err(Error::invalid(format!(
                                "expected one D1 database named {name:?} in the Worker's account"
                            )));
                        };
                        if db.uuid.len() != 36
                            || !db.uuid.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
                        {
                            return Err(Error::invalid("unexpected D1 database ID"));
                        }
                        Ok(format!("{prefix}/{}/query", db.uuid))
                    })
                    .await?;
                    api.send(
                        api.request(Method::POST, endpoint)
                            .json(&json!({"sql": QUERIES[op], "params":params})),
                    )
                    .await?
                }
                Self::Github(api) => {
                    api.send(
                        api.request(Method::POST, "/v1")
                            .json(&json!({"op":op,"params":params})),
                    )
                    .await.map_err(|error| {
                        if op == "write" && error.kind() == spelter_core::ErrorKind::Conflict {
                            Error::conflict("the state Worker refused to remove the last resource or change the stage key. Unset SPELTER_STATE_URL and use Cloudflare credentials for direct D1 access")
                        } else {
                            error
                        }
                    })?
                }
            };
        let mut statements = statements.into_iter();
        match (statements.next(), statements.next()) {
            (Some(s), None) if s.success => Ok(s.results),
            _ => Err(Error::msg(format!("D1 {op} failed"))),
        }
    }

    async fn release(&self, stack: &str, stage: &str, owner: &str) -> Result<()> {
        if self.query("release", &[stack, stage, owner]).await?.len() != 1 {
            return Err(Error::conflict(format!(
                "lock {owner} no longer owns {stack}/{stage}"
            )));
        }
        Ok(())
    }
}

type Key = (String, String);

/// A database selected by name in a Cloudflare zone's account. It is
/// independent of the application Worker and never bound to that Worker.
#[derive(Clone)]
pub struct D1State {
    access: Arc<Access>,

    write: Arc<AsyncMutex<()>>,
    initialized: Arc<OnceCell<()>>,
}

impl D1State {
    pub fn new(cloud: Cloudflare, zone: impl Into<String>, database: impl Into<String>) -> Self {
        Self::for_worker(cloud, Some(zone.into()), database.into())
    }

    pub(super) fn for_worker(cloud: Cloudflare, zone: Option<String>, name: String) -> Self {
        Self::connect(Access::Account {
            cloud,
            zone,
            name,
            path: OnceCell::new(),
        })
    }

    /// Access one stage through the Spelter state Worker with a GitHub OIDC token.
    pub fn github(origin: &str, jwt: String) -> Result<Self> {
        let url = reqwest::Url::parse(origin)?;
        if url.scheme() != "https"
            || url.origin().ascii_serialization() != origin
            || !url.host_str().is_some_and(|h| h.ends_with(".workers.dev"))
        {
            return Err(Error::invalid(
                "expected the HTTPS origin of a workers.dev state Worker",
            ));
        }
        Ok(Self::connect(Access::Github(Api::new(
            origin.to_owned(),
            jwt,
        )?)))
    }

    fn connect(access: Access) -> Self {
        Self {
            access: Arc::new(access),

            write: Arc::default(),
            initialized: Arc::default(),
        }
    }

    async fn has_table(&self) -> Result<bool> {
        if self.initialized.get().is_some() || matches!(*self.access, Access::Github(_)) {
            return Ok(true);
        }
        if self.access.query("exists", &[]).await?.is_empty() {
            return Ok(false);
        }
        let _ = self.initialized.set(());
        Ok(true)
    }

    async fn snapshot(
        &self,
        stack: &str,
        stage: &str,
        owner: Option<&str>,
    ) -> Result<StateArchive> {
        if owner.is_none() && !self.has_table().await? {
            return Ok(StateArchive::empty(stack, stage));
        }
        let result = match owner {
            Some(id) => {
                self.access
                    .query("read_locked", &[stack, stage, id])
                    .await?
            }
            None => self.access.query("read", &[stack, stage]).await?,
        };
        let Some(row) = result.first() else {
            if owner.is_some() {
                return Err(Error::conflict("the locked D1 record disappeared"));
            }
            return Ok(StateArchive::empty(stack, stage));
        };
        if let Some(owner) = owner
            && row["owner"] != owner
        {
            return Err(Error::conflict(format!("lost lock for {stack}/{stage}")));
        }
        archive(stack, stage, row)
    }
}

fn archive(stack: &str, stage: &str, row: &Value) -> Result<StateArchive> {
    match row.get("data") {
        Some(Value::Null) => Ok(StateArchive::empty(stack, stage)),
        Some(Value::String(data)) => {
            let archive: StateArchive = serde_json::from_str(data).map_err(|_| {
                Error::invalid("invalid D1 state record. Restore a complete stage backup")
            })?;
            archive.check(stack, stage)?;
            Ok(archive)
        }
        _ => Err(Error::invalid(
            "D1 returned a malformed state record. Restore a complete stage backup",
        )),
    }
}

struct Guard {
    store: D1State,
    key: Key,
    held: AsyncMutex<Held>,
    finished: bool,
}

struct Held {
    owner: String,
    known: Known,
}

enum Known {
    Unread,
    Is(StateArchive),
    Unsettled {
        before: StateArchive,
        sent: StateArchive,
        released: bool,
    },
}

fn lock_id() -> Result<String> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| Error::msg("cannot generate a lock ID"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(nonce)))
}

impl Guard {
    fn new(store: D1State, key: Key, owner: String) -> Self {
        Self {
            store,
            key,
            held: AsyncMutex::new(Held {
                owner,
                known: Known::Unread,
            }),
            finished: false,
        }
    }

    async fn edit(&self, change: impl FnOnce(&mut StateArchive) -> Result<()>) -> Result<()> {
        let (stack, stage) = &self.key;
        let _writing = self.store.write.lock().await;
        let mut held = self.held.lock().await;
        let before = match std::mem::replace(&mut held.known, Known::Unread) {
            Known::Is(archive) => archive,
            Known::Unread => self.store.snapshot(stack, stage, Some(&held.owner)).await?,
            unsettled => {
                held.known = unsettled;
                self.settle(&mut held).await?
            }
        };
        let mut sent = before.clone();
        change(&mut sent)?;
        sent.check(stack, stage)?;
        let data = if sent.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&sent)?
        };
        held.known = Known::Unsettled {
            before,
            sent,
            released: false,
        };
        let written = self
            .store
            .access
            .query("write", &[stack, stage, &held.owner, &data])
            .await?;
        if written.len() != 1 {
            return Err(Error::conflict(format!("lost lock for {stack}/{stage}")));
        }
        if let Known::Unsettled { sent, .. } = std::mem::replace(&mut held.known, Known::Unread) {
            held.known = Known::Is(sent);
        }
        Ok(())
    }

    async fn settle(&self, held: &mut Held) -> Result<StateArchive> {
        let (stack, stage) = &self.key;
        let Known::Unsettled {
            before,
            sent,
            released,
        } = &mut held.known
        else {
            return Err(Error::msg("spelter bug: no D1 write to settle"));
        };
        if !*released {
            let next = lock_id()?;
            self.store.access.release(stack, stage, &held.owner).await?;
            held.owner = next;
            *released = true;
        }
        let claimed = self
            .store
            .access
            .query("claim", &[stack, stage, &held.owner])
            .await;
        let rows = self
            .store
            .access
            .query("read_locked", &[stack, stage, &held.owner])
            .await?;
        let Some(row) = rows.first() else {
            claimed?;
            return Err(Error::conflict(format!(
                "another deploy took {stack}/{stage} after a write here got no answer. Plan again once it finishes"
            )));
        };
        let found = archive(stack, stage, row)?;
        if found != *before && found != *sent {
            return Err(Error::conflict(format!(
                "{stack}/{stage} changed while this deploy took its lock again after a write that got no answer. Plan again"
            )));
        }
        held.known = Known::Unread;
        Ok(found)
    }

    async fn finish(mut self) -> Result<()> {
        let held = self.held.get_mut();
        let result = self
            .store
            .access
            .release(&self.key.0, &self.key.1, &held.owner)
            .await;
        self.finished = true;
        match result {
            Err(error)
                if matches!(held.known, Known::Unsettled { released: true, .. })
                    && error.kind() == spelter_core::ErrorKind::Conflict =>
            {
                Ok(())
            }
            result => result,
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.finished
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let access = self.store.access.clone();
            let (stack, stage) = self.key.clone();
            let owner = self.held.get_mut().owner.clone();
            rt.spawn(async move {
                let _ = access.release(&stack, &stage, &owner).await;
            });
        }
    }
}

impl StateStore for D1State {
    fn wrapped_key<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<WrappedKey>>> {
        Box::pin(async move { Ok(self.snapshot(stack, stage, None).await?.key) })
    }

    fn address(&self) -> Result<String> {
        match &*self.access {
            Access::Account { path, .. } => path
                .get()
                .map(|p| format!("d1:{p}"))
                .ok_or_else(|| Error::invalid("read D1 state before reviewing a plan")),
            Access::Github(api) => Ok(format!("d1:{}", api.base)),
        }
    }

    fn lock<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Lock>> {
        Box::pin(async move {
            if matches!(*self.access, Access::Account { .. }) {
                self.initialized
                    .get_or_try_init(|| async { self.access.query("init", &[]).await.map(|_| ()) })
                    .await?;
            }
            let owner = lock_id()?;
            let key = (stack.to_owned(), stage.to_owned());
            let mut guard = Guard::new(self.clone(), key, owner.clone());
            let claim = self.access.query("claim", &[stack, stage, &owner]).await?;
            if !matches!(claim.as_slice(), [row] if row["owner"]==owner) {
                guard.finished = true;
                if matches!(*self.access, Access::Github(_)) {
                    return Err(Error::conflict(format!(
                        "another deploy holds {stack}/{stage}"
                    )));
                }
                let locked = self.access.query("read", &[stack, stage]).await?;
                let id = locked
                    .first()
                    .and_then(|row| row["owner"].as_str())
                    .unwrap_or("unknown");
                return Err(Error::conflict(format!(
                    "another deploy holds {stack}/{stage} (lock {id}). Only after confirming it stopped, run state unlock {id} --stage {stage}"
                )));
            }
            Ok(Box::new(guard) as Lock)
        })
    }

    fn unlock<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        owner: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if matches!(*self.access, Access::Github(_))
                || owner.len() != 32
                || !owner.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(Error::invalid(
                    "manual unlock requires local Cloudflare access and an exact lock ID",
                ));
            }
            self.access.release(stack, stage, owner).await
        })
    }

    fn list<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(async move {
            Ok(self
                .snapshot(stack, stage, None)
                .await?
                .rows
                .into_values()
                .collect())
        })
    }

    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Sealed>>> {
        Box::pin(async move { Ok(self.snapshot(stack, stage, None).await?.outputs) })
    }

    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            if !self.has_table().await? {
                return Ok(Vec::new());
            }
            self.access
                .query("stages", &[stack])
                .await?
                .into_iter()
                .map(|r| {
                    r["stage"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| Error::invalid("invalid stage in D1"))
                })
                .collect()
        })
    }
}

impl spelter_core::StateWriter for Guard {
    fn put_key<'a>(&'a self, key: &'a WrappedKey) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.edit(|dest| {
            dest.set_key(key.clone());
            Ok(())
        }))
    }

    fn replace_stage<'a>(&'a self, archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.edit(|dest| {
            dest.clone_from(archive);
            Ok(())
        }))
    }

    fn release(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(self.finish())
    }

    fn prepare_clear(&self) -> Result<BoxFuture<'_, Result<()>>> {
        Ok(Box::pin(self.edit(|archive| {
            *archive = StateArchive::empty(&self.key.0, &self.key.1);
            Ok(())
        })))
    }

    fn restore<'a>(&'a self, archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.edit(|dest| {
                if !dest.is_empty() {
                    return Err(Error::conflict("the destination stage already has state"));
                }
                dest.clone_from(archive);
                Ok(())
            })
            .await
        })
    }

    fn replace_rows<'a>(&'a self, rows: &'a BTreeMap<String, Row>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.edit(|dest| {
                dest.rows.clone_from(rows);
                Ok(())
            })
            .await
        })
    }

    fn put<'a>(&'a self, row: &'a Row) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.edit(|dest| {
                dest.rows.insert(row.id().to_owned(), row.clone());
                Ok(())
            })
            .await
        })
    }

    fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.edit(|dest| {
                dest.rows.remove(id);
                Ok(())
            })
            .await
        })
    }

    fn put_outputs<'a>(&'a self, outputs: Option<&'a Sealed>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.edit(|dest| {
                dest.outputs = outputs.cloned();
                Ok(())
            })
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spelter_core::StateWriter;

    #[test]
    fn credentials_only_go_to_a_state_worker_origin() {
        for url in [
            "http://state.example.workers.dev",
            "https://example.workers.dev.attacker.org",
            "https://user:pass@state.example.workers.dev",
            "https://state.example.workers.dev/path",
            "https://state.example.workers.dev?q=test",
        ] {
            assert!(D1State::github(url, "unused".into()).is_err());
        }
    }

    #[tokio::test]
    #[ignore = "writes a disposable stage in SPELTER_TEST_D1 in the account of SPELTER_TEST_ZONE"]
    async fn concurrent_deployers_and_recovery() -> Result<()> {
        let zone = std::env::var("SPELTER_TEST_ZONE").expect("SPELTER_TEST_ZONE");
        let db = std::env::var("SPELTER_TEST_D1").expect("SPELTER_TEST_D1");
        let cloud = Cloudflare::with_wrangler();
        let first = D1State::new(cloud.clone(), &zone, &db);
        let other = D1State::new(cloud, zone, db);
        let stack = "spelter-state-test";
        let stage = &format!("probe-{:016x}", getrandom::u64().unwrap());
        let value: Sealed = serde_json::from_value(json!({"result":"hello"}))?;
        let mut stray = Guard::new(first.clone(), (stack.into(), stage.clone()), "0".repeat(32));
        stray.finished = true;
        assert!(stray.put_outputs(Some(&value)).await.is_err());
        let old = first.lock(stack, stage).await?;
        let locked = first.access.query("read", &[stack, stage]).await?;
        let owner = locked[0]["owner"].as_str().unwrap();
        assert!(other.lock(stack, stage).await.is_err());
        assert!(other.unlock(stack, stage, &"a".repeat(32)).await.is_err());
        old.put_outputs(Some(&value)).await?;
        assert_eq!(other.outputs(stack, stage).await?, Some(value.clone()));
        assert!(other.stages(stack).await?.contains(stage));
        other.unlock(stack, stage, owner).await?;
        let new = other.lock(stack, stage).await?;
        assert!(old.put_outputs(None).await.is_err());
        assert!(old.run(async |_| { Ok(()) }).await.is_err());
        assert!(first.lock(stack, stage).await.is_err());
        new.run(async |writer| {
            let mut archive = StateArchive::empty(stack, stage);
            archive.outputs = Some(value.clone());
            assert!(writer.restore(&archive).await.is_err());
            writer.prepare_clear()?.await?;
            writer.restore(&archive).await?;
            assert_eq!(other.outputs(stack, stage).await?, Some(value));
            writer.prepare_clear()?.await
        })
        .await?;
        assert!(!first.stages(stack).await?.contains(stage));
        let lock = first.lock(stack, stage).await?;
        assert!(
            lock.run(async |_| { Err::<(), _>(Error::msg("test error")) })
                .await
                .is_err()
        );
        other.lock(stack, stage).await?.run(async |_| Ok(())).await
    }
}

#[cfg(test)]
#[path = "../../../../spelter-core/src/state/fencing.rs"]
mod fencing;

#[tokio::test]
#[ignore = "writes a disposable stage in SPELTER_TEST_D1 in the account of SPELTER_TEST_ZONE"]
async fn writes_fail_after_manual_unlock() {
    let zone = std::env::var("SPELTER_TEST_ZONE").unwrap();
    let db = std::env::var("SPELTER_TEST_D1").unwrap();
    let store = D1State::new(Cloudflare::with_wrangler(), zone, db);
    let stack = "spelter-state-test";
    let stage = &format!("probe-{:016x}", getrandom::u64().unwrap());
    fencing::check(&store, stack, stage, async {
        let locked = store.access.query("read", &[stack, stage]).await.unwrap();
        let owner = locked[0]["owner"].as_str().unwrap();
        store.unlock(stack, stage, owner).await.unwrap();
    })
    .await;
}

#[cfg(all(test, feature = "testing"))]
fn rest_rows(
    connection: &rusqlite::Connection,
    sql: &str,
    params: impl Iterator<Item = String>,
) -> Vec<Value> {
    use rusqlite::types::ValueRef;
    let mut statement = connection.prepare(sql).unwrap();
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    statement
        .query_map(rusqlite::params_from_iter(params), |row| {
            let mut object = serde_json::Map::new();
            for (index, name) in names.iter().enumerate() {
                let value = match row.get_ref(index)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => n.into(),
                    ValueRef::Real(n) => n.into(),
                    ValueRef::Text(text) => String::from_utf8_lossy(text).into_owned().into(),
                    ValueRef::Blob(bytes) => bytes.to_vec().into(),
                };
                object.insert(name.clone(), value);
            }
            Ok(Value::Object(object))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[cfg(all(test, feature = "testing"))]
type Shared = Arc<std::sync::Mutex<rusqlite::Connection>>;

#[cfg(all(test, feature = "testing"))]
fn answered(results: Vec<Value>) -> wiremock::ResponseTemplate {
    wiremock::ResponseTemplate::new(200).set_body_json(json!({
        "success":true,"result":[{"success":true,"results":results}]
    }))
}

#[cfg(all(test, feature = "testing"))]
fn op(sql: &str) -> &'static str {
    QUERIES
        .iter()
        .find(|(_, query)| *query == sql)
        .map(|(name, _)| name.as_str())
        .unwrap()
}

#[cfg(all(test, feature = "testing"))]
async fn mock_d1(
    db: Shared,
    respond: impl Fn(&rusqlite::Connection, &str, Vec<String>) -> wiremock::ResponseTemplate
    + Send
    + Sync
    + 'static,
) -> (wiremock::MockServer, D1State) {
    use wiremock::{Mock, MockServer, Request, matchers::path};
    let server = MockServer::start().await;
    Mock::given(path("/query"))
        .respond_with(move |req: &Request| {
            let body: Value = req.body_json().unwrap();
            let params = body["params"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap().to_owned())
                .collect();
            respond(&db.lock().unwrap(), body["sql"].as_str().unwrap(), params)
        })
        .mount(&server)
        .await;
    let store = D1State::connect(Access::Account {
        cloud: Cloudflare::mock(server.uri()),
        name: "test".into(),
        zone: None,
        path: OnceCell::new_with(Some("/query".into())),
    });
    (server, store)
}

#[cfg(all(test, feature = "testing"))]
pub(super) async fn test_store(db: rusqlite::Connection) -> (wiremock::MockServer, D1State) {
    mock_d1(Arc::new(std::sync::Mutex::new(db)), |db, sql, params| {
        answered(rest_rows(db, sql, params.into_iter()))
    })
    .await
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn d1_fences_envelopes_and_replaces_the_complete_stage() {
    let (_server, store) = test_store(rusqlite::Connection::open_in_memory().unwrap()).await;
    fencing::check(&store, "app", "prod", async {
        let locked = store.access.query("read", &["app", "prod"]).await.unwrap();
        store
            .unlock("app", "prod", locked[0]["owner"].as_str().unwrap())
            .await
            .unwrap();
    })
    .await;
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn worker_refusal_is_distinct_from_a_lost_lock() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    for (status, expected, unexpected) in [
        (409, "state Worker refused", "lost lock"),
        (200, "lost lock", "refused"),
    ] {
        let server = MockServer::start().await;
        let owner = "a".repeat(32);
        Mock::given(path("/v1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success":true,"result":[{"success":true,"results":[{"data":null,"owner":owner}]}]
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "success":status == 200,"result":[{"success":true,"results":[]}]
            })))
            .mount(&server)
            .await;
        let mut guard = Guard::new(
            D1State::connect(Access::Github(
                Api::new(server.uri(), "unused".into()).unwrap(),
            )),
            ("app".into(), "prod".into()),
            owner,
        );
        guard.finished = true;
        let error = guard.edit(|_| Ok(())).await.unwrap_err().to_string();
        assert!(
            error.contains(expected) && !error.contains(unexpected),
            "{error}"
        );
    }
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn d1_caches_archive_across_edits_and_skips_redundant_reads() {
    use spelter::{Options, Stack};
    let (server, store) = test_store(rusqlite::Connection::open_in_memory().unwrap()).await;
    let opts = Options::stage("prod");
    let app = |n: usize| {
        let store = store.clone();
        Stack::new("d1bench")
            .state(store)
            .program(move |cx| async move {
                for i in 0..n {
                    cx.action(&format!("a{i}"), i as u64, move |v| async move { Ok(v) });
                }
                Ok(())
            })
    };
    let reqs = || async { server.received_requests().await.unwrap().len() };

    let b = reqs().await;
    app(20).plan(&opts).await.unwrap();
    let fresh_plan = reqs().await - b;

    let b = reqs().await;
    app(20).deploy(&opts).await.unwrap();
    let fresh_deploy = reqs().await - b;

    let b = reqs().await;
    app(20).plan(&opts).await.unwrap();
    let noop_plan = reqs().await - b;

    let b = reqs().await;
    app(20).deploy(&opts).await.unwrap();
    let noop_deploy = reqs().await - b;

    let b = reqs().await;
    app(20).destroy(&opts).await.unwrap();
    let destroy = reqs().await - b;

    println!(
        "D1_BENCH n=20 | fresh_plan={fresh_plan} fresh_deploy={fresh_deploy} noop_plan={noop_plan} noop_deploy={noop_deploy} destroy={destroy}"
    );
    assert_eq!(fresh_plan, 4);
    assert_eq!(fresh_deploy, 49);
    assert_eq!(noop_plan, 4);
    assert_eq!(noop_deploy, 6);
    assert_eq!(destroy, 28);
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_d1_write_that_was_cancelled_or_failed_is_read_again_before_the_next_edit() {
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::path};
    let db = std::sync::Mutex::new(rusqlite::Connection::open_in_memory().unwrap());
    let server = MockServer::start().await;
    let committed = Arc::new(tokio::sync::Notify::new());
    let signal = committed.clone();
    let writes = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(path("/query"))
        .respond_with(move |req: &Request| {
            let body: Value = req.body_json().unwrap();
            let sql = body["sql"].as_str().unwrap();
            let params = body["params"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap().to_owned());
            let results = rest_rows(&db.lock().unwrap(), sql, params);
            let response = ResponseTemplate::new(200).set_body_json(json!({
                "success":true,"result":[{"success":true,"results":results}]
            }));
            if sql == QUERIES["write"] {
                match writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    1 => {
                        signal.notify_one();
                        return response.set_delay(std::time::Duration::from_secs(10));
                    }
                    3 => return ResponseTemplate::new(503),
                    _ => {}
                }
            }
            response
        })
        .mount(&server)
        .await;
    let store = D1State::connect(Access::Account {
        cloud: Cloudflare::mock(server.uri()),
        name: "test".into(),
        zone: None,
        path: OnceCell::new_with(Some("/query".into())),
    });
    let guard = store.lock("app", "prod").await.unwrap();
    let value = |n| serde_json::from_value::<Sealed>(json!({"n":n})).unwrap();
    let mut stage = StateArchive::empty("app", "prod");
    stage.outputs = Some(value(1));
    guard.replace_stage(&stage).await.unwrap();
    let next = value(2);
    tokio::select! {
        _ = committed.notified() => {}
        _ = guard.put_outputs(Some(&next)) => panic!()
    }
    assert_eq!(store.outputs("app", "prod").await.unwrap(), Some(value(2)));
    guard.remove("absent").await.unwrap();
    assert_eq!(store.outputs("app", "prod").await.unwrap(), Some(value(2)));
    assert!(guard.put_outputs(Some(&value(3))).await.is_err());
    guard.remove("absent").await.unwrap();
    assert_eq!(store.outputs("app", "prod").await.unwrap(), Some(value(3)));
    guard.release().await.unwrap();
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_saved_plan_applies_through_a_new_d1_client() {
    use spelter::{Options, Stack};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};
    let server = MockServer::start().await;
    let db = std::sync::Mutex::new(rusqlite::Connection::open_in_memory().unwrap());
    Mock::given(any()).respond_with(move |req: &Request| {
        let result = if req.url.path() == "/zones" {
            json!([{"id":"b".repeat(32),"name":"example.org","status":"active","account":{"id":"a".repeat(32)}}])
        } else if req.url.path().ends_with("/d1/database") {
            json!([{"name":"state","uuid":"c".repeat(36)}])
        } else {
            assert!(req.url.path().ends_with("/query"));
            let body: Value = req.body_json().unwrap();
            let sql = body["sql"].as_str().unwrap();
            let params = body["params"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_owned());
            json!([{"success":true,"results":rest_rows(&db.lock().unwrap(), sql, params)}])
        };
        ResponseTemplate::new(200).set_body_json(json!({"success":true,"result":result}))
    }).mount(&server).await;
    let store = || D1State::new(Cloudflare::mock(server.uri()), "example.org", "state");
    let app = |store| Stack::new("web").state(store).program(|_| async { Ok(()) });
    let (_, saved) = app(store())
        .save_plan(&Options::stage("prod"))
        .await
        .unwrap();
    app(store())
        .apply_saved(&saved, saved.digest(), false)
        .await
        .unwrap();
}

#[cfg(all(test, feature = "testing"))]
type Kept = Arc<std::sync::Mutex<Option<(String, Vec<String>)>>>;

#[cfg(all(test, feature = "testing"))]
fn stage_of(rows: &[&str]) -> StateArchive {
    let mut archive = StateArchive::empty("app", "prod");
    for id in rows {
        archive.rows.insert((*id).to_owned(), fencing::row(id));
    }
    archive
}

#[cfg(all(test, feature = "testing"))]
async fn ids(store: &D1State, stack: &str) -> Vec<String> {
    let rows = store.list(stack, "prod").await.unwrap();
    rows.iter().map(|row| row.id().to_owned()).collect()
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_d1_write_that_got_no_answer_cannot_land_after_a_later_one() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for dropped in [false, true] {
        let db: Shared = Arc::new(std::sync::Mutex::new(
            rusqlite::Connection::open_in_memory().unwrap(),
        ));
        let kept = Kept::default();
        let ops = Arc::new(std::sync::Mutex::new(Vec::new()));
        let armed = Arc::new(AtomicBool::new(false));
        let held = Arc::new(tokio::sync::Notify::new());
        let (_server, store) = mock_d1(db.clone(), {
            let (kept, ops, armed, held) = (kept.clone(), ops.clone(), armed.clone(), held.clone());
            move |db, sql, params| {
                ops.lock().unwrap().push(op(sql));
                if op(sql) == "write" && armed.swap(false, Ordering::SeqCst) {
                    *kept.lock().unwrap() = Some((sql.to_owned(), params));
                    held.notify_one();
                    return if dropped {
                        answered(Vec::new()).set_delay(std::time::Duration::from_secs(10))
                    } else {
                        wiremock::ResponseTemplate::new(503)
                    };
                }
                answered(rest_rows(db, sql, params.into_iter()))
            }
        })
        .await;
        let guard = store.lock("app", "prod").await.unwrap();
        guard.replace_stage(&stage_of(&["A"])).await.unwrap();
        armed.store(true, Ordering::SeqCst);
        let late = fencing::row("B");
        if dropped {
            tokio::select! {
                () = held.notified() => {}
                _ = guard.put(&late) => panic!("the held write was answered"),
            }
        } else {
            assert!(guard.put(&late).await.is_err());
        }
        let mark = ops.lock().unwrap().len();
        guard.put(&fencing::row("C")).await.unwrap();
        assert_eq!(
            ops.lock().unwrap()[mark..],
            ["release", "claim", "read_locked", "write"]
        );
        let (sql, params) = kept.lock().unwrap().take().unwrap();
        assert!(rest_rows(&db.lock().unwrap(), &sql, params.into_iter()).is_empty());
        assert_eq!(ids(&store, "app").await, ["A", "C"], "dropped: {dropped}");
        guard.release().await.unwrap();
        let next = store.lock("app", "prod").await.unwrap();
        next.release().await.unwrap();
    }
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn an_unanswered_d1_write_for_one_resource_keeps_another_resources_record() {
    use spelter::{Options, Stack};
    let kept = Kept::default();
    let landed = Arc::new(std::sync::Mutex::new(None));
    let db: Shared = Arc::new(std::sync::Mutex::new(
        rusqlite::Connection::open_in_memory().unwrap(),
    ));
    let (_server, store) = mock_d1(db, {
        let (kept, landed) = (kept.clone(), landed.clone());
        let later = std::sync::atomic::AtomicUsize::new(0);
        move |db, sql, params| {
            if op(sql) != "write" {
                return answered(rest_rows(db, sql, params.into_iter()));
            }
            let data: Value = serde_json::from_str(&params[3]).unwrap_or_default();
            let mut kept = kept.lock().unwrap();
            if kept.is_none() && data["rows"].get("x").is_some() {
                *kept = Some((sql.to_owned(), params));
                return wiremock::ResponseTemplate::new(503);
            }
            let results = rest_rows(db, sql, params.into_iter());
            if data["rows"].get("y").is_some()
                && later.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
                && let Some((sql, params)) = kept.take()
            {
                *landed.lock().unwrap() = Some(rest_rows(db, &sql, params.into_iter()));
            }
            answered(results)
        }
    })
    .await;
    let app = Stack::new("web")
        .state(store.clone())
        .program(|cx| async move {
            cx.action("x", 1u64, |v| async move { Ok(v) });
            cx.action("y", 2u64, |v| async move { Ok(v) });
            Ok(())
        });
    assert!(app.deploy(&Options::stage("prod")).await.is_err());
    assert_eq!(*landed.lock().unwrap(), Some(Vec::new()));
    let rows = store.list("web", "prod").await.unwrap();
    assert!(
        rows.iter()
            .any(|row| row.id() == "y" && row.status() == spelter_core::Status::Live),
        "{rows:?}"
    );
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_stage_changed_while_its_lock_was_taken_again_stops_the_deploy() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for holding in [false, true] {
        let db: Shared = Arc::new(std::sync::Mutex::new(
            rusqlite::Connection::open_in_memory().unwrap(),
        ));
        let kept = Kept::default();
        let (armed, other) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let theirs = serde_json::to_string(&stage_of(&["A", "Z"])).unwrap();
        let (_server, store) = mock_d1(db.clone(), {
            let (kept, armed, other) = (kept.clone(), armed.clone(), other.clone());
            move |db, sql, params| {
                if op(sql) == "write" && armed.swap(false, Ordering::SeqCst) {
                    *kept.lock().unwrap() = Some((sql.to_owned(), params));
                    return wiremock::ResponseTemplate::new(503);
                }
                if op(sql) == "claim" && other.swap(false, Ordering::SeqCst) {
                    let them = "b".repeat(32);
                    let steps = [("claim", None), ("write", Some(&theirs)), ("release", None)];
                    for (name, data) in &steps[..if holding { 2 } else { 3 }] {
                        let params = ["app", "prod", them.as_str()]
                            .into_iter()
                            .chain(data.map(String::as_str));
                        let done = rest_rows(db, &QUERIES[*name], params.map(str::to_owned));
                        assert_eq!(done.len(), 1);
                    }
                }
                answered(rest_rows(db, sql, params.into_iter()))
            }
        })
        .await;
        let guard = store.lock("app", "prod").await.unwrap();
        guard.replace_stage(&stage_of(&["A"])).await.unwrap();
        armed.store(true, Ordering::SeqCst);
        assert!(guard.put(&fencing::row("B")).await.is_err());
        other.store(true, Ordering::SeqCst);
        let error = guard.put(&fencing::row("C")).await.unwrap_err();
        assert_eq!(error.kind(), spelter_core::ErrorKind::Conflict);
        let expected = if holding {
            "another deploy took app/prod after a write here got no answer. Plan again once it finishes"
        } else {
            "app/prod changed while this deploy took its lock again after a write that got no answer. Plan again"
        };
        assert!(error.to_string().contains(expected), "{error}");
        let (sql, params) = kept.lock().unwrap().take().unwrap();
        assert!(rest_rows(&db.lock().unwrap(), &sql, params.into_iter()).is_empty());
        assert_eq!(ids(&store, "app").await, ["A", "Z"]);
        guard.release().await.unwrap();
        let next = store.lock("app", "prod").await;
        assert_eq!(next.is_ok(), !holding);
        if let Ok(next) = next {
            next.release().await.unwrap();
        }
    }
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn the_d1_client_needs_only_the_a273684_worker() {
    use spelter::{Options, Stack};
    use std::sync::atomic::{AtomicBool, Ordering};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::path};
    const OPERATIONS: [(&str, usize, &str); 5] = [
        (
            "read",
            2,
            "SELECT data, owner, locked_at FROM spelter_v1 WHERE stack=?1 AND stage=?2",
        ),
        (
            "read_locked",
            3,
            "SELECT data, owner FROM spelter_v1 WHERE stack=?1 AND stage=?2 AND owner=?3",
        ),
        (
            "claim",
            3,
            "INSERT INTO spelter_v1(stack,stage,owner,locked_at) VALUES(?1,?2,?3,unixepoch()) ON CONFLICT(stack,stage) DO UPDATE SET owner=excluded.owner,locked_at=excluded.locked_at WHERE spelter_v1.owner IS NULL RETURNING owner",
        ),
        (
            "write",
            4,
            "UPDATE spelter_v1 SET data=NULLIF(?4,'') WHERE stack=?1 AND stage=?2 AND owner=?3 RETURNING owner",
        ),
        (
            "release",
            3,
            "UPDATE spelter_v1 SET owner=NULL,locked_at=NULL WHERE stack=?1 AND stage=?2 AND owner=?3 RETURNING stage",
        ),
    ];
    fn valid(op: &str, params: &[Value]) -> Option<(&'static str, Vec<String>)> {
        let (_, count, sql) = OPERATIONS.iter().find(|(name, _, _)| *name == op)?;
        let params: Vec<String> = params
            .iter()
            .map(|p| p.as_str().map(str::to_owned))
            .collect::<Option<_>>()?;
        if params.len() != *count || params[..2] != ["web", "prod"] {
            return None;
        }
        if op != "read"
            && !(params[2].len() == 32
                && params[2]
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        {
            return None;
        }
        if op == "write" {
            let archive: Value = serde_json::from_str(&params[3]).ok()?;
            let rows = archive["rows"].as_object()?;
            if archive["format"] != 1
                || archive["stack"] != "web"
                || archive["stage"] != "prod"
                || rows.is_empty()
            {
                return None;
            }
        }
        Some((sql, params))
    }
    let server = MockServer::start().await;
    let db = std::sync::Mutex::new(rusqlite::Connection::open_in_memory().unwrap());
    db.lock().unwrap().execute(&QUERIES["init"], []).unwrap();
    let refused = Arc::new(AtomicBool::new(false));
    let armed = Arc::new(AtomicBool::new(false));
    let ops = Arc::new(std::sync::Mutex::new(Vec::new()));
    Mock::given(path("/v1"))
        .respond_with({
            let (refused, armed, ops) = (refused.clone(), armed.clone(), ops.clone());
            move |req: &Request| {
                let body: Value = req.body_json().unwrap();
                let op = body["op"].as_str().unwrap_or_default().to_owned();
                let Some((sql, params)) = valid(&op, body["params"].as_array().unwrap()) else {
                    refused.store(true, Ordering::SeqCst);
                    return ResponseTemplate::new(400).set_body_json(json!({"success":false}));
                };
                ops.lock().unwrap().push(op.clone());
                if op == "write" && armed.swap(false, Ordering::SeqCst) {
                    return ResponseTemplate::new(503).set_body_json(json!({"success":false}));
                }
                let mut results = rest_rows(&db.lock().unwrap(), sql, params.into_iter());
                if op == "read" {
                    results = results
                        .into_iter()
                        .map(|row| json!({"data": row["data"]}))
                        .collect();
                }
                answered(results)
            }
        })
        .mount(&server)
        .await;
    let store = D1State::connect(Access::Github(
        Api::new(server.uri(), "unused".into()).unwrap(),
    ));
    let app = |n: u64| {
        Stack::new("web")
            .state(store.clone())
            .program(move |cx| async move {
                cx.action("x", n, |v| async move { Ok(v) });
                cx.action("y", n, |v| async move { Ok(v) });
                Ok(())
            })
    };
    let opts = Options::stage("prod");
    app(1).deploy(&opts).await.unwrap();
    armed.store(true, Ordering::SeqCst);
    let mark = ops.lock().unwrap().len();
    assert!(app(2).deploy(&opts).await.is_err());
    let sent = ops.lock().unwrap()[mark..].to_vec();
    assert!(
        sent.windows(4)
            .any(|w| w == ["release", "claim", "read_locked", "write"]),
        "{sent:?}"
    );
    assert_eq!(sent.last().map(String::as_str), Some("release"));
    assert!(!refused.load(Ordering::SeqCst));
    app(3).deploy(&opts).await.unwrap();
    assert!(!refused.load(Ordering::SeqCst));
}
