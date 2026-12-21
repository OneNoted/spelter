use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Objects, State};
use spelter_cloudflare::worker::{Method, Request, Response, Service, Worker};
use spelter_cloudflare::{cron, d1, kv, log, queues, r2};

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Change {
    key: String,
}

spelter::secret! {
    pub WriteToken = "EDGE_WRITE_TOKEN";
}

vars! {
    pub MaxNoteBytes: usize = 4096;
}

spelter::declare! {
    pub Notes: kv::Namespace = kv::Namespace::new("Notes");
    pub Receipts: kv::Namespace = kv::Namespace::new("Receipts");
    pub Changes: queues::Queue<Change> = queues::Queue::new("Changes");
    pub Archive: r2::Bucket = r2::Bucket::new("Archive");
    pub History: d1::Database = d1::Database::new("History");
    pub Api: Worker<ApiDeps> = Worker::new("Api")
        .handler(fetch)
        .handler(consume)
        .max_retries(5)
        .handler(nightly)
        .cron("0 3 * * *")
        .hosts::<Visits>()
        .destroy();
}

#[derive(Bindings)]
pub struct ApiDeps {
    notes: kv::Store<Notes>,
    receipts: kv::Store<Receipts>,
    changes: queues::Send<Changes>,
    archive: r2::Objects<Archive>,
    history: d1::Sql<History>,
    max_note_bytes: Var<MaxNoteBytes>,
    token: SecretValue<WriteToken>,
    visits: Objects<Visits>,
}

#[derive(serde::Deserialize)]
struct Count {
    n: u64,
}

pub struct Visits {
    state: State,
}

#[durable::object]
impl durable::Object for Visits {
    const CLASS: &'static str = "Visits";
    type Given = ApiDeps;

    async fn start(state: State, _: &ApiDeps) -> Result<Self> {
        let sql = state.storage().sql();
        sql.exec("CREATE TABLE IF NOT EXISTS visits (at INTEGER)", None)?;
        sql.exec("CREATE TABLE IF NOT EXISTS rang (at INTEGER)", None)?;
        Ok(Visits { state })
    }

    async fn fetch(&self, _: &ApiDeps, request: Request) -> Result<Response> {
        let sql = self.state.storage().sql();
        let table = if request.path().starts_with("/rang/") {
            "rang"
        } else {
            sql.exec("INSERT INTO visits VALUES (1)", None)?;
            self.state.storage().set_alarm(10).await?;
            "visits"
        };
        let count: Count = sql
            .exec(&format!("SELECT COUNT(*) AS n FROM {table}"), None)?
            .one()?;
        Ok(Response::ok(count.n.to_string()))
    }

    async fn alarm(&self, _: &ApiDeps) -> Result<()> {
        let sql = self.state.storage().sql();
        sql.exec("INSERT INTO rang VALUES (1)", None)?;
        Ok(())
    }

    /// How many visits the name has had, without counting one.
    #[call]
    pub async fn seen(&self, _: &ApiDeps) -> Result<u64> {
        let sql = self.state.storage().sql();
        let count: Count = sql.exec("SELECT COUNT(*) AS n FROM visits", None)?.one()?;
        Ok(count.n)
    }
}

#[derive(Bindings)]
pub struct GatewayDeps {
    api: Service<Api>,
}

