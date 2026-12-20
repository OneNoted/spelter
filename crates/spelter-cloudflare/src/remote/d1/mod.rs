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
    Github {
        api: Api,
        token: Token,
    },
}

type Token = Box<dyn Fn() -> BoxFuture<'static, Result<String>> + Send + Sync>;

impl Access {
    async fn query(&self, op: &str, params: &[&str]) -> Result<Vec<Value>> {
        let statements: Vec<Statement> = match self {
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
                            Some(zone) => {
                                cloud
                                    .resolve_zone(
                                        zone,
                                        std::env::var("CLOUDFLARE_ACCOUNT_ID").ok(),
                                        std::env::var("CLOUDFLARE_ZONE_ID").ok(),
                                    )
                                    .await?
                                    .account
                            }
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
            Self::Github { api, token } => {
                let token = token().await?;
                api.send(
                        api.bearer(Method::POST, "/v1", &token)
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

    /// Access one stage through the Spelter state Worker. `token` gives a
    /// GitHub OIDC token for the Worker's origin and is asked for every request.
    pub fn github(
        origin: &str,
        token: impl Fn() -> BoxFuture<'static, Result<String>> + Send + Sync + 'static,
    ) -> Result<Self> {
        let url = reqwest::Url::parse(origin)?;
        if url.scheme() != "https"
            || url.origin().ascii_serialization() != origin
            || !url.host_str().is_some_and(|h| h.ends_with(".workers.dev"))
        {
            return Err(Error::invalid(
                "expected the HTTPS origin of a workers.dev state Worker",
            ));
        }
        Ok(Self::connect(Access::Github {
            api: Api::new(origin.to_owned(), String::new())?,
            token: Box::new(token),
        }))
    }

    fn connect(access: Access) -> Self {
        Self {
            access: Arc::new(access),

            write: Arc::default(),
            initialized: Arc::default(),
        }
    }

    async fn has_table(&self) -> Result<bool> {
        if self.initialized.get().is_some() || matches!(*self.access, Access::Github { .. }) {
            return Ok(true);
        }
        if self.access.query("exists", &[]).await?.is_empty() {
            return Ok(false);
        }
        let _ = self.initialized.set(());
        Ok(true)
    }

    async fn snapshot(&self, stack: &str, stage: &str) -> Result<StateArchive> {
        if !self.has_table().await? {
            return Ok(StateArchive::empty(stack, stage));
        }
        match self.access.query("read", &[stack, stage]).await?.first() {
            Some(row) => Ok(archive(stack, stage, row)?.0),
            None => Ok(StateArchive::empty(stack, stage)),
        }
    }

    async fn locked(
        &self,
        stack: &str,
        stage: &str,
        owner: &str,
    ) -> Result<Option<(StateArchive, String)>> {
        let rows = self
            .access
            .query("read_locked", &[stack, stage, owner])
            .await?;
        rows.first()
            .map(|row| archive(stack, stage, row))
            .transpose()
    }
}

fn archive(stack: &str, stage: &str, row: &Value) -> Result<(StateArchive, String)> {
    match row.get("data") {
        Some(Value::Null) => Ok((StateArchive::empty(stack, stage), String::new())),
        Some(Value::String(data)) => {
            let archive: StateArchive = serde_json::from_str(data).map_err(|_| {
                Error::invalid("invalid D1 state record. Restore a complete stage backup")
            })?;
            archive.check(stack, stage)?;
            Ok((archive, data.clone()))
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
    owner: Option<String>,
    releasing: bool,
    pending: Vec<String>,
    known: Known,
}

enum Known {
    Unread,
    Is(StateArchive, String),
    Unsettled { before: String, sent: String },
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
                owner: Some(owner),
                releasing: false,
                pending: Vec::new(),
                known: Known::Unread,
            }),
            finished: false,
        }
    }

    async fn edit(&self, change: impl FnOnce(&mut StateArchive) -> Result<()>) -> Result<()> {
        let (stack, stage) = &self.key;
        let _writing = self.store.write.lock().await;
        let mut held = self.held.lock().await;
        let (mut archive, before) = match std::mem::replace(&mut held.known, Known::Unread) {
            Known::Is(archive, text) => (archive, text),
            Known::Unread => {
                let owner = held
                    .owner
                    .as_deref()
                    .ok_or_else(|| Error::msg("spelter bug: a D1 read without a lock"))?;
                self.store
                    .locked(stack, stage, owner)
                    .await?
                    .ok_or_else(|| Error::conflict("the locked D1 record disappeared"))?
            }
            unsettled => {
                held.known = unsettled;
                self.settle(&mut held).await?
            }
        };
        let Some(owner) = held.owner.clone() else {
            return Err(Error::msg("spelter bug: a D1 write without a lock"));
        };
        change(&mut archive)?;
        archive.check(stack, stage)?;
        let sent = if archive.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&archive)?
        };
        held.known = Known::Unsettled {
            before,
            sent: sent.clone(),
        };
        let written = self
            .store
            .access
            .query("write", &[stack, stage, &owner, &sent])
            .await?;
        if written.len() != 1 {
            return Err(Error::conflict(format!("lost lock for {stack}/{stage}")));
        }
        held.known = Known::Is(archive, sent);
        Ok(())
    }