spelter::declare! {
    pub Gateway: Worker<GatewayDeps> = Worker::new("Gateway").handler(gateway).public();
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS history (kind TEXT NOT NULL, key TEXT NOT NULL)";

async fn count(history: &d1::Sql<History>, kind: &str) -> Result<u64> {
    #[derive(serde::Deserialize)]
    struct Count {
        n: u64,
    }
    history.execute(SCHEMA, &[]).await?;
    let row: Option<Count> = history
        .first(
            "SELECT count(*) AS n FROM history WHERE kind = ?1",
            &[kind.into()],
        )
        .await?;
    Ok(row.map_or(0, |row| row.n))
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn may_write(deps: &ApiDeps, request: &Request) -> bool {
    let sent = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    same(sent.as_bytes(), deps.token.expose().as_bytes())
}

async fn fetch(deps: &ApiDeps, request: Request) -> Result<Response> {
    let key = request.path().trim_start_matches('/').to_owned();
    if request.method() != Method::GET && request.method() != Method::PUT {
        return Ok(Response::error("use GET or PUT", 405));
    }
    let read_only = request.method() == Method::GET;
    let counted = key
        .strip_prefix("visits/")
        .or_else(|| key.strip_prefix("rang/"));
    if let Some(name) = key.strip_prefix("seen/").filter(|_| read_only) {
        let seen = deps.visits.named(name)?.seen().await?;
        return Ok(Response::ok(seen.to_string()));
    }
    if let Some(name) = counted.filter(|_| read_only) {
        return deps.visits.named(name)?.fetch(request).await;
    }
    if let Some(name) = key.strip_prefix("processed/").filter(|_| read_only) {
        return Ok(match deps.receipts.get(name).await? {
            Some(receipt) => Response::ok(receipt),
            None => Response::error("pending", 404),
        });
    }
    if let Some(name) = key.strip_prefix("archive/").filter(|_| read_only) {
        return Ok(match deps.archive.get_text(name).await? {
            Some(note) => Response::ok(note),
            None => Response::error("not archived", 404),
        });
    }
    if key == "history" && read_only {
        let changes = count(&deps.history, "change").await?;
        let nightly = count(&deps.history, "nightly").await?;
        return Ok(Response::ok(format!(
            "{changes} changes, {nightly} nightly runs"
        )));
    }
    if key.is_empty() {
        return Ok(Response::error("name a note", 400));
    }
    if read_only {
        return Ok(match deps.notes.get(&key).await? {
            Some(note) => Response::ok(note),
            None => Response::error("missing", 404),
        });
    }
    if !may_write(deps, &request) {
        return Ok(Response::error("writing needs the write token", 401));
    }
    let text = request.text().await?;
    if text.len() > *deps.max_note_bytes {
        return Ok(Response::error(
            format!("a note is at most {} bytes", *deps.max_note_bytes),
            413,
        ));
    }
    deps.notes.put(&key, text).await?;
    deps.changes.send(&Change { key }).await?;
    Ok(Response::ok("saved"))
}

async fn consume(deps: &ApiDeps, batch: queues::Batch<Changes>) -> Result<()> {
    deps.history.execute(SCHEMA, &[]).await?;
    batch
        .process(|message| async move {
            let key = &message.body.key;
            log!("{key} changed");
            if let Some(note) = deps.notes.get(key).await? {
                deps.archive.put(key, note).await?;
            }
            deps.history
                .execute(
                    "INSERT INTO history (kind, key) VALUES ('change', ?1)",
                    &[key.into()],
                )
                .await?;
            deps.receipts.put(key, "yes").await
        })
        .await
}

async fn nightly(deps: &ApiDeps, tick: cron::Tick) -> Result<()> {
    let notes = deps.notes.list("").await?.len();
    log!("{notes} notes at {}", tick.cron);
    deps.history.execute(SCHEMA, &[]).await?;
    deps.history
        .execute(
            "INSERT INTO history (kind, key) VALUES ('nightly', ?1)",
            &[notes.to_string().into()],
        )
        .await?;
    Ok(())
}

async fn gateway(deps: &GatewayDeps, request: Request) -> Result<Response> {
    if request.path() == "/" && request.method() == Method::GET {
        return deps.api.fetch(Request::get("/history")).await;
    }
    deps.api.fetch(request).await
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let gateway = cx.add(Gateway);
    Ok(outputs! { url: gateway.url })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api() -> ApiDeps {
        ApiDeps {
            notes: kv::Store::memory(),
            receipts: kv::Store::memory(),
            changes: queues::Send::memory(),
            archive: r2::Objects::memory(),
            history: d1::Sql::memory(),
            max_note_bytes: Var::new(8),
            token: SecretValue::new("test-token"),
            visits: Objects::answering(|id, request: Request| async move {
                Ok(Response::ok(format!("{id} {}", request.path())))
            }),
        }
    }

    async fn text(response: Result<Response>) -> String {
        response.unwrap().text_body().await.unwrap()
    }

    fn put(path: &str, note: &'static str, token: &str) -> Request {
        let mut request = Request::put(path, note);
        let header = format!("Bearer {token}").parse().unwrap();
        request.headers_mut().insert("authorization", header);
        request
    }

    #[tokio::test]
    async fn writing_needs_the_token_and_a_short_enough_note() {
        let deps = api();
        let guessed = fetch(&deps, put("/shopping", "milk", "guess")).await;
        assert_eq!(guessed.unwrap().status(), 401);
        let unsigned = fetch(&deps, Request::put("/shopping", "milk")).await;
        assert_eq!(unsigned.unwrap().status(), 401);
        let long = fetch(&deps, put("/shopping", "milk and eggs", "test-token")).await;
        assert_eq!(long.unwrap().status(), 413);
        assert!(
            deps.changes.sent().is_empty(),
            "a refused note was announced"
        );
    }

    #[tokio::test]
    async fn a_saved_note_is_announced_and_its_change_processed() {
        let deps = api();
        let saved = fetch(&deps, put("/shopping", "milk", "test-token")).await;
        assert_eq!(text(saved).await, "saved");
        assert_eq!(
            text(fetch(&deps, Request::get("/shopping")).await).await,
            "milk"
        );
        let sent = deps.changes.sent();
        assert_eq!(
            sent,
            [Change {
                key: "shopping".into()
            }]
        );

        consume(&deps, queues::Batch::new(sent)).await.unwrap();
        let processed = fetch(&deps, Request::get("/processed/shopping")).await;
        assert_eq!(text(processed).await, "yes");
        let archived = fetch(&deps, Request::get("/archive/shopping")).await;
        assert_eq!(text(archived).await, "milk");

        nightly(&deps, cron::Tick::new("0 3 * * *", 0.0))
            .await
            .unwrap();
        let history = fetch(&deps, Request::get("/history")).await;
        assert_eq!(text(history).await, "1 changes, 1 nightly runs");
    }

    #[tokio::test]
    async fn a_visit_reaches_the_object_named_for_it() {
        let deps = api();
        let visit = fetch(&deps, Request::get("/visits/shopping")).await;
        assert_eq!(text(visit).await, "shopping /visits/shopping");
        let rang = fetch(&deps, Request::get("/rang/other")).await;
        assert_eq!(text(rang).await, "other /rang/other");
    }

    #[tokio::test]
    async fn the_gateway_forwards_to_the_api() {
        let api = std::rc::Rc::new(api());
        let gateway_deps = GatewayDeps {
            api: Service::answering(move |request| {
                let api = api.clone();
                async move { fetch(&api, request).await }
            }),
        };
        let missing = gateway(&gateway_deps, Request::get("/nothing")).await;
        assert_eq!(missing.unwrap().into_inner().status(), 404);
        assert_eq!(
            text(gateway(&gateway_deps, Request::get("/")).await).await,
            "0 changes, 0 nightly runs"
        );
        let refused = gateway(&gateway_deps, Request::delete("/shopping")).await;
        assert_eq!(refused.unwrap().into_inner().status(), 405);
    }
}