    async fn settle(&self, held: &mut Held) -> Result<(StateArchive, String)> {
        let (stack, stage) = &self.key;
        let Known::Unsettled { before, sent } = &held.known else {
            return Err(Error::msg("spelter bug: no D1 write to settle"));
        };
        if let Some(owner) = held.owner.clone() {
            let again = std::mem::replace(&mut held.releasing, true);
            let released = self
                .store
                .access
                .query("release", &[stack, stage, &owner])
                .await?;
            held.releasing = false;
            if released.len() != 1 && !again {
                return Err(Error::conflict(format!(
                    "lock {owner} no longer owns {stack}/{stage}"
                )));
            }
            held.owner = None;
        }
        let (index, archive, text) = match self.adopt(&held.pending).await? {
            Some(found) => found,
            None => {
                let id = lock_id()?;
                held.pending.push(id.clone());
                let claimed = self.store.access.query("claim", &[stack, stage, &id]).await;
                match self.adopt(&held.pending).await? {
                    Some(found) => found,
                    None => {
                        claimed?;
                        return Err(Error::conflict(format!(
                            "another deploy took {stack}/{stage} after a write here got no answer. Plan again once it finishes"
                        )));
                    }
                }
            }
        };
        if text != *before && text != *sent {
            return Err(Error::conflict(format!(
                "{stack}/{stage} changed while this deploy took its lock again after a write that got no answer. Plan again"
            )));
        }
        held.owner = Some(held.pending.remove(index));
        Ok((archive, text))
    }

    async fn adopt(&self, pending: &[String]) -> Result<Option<(usize, StateArchive, String)>> {
        let (stack, stage) = &self.key;
        for (index, id) in pending.iter().enumerate() {
            if let Some((archive, text)) = self.store.locked(stack, stage, id).await? {
                return Ok(Some((index, archive, text)));
            }
        }
        Ok(None)
    }

    async fn finish(mut self) -> Result<()> {
        let (stack, stage) = &self.key;
        let held = self.held.get_mut();
        let mut result = Ok(());
        if let Some(owner) = &held.owner {
            result = match self.store.access.release(stack, stage, owner).await {
                Err(error)
                    if held.releasing && error.kind() == spelter_core::ErrorKind::Conflict =>
                {
                    Ok(())
                }
                result => result,
            };
        }
        for id in &held.pending {
            match self.store.access.release(stack, stage, id).await {
                Err(error) if error.kind() != spelter_core::ErrorKind::Conflict => {
                    result = result.and(Err(error));
                }
                _ => {}
            }
        }
        self.finished = true;
        result
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.finished
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let access = self.store.access.clone();
            let (stack, stage) = self.key.clone();
            let held = self.held.get_mut();
            let ids: Vec<String> = held.owner.iter().chain(&held.pending).cloned().collect();
            rt.spawn(async move {
                for id in ids {
                    let _ = access.release(&stack, &stage, &id).await;
                }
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
        Box::pin(async move { Ok(self.snapshot(stack, stage).await?.key) })
    }

    fn address(&self) -> Result<String> {
        match &*self.access {
            Access::Account { path, .. } => path
                .get()
                .map(|p| format!("d1:{p}"))
                .ok_or_else(|| Error::invalid("read D1 state before reviewing a plan")),
            Access::Github { api, .. } => Ok(format!("d1:{}", api.base)),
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
            let claim = match self.access.query("claim", &[stack, stage, &owner]).await {
                Ok(rows) => rows,
                Err(error) => match self
                    .access
                    .query("read_locked", &[stack, stage, &owner])
                    .await
                {
                    Ok(rows) if !rows.is_empty() => rows,
                    _ => return Err(error),
                },
            };
            if !matches!(claim.as_slice(), [row] if row["owner"]==owner) {
                guard.finished = true;
                if matches!(*self.access, Access::Github { .. }) {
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
            if matches!(*self.access, Access::Github { .. })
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
                .snapshot(stack, stage)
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
        Box::pin(async move { Ok(self.snapshot(stack, stage).await?.outputs) })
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
            assert!(D1State::github(url, || Box::pin(async { Ok(String::new()) })).is_err());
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
            D1State::connect(worker(&server.uri(), || "unused".to_owned())),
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

#[cfg(all(test, feature = "testing"))]
#[derive(Default)]
struct Script {
    hold: std::collections::VecDeque<&'static str>,
    lose: std::collections::VecDeque<&'static str>,
    first: Vec<(&'static str, Vec<String>)>,
    kept: Vec<(String, Vec<String>)>,
    ops: Vec<&'static str>,
}

#[cfg(all(test, feature = "testing"))]
#[derive(Clone, Default)]
struct Rig(Arc<std::sync::Mutex<Script>>);

#[cfg(all(test, feature = "testing"))]
impl Rig {
    async fn store(&self, db: &Shared) -> (wiremock::MockServer, D1State) {
        let rig = self.clone();
        mock_d1(db.clone(), move |db, sql, params| {
            let mut script = rig.0.lock().unwrap();
            let op = op(sql);
            script.ops.push(op);
            if op == "claim" {
                for (name, params) in std::mem::take(&mut script.first) {
                    assert_eq!(rest_rows(db, &QUERIES[name], params.into_iter()).len(), 1);
                }
            }
            if script.hold.front() == Some(&op) {
                script.hold.pop_front();
                script.kept.push((sql.to_owned(), params));
                return wiremock::ResponseTemplate::new(503);
            }
            let results = rest_rows(db, sql, params.into_iter());
            if script.lose.front() == Some(&op) {
                script.lose.pop_front();
                return wiremock::ResponseTemplate::new(503);
            }
            answered(results)
        })
        .await
    }

    fn hold(&self, ops: &[&'static str]) {
        self.0.lock().unwrap().hold = ops.iter().copied().collect();
    }

    fn ops(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().ops.clone()
    }

    fn land(&self, db: &Shared) -> Vec<usize> {
        let kept = std::mem::take(&mut self.0.lock().unwrap().kept);
        let db = db.lock().unwrap();
        kept.into_iter()
            .map(|(sql, params)| rest_rows(&db, &sql, params.into_iter()).len())
            .collect()
    }
}

#[cfg(all(test, feature = "testing"))]
fn another_deploy(data: &StateArchive, release: bool) -> Vec<(&'static str, Vec<String>)> {
    let params = |more: Option<String>| {
        ["app", "prod", &"b".repeat(32)]
            .map(str::to_owned)
            .into_iter()
            .chain(more)
            .collect()
    };
    let mut ops = vec![
        ("claim", params(None)),
        ("write", params(Some(serde_json::to_string(data).unwrap()))),
    ];
    if release {
        ops.push(("release", params(None)));
    }
    ops
}

#[cfg(all(test, feature = "testing"))]
fn held_by(db: &Shared) -> Option<String> {
    let rows = rest_rows(
        &db.lock().unwrap(),
        "SELECT owner FROM spelter_v1 WHERE stack='app' AND stage='prod'",
        std::iter::empty(),
    );
    rows.first()?["owner"].as_str().map(str::to_owned)
}

#[cfg(all(test, feature = "testing"))]
fn shared() -> Shared {
    Arc::new(std::sync::Mutex::new(
        rusqlite::Connection::open_in_memory().unwrap(),
    ))
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_stage_changed_while_its_lock_was_taken_again_stops_the_deploy() {
    let signed = |zero: f64| {
        let mut stage = stage_of(&["A"]);
        stage.outputs = Some(serde_json::from_value(json!({ "n": zero })).unwrap());
        stage
    };
    let changed = "app/prod changed while this deploy took its lock again after a write that got no answer. Plan again";
    let taken = "another deploy took app/prod after a write here got no answer. Plan again once it finishes";
    for (ours, theirs, release, expected) in [
        (stage_of(&["A"]), stage_of(&["A", "Z"]), true, changed),
        (stage_of(&["A"]), stage_of(&["A", "Z"]), false, taken),
        (signed(0.0), signed(-0.0), true, changed),
    ] {
        let (db, rig) = (shared(), Rig::default());
        let (_server, store) = rig.store(&db).await;
        let guard = store.lock("app", "prod").await.unwrap();
        guard.replace_stage(&ours).await.unwrap();
        rig.hold(&["write"]);
        assert!(guard.put(&fencing::row("B")).await.is_err());
        rig.0.lock().unwrap().first = another_deploy(&theirs, release);
        let error = guard.put(&fencing::row("C")).await.unwrap_err();
        assert_eq!(error.kind(), spelter_core::ErrorKind::Conflict);
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(rig.land(&db), [0]);
        assert_eq!(
            StateArchive::read(&store, "app", "prod").await.unwrap(),
            theirs
        );
        guard.release().await.unwrap();
        let next = store.lock("app", "prod").await;
        assert_eq!(next.is_ok(), release);
        if let Ok(next) = next {
            next.release().await.unwrap();
        }
    }
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_claim_that_lands_late_cannot_bring_back_a_lock_id() {
    let (db, rig) = (shared(), Rig::default());
    let (_server, store) = rig.store(&db).await;
    let guard = store.lock("app", "prod").await.unwrap();
    guard.replace_stage(&stage_of(&["A"])).await.unwrap();
    rig.hold(&["write", "claim"]);
    assert!(guard.put(&fencing::row("B")).await.is_err());
    assert!(guard.put(&fencing::row("C")).await.is_err());
    rig.hold(&["write"]);
    assert!(guard.put(&fencing::row("D")).await.is_err());
    guard.put(&fencing::row("E")).await.unwrap();
    guard.release().await.unwrap();
    {
        let db = db.lock().unwrap();
        for (name, params) in another_deploy(&stage_of(&["Z"]), true) {
            assert_eq!(rest_rows(&db, &QUERIES[name], params.into_iter()).len(), 1);
        }
    }
    assert_eq!(rig.land(&db), [0, 1, 0]);
    assert_eq!(ids(&store, "app").await, ["Z"]);
    let stranded = held_by(&db).unwrap();
    let error = store.lock("app", "prod").await.err().unwrap().to_string();
    assert!(
        error.contains(&format!("state unlock {stranded} --stage prod")),
        "{error}"
    );
    store.unlock("app", "prod", &stranded).await.unwrap();
    let next = store.lock("app", "prod").await.unwrap();
    next.release().await.unwrap();
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_pending_claim_that_landed_is_taken_over_and_never_sent_again() {
    let (db, rig) = (shared(), Rig::default());
    let (_server, store) = rig.store(&db).await;
    let guard = store.lock("app", "prod").await.unwrap();
    guard.replace_stage(&stage_of(&["A"])).await.unwrap();
    rig.hold(&["write", "claim"]);
    assert!(guard.put(&fencing::row("B")).await.is_err());
    assert!(guard.put(&fencing::row("C")).await.is_err());
    assert_eq!(rig.land(&db), [0, 1]);
    let mark = rig.ops().len();
    guard.put(&fencing::row("D")).await.unwrap();
    assert_eq!(rig.ops()[mark..], ["read_locked", "write"]);
    assert_eq!(ids(&store, "app").await, ["A", "D"]);
    guard.release().await.unwrap();
    assert_eq!(held_by(&db), None);
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_claim_at_lock_time_whose_answer_was_lost_is_read_and_not_sent_again() {
    let (db, rig) = (shared(), Rig::default());
    let (_server, store) = rig.store(&db).await;
    rig.0.lock().unwrap().lose = ["claim"].into();
    let lock = store.lock("app", "prod").await;
    let owner = held_by(&db);
    let guard = lock.unwrap_or_else(|e| panic!("the claim landed for {owner:?}, but: {e}"));
    assert_eq!(rig.ops().iter().filter(|op| **op == "claim").count(), 1);
    guard.replace_stage(&stage_of(&["A"])).await.unwrap();
    guard.release().await.unwrap();
    assert_eq!(held_by(&db), None);
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_release_whose_answer_was_lost_does_not_stop_the_deploy() {
    for case in ["edits go on", "deploy ends", "operator unlocked"] {
        let (db, rig) = (shared(), Rig::default());
        let (_server, store) = rig.store(&db).await;
        let guard = store.lock("app", "prod").await.unwrap();
        guard.replace_stage(&stage_of(&["A"])).await.unwrap();
        let first = held_by(&db).unwrap();
        rig.hold(&["write"]);
        assert!(guard.put(&fencing::row("B")).await.is_err());
        if case == "operator unlocked" {
            store.unlock("app", "prod", &first).await.unwrap();
            let error = guard.put(&fencing::row("C")).await.unwrap_err().to_string();
            assert!(
                error.contains(&format!("lock {first} no longer owns app/prod")),
                "{error}"
            );
            continue;
        }
        rig.0.lock().unwrap().lose = ["release"].into();
        assert!(guard.put(&fencing::row("C")).await.is_err());
        assert_eq!(held_by(&db), None);
        if case == "edits go on" {
            guard.put(&fencing::row("D")).await.unwrap();
            guard.put(&fencing::row("E")).await.unwrap();
        }
        guard.release().await.unwrap();
        assert_eq!(rig.land(&db), [0]);
        let expected: &[&str] = if case == "edits go on" {
            &["A", "D", "E"]
        } else {
            &["A"]
        };
        assert_eq!(ids(&store, "app").await, expected, "{case}");
        assert_eq!(held_by(&db), None);
    }
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_stage_that_does_not_match_leaves_its_new_lock_id_pending() {
    let (db, rig) = (shared(), Rig::default());
    let (_server, store) = rig.store(&db).await;
    let guard = store.lock("app", "prod").await.unwrap();
    guard.replace_stage(&stage_of(&["A"])).await.unwrap();
    rig.hold(&["write"]);
    assert!(guard.put(&fencing::row("B")).await.is_err());
    rig.0.lock().unwrap().first = another_deploy(&stage_of(&["A", "Z"]), true);
    let changed = "changed while this deploy took its lock again";
    let error = guard.put(&fencing::row("C")).await.unwrap_err();
    assert!(error.to_string().contains(changed), "{error}");
    let pending = held_by(&db).unwrap();
    let mark = rig.ops().len();
    let error = guard.put(&fencing::row("D")).await.unwrap_err();
    assert!(error.to_string().contains(changed), "{error}");
    assert_eq!(rig.ops()[mark..], ["read_locked"]);
    assert_eq!(held_by(&db), Some(pending));
    guard.release().await.unwrap();
    assert_eq!(held_by(&db), None);
}

#[cfg(all(test, feature = "testing"))]
async fn a_pending_claim_lands(db: &Shared, rig: &Rig, store: &D1State) -> Lock {
    let guard = store.lock("app", "prod").await.unwrap();
    guard.replace_stage(&stage_of(&["A"])).await.unwrap();
    rig.hold(&["write", "claim"]);
    assert!(guard.put(&fencing::row("B")).await.is_err());
    assert!(guard.put(&fencing::row("C")).await.is_err());
    assert_eq!(rig.land(db), [0, 1]);
    assert!(held_by(db).is_some());
    guard
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_pending_claim_that_landed_is_released_when_the_deploy_finishes() {
    let (db, rig) = (shared(), Rig::default());
    let (_server, store) = rig.store(&db).await;
    let guard = a_pending_claim_lands(&db, &rig, &store).await;
    guard.release().await.unwrap();
    assert_eq!(held_by(&db), None);
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn a_pending_claim_that_landed_is_released_when_the_guard_is_dropped() {
    let (db, rig) = (shared(), Rig::default());
    let (_server, store) = rig.store(&db).await;
    drop(a_pending_claim_lands(&db, &rig, &store).await);
    for _ in 0..100 {
        if held_by(&db).is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(held_by(&db), None);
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
    let store = D1State::connect(worker(&server.uri(), || "unused".to_owned()));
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

#[cfg(all(test, feature = "testing"))]
fn worker(origin: &str, token: impl Fn() -> String + Send + Sync + 'static) -> Access {
    Access::Github {
        api: Api::new(origin.to_owned(), String::new()).unwrap(),
        token: Box::new(move || {
            let token = token();
            Box::pin(async move { Ok(token) })
        }),
    }
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn every_request_to_the_state_worker_carries_a_token_it_accepts() {
    use spelter::{Options, Stack};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::path};
    let clock = Arc::new(AtomicU64::new(1_000));
    let refused = Arc::new(AtomicUsize::new(0));
    let db = shared();
    db.lock().unwrap().execute(&QUERIES["init"], []).unwrap();
    let server = MockServer::start().await;
    Mock::given(path("/v1"))
        .respond_with({
            let (clock, refused, db) = (clock.clone(), refused.clone(), db.clone());
            move |req: &Request| {
                let issued: Option<u64> = req
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer t")?.parse().ok());
                if issued.is_none_or(|at| clock.load(Ordering::SeqCst) - at > 300) {
                    refused.fetch_add(1, Ordering::SeqCst);
                    return ResponseTemplate::new(401).set_body_json(json!({"success":false}));
                }
                let body: Value = req.body_json().unwrap();
                let params = body["params"].as_array().unwrap().iter();
                let params = params.map(|p| p.as_str().unwrap().to_owned());
                let op = body["op"].as_str().unwrap();
                answered(rest_rows(&db.lock().unwrap(), &QUERIES[op], params))
            }
        })
        .mount(&server)
        .await;
    let mint = {
        let clock = clock.clone();
        move || format!("t{}", clock.load(Ordering::SeqCst))
    };
    let store = D1State::connect(worker(&server.uri(), mint));
    let app = Stack::new("web").state(store.clone()).program({
        let clock = clock.clone();
        move |cx| {
            let clock = clock.clone();
            async move {
                cx.action("slow", 1u64, move |v| {
                    clock.fetch_add(400, Ordering::SeqCst);
                    async move { Ok(v) }
                });
                Ok(())
            }
        }
    });
    let deployed = app.deploy(&Options::stage("prod")).await;
    assert_eq!(refused.load(Ordering::SeqCst), 0);
    deployed.unwrap();
    let owner = rest_rows(
        &db.lock().unwrap(),
        "SELECT owner FROM spelter_v1 WHERE stack='web' AND stage='prod'",
        std::iter::empty(),
    );
    assert_eq!(owner, [json!({"owner": null})]);
}
