use std::time::Duration;

use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Alarm, Objects, State, Statement};
use spelter_cloudflare::worker::{self, Calls, Method, Request, Response, Service, Worker};
use spelter_cloudflare::workflows::{self, Event, On, Status, Step, Workflows};
use spelter_cloudflare::{cron, d1, kv, log, queues, r2, tail};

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
    pub History: d1::Database = d1::Database::new("History").migrations("migrations");
    pub Api: Worker<ApiDeps> = Worker::new("Api")
        .handler(fetch)
        .handler(consume)
        .max_retries(5)
        .handler(nightly)
        .cron(cron!("0 3 * * *"))
        .hosts::<Visits>()
        .runs::<Publish>()
        .answers::<Notebook>()
        .tailed_by::<Watch>()
        .destroy();
    pub Watch: Worker<WatchDeps> = Worker::new("Watch").handler(watch);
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
    publishing: Workflows<Publish>,
}

#[derive(Bindings)]
pub struct WatchDeps {
    history: d1::Sql<History>,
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
    const SCHEMA: &'static [&'static str] = &[
        "CREATE TABLE IF NOT EXISTS visits (at INTEGER)",
        "CREATE TABLE IF NOT EXISTS rang (at INTEGER)",
    ];
    type Given = ApiDeps;

    async fn start(state: State, _: &ApiDeps) -> Result<Self> {
        Ok(Visits { state })
    }

    async fn fetch(&self, _: &ApiDeps, request: Request) -> Result<Response> {
        let sql = self.state.sql();
        let table = if request.path().starts_with("/rang/") {
            "rang"
        } else {
            sql.execute("INSERT INTO visits VALUES (1)", &[])?;
            self.state.set_alarm_in(Duration::from_millis(10))?;
            "visits"
        };
        let count = Statement::unchecked(format!("SELECT COUNT(*) AS n FROM {table}"));
        let count: Option<Count> = sql.first(count, &[])?;
        Ok(Response::ok(count.map_or(0, |count| count.n).to_string()))
    }

    async fn alarm(&self, _: &ApiDeps, _: Alarm) -> Result<()> {
        self.state
            .sql()
            .execute("INSERT INTO rang VALUES (1)", &[])?;
        Ok(())
    }

    /// How many visits the name has had, without counting one.
    #[call]
    pub async fn seen(&self, _: &ApiDeps) -> Result<u64> {
        let count = "SELECT COUNT(*) AS n FROM visits";
        let count: Option<Count> = self.state.sql().first(count, &[])?;
        Ok(count.map_or(0, |count| count.n))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Proposal {
    key: String,
    text: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Approval {
    by: String,
}

impl workflows::Signal for Approval {
    const TYPE: &'static str = "approval";
}

/// Saves a note anyone proposed once someone with the write token approves it.
pub struct Publish;

impl workflows::Accepts<Approval> for Publish {}

impl workflows::Workflow for Publish {
    const NAME: &'static str = "Publish";
    type Given = ApiDeps;
    type Params = Proposal;
    type Output = String;

    async fn run(deps: &ApiDeps, event: Event<Proposal>, step: &Step<Self>) -> Result<String> {
        let Proposal { key, text } = &event.params;
        step.run("check", || async {
            match text.len() > *deps.max_note_bytes {
                true => Err(spelter::Error::invalid(format!(
                    "a note is at most {} bytes",
                    *deps.max_note_bytes
                ))),
                false => Ok(()),
            }
        })
        .await?;
        step.sleep("settle", Duration::from_secs(1)).await?;
        let approval: Approval = step.wait("approval", Duration::from_secs(3600)).await?;
        step.run("save", || async {
            deps.notes.put(key, text.clone()).await?;
            deps.changes.send(&Change { key: key.clone() }).await
        })
        .await?;
        Ok(format!("{key} published, approved by {}", approval.by))
    }
}

/// The notes, for the other Workers of the stack: a binding to this
/// entrypoint reads them and reaches nothing else of the API.
pub struct Notebook;

#[worker::entrypoint]
impl worker::Entrypoint for Notebook {
    const NAME: &'static str = "Notebook";
    type Given = ApiDeps;

    /// The note saved under `key`.
    #[call]
    pub async fn read(deps: &ApiDeps, key: String) -> Result<String> {
        let note = deps.notes.get(&key).await?;
        note.ok_or_else(|| spelter::Error::not_found(format!("there is no note {key}")))
    }
}

#[derive(Bindings)]
pub struct GatewayDeps {
    api: Service<Api>,
    notebook: Calls<Notebook, On<Api>>,
    publishing: Workflows<Publish, On<Api>>,
}

spelter::declare! {
    pub Gateway: Worker<GatewayDeps> = Worker::new("Gateway").handler(gateway).public();
}

async fn count(history: &d1::Sql<History>, kind: &str) -> Result<u64> {
    #[derive(serde::Deserialize)]
    struct Count {
        n: u64,
    }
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
    if key == "ran" && read_only {
        #[derive(serde::Deserialize)]
        struct Ran {
            key: String,
        }
        let ran: Vec<Ran> = deps
            .history
            .query(
                "SELECT DISTINCT key FROM history WHERE kind = 'ran' ORDER BY key",
                &[],
            )
            .await?;
        let causes: Vec<String> = ran.into_iter().map(|ran| ran.key).collect();
        return Ok(Response::ok(causes.join(", ")));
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
    if let Some(id) = key.strip_prefix("approve/") {
        let approval = Approval { by: text };
        deps.publishing.get(id).await?.send(&approval).await?;
        return Ok(Response::ok("approved"));
    }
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
    deps.history
        .execute(
            "INSERT INTO history (kind, key) VALUES ('nightly', ?1)",
            &[notes.to_string().into()],
        )
        .await?;
    Ok(())
}

/// Records what started each run of the API, once it has ended.
async fn watch(deps: &WatchDeps, events: tail::Events) -> Result<()> {
    for run in events {
        let cause = match run.cause {
            tail::Cause::Request(_) => "request",
            tail::Cause::Call { .. } => "call",
            tail::Cause::Queue { .. } => "queue",
            tail::Cause::Cron { .. } => "cron",
            tail::Cause::Alarm { .. } => "alarm",
            tail::Cause::Other(_) => "other",
        };
        let kind = match run.outcome {
            tail::Outcome::Ok => "ran",
            _ => "failed",
        };
        deps.history
            .execute(
                "INSERT INTO history (kind, key) VALUES (?1, ?2)",
                &[kind.into(), cause.into()],
            )
            .await?;
    }
    Ok(())
}

async fn gateway(deps: &GatewayDeps, request: Request) -> Result<Response> {
    let path = request.path().to_owned();
    if let Some(key) = path.strip_prefix("/propose/") {
        if request.method() != Method::PUT {
            return Ok(Response::error("use PUT", 405));
        }
        let key = key.to_owned();
        let text = request.text().await?;
        let proposed = deps.publishing.start(&Proposal { key, text }).await?;
        return Ok(Response::ok(proposed.id().to_owned()));
    }
    if let Some(id) = path.strip_prefix("/proposal/") {
        return Ok(match deps.publishing.get(id).await?.status().await? {
            Status::Complete(said) => Response::ok(said),
            status => Response::ok(status.to_string()),
        });
    }
    if let Some(key) = path.strip_prefix("/read/") {
        return match deps.notebook.read(key.to_owned()).await {
            Ok(note) => Ok(Response::ok(note)),
            Err(missing) if missing.kind() == spelter::ErrorKind::NotFound => {
                Ok(Response::error(missing.to_string(), 404))
            }
            Err(error) => Err(error),
        };
    }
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
        let visits = Objects::running_with(|visits| api_with(publishing(), visits));
        api_with(publishing(), visits)
    }

    fn publishing<H>() -> Workflows<Publish, H> {
        let unvisited = || Objects::answering(|_, _| async { Ok(Response::ok("0")) });
        Workflows::running_with(|publishing| api_with(publishing, unvisited()))
    }

    fn api_with(publishing: Workflows<Publish>, visits: Objects<Visits>) -> ApiDeps {
        ApiDeps {
            notes: kv::Store::memory(),
            receipts: kv::Store::memory(),
            changes: queues::Send::memory(),
            archive: r2::Objects::memory(),
            history: d1::Sql::migrated().unwrap(),
            max_note_bytes: Var::new(8),
            token: SecretValue::new("test-token"),
            visits,
            publishing,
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
    async fn each_run_of_the_api_is_recorded_as_it_ended() {
        let deps = WatchDeps {
            history: d1::Sql::migrated().unwrap(),
        };
        let method = "seen".to_owned();
        let failed = tail::Invocation {
            outcome: tail::Outcome::Exception,
            ..tail::Invocation::new("api", tail::Cause::Alarm { due: 0.0 })
        };
        let call = tail::Invocation::new("api", tail::Cause::Call { method });
        watch(&deps, tail::Events(vec![call, failed]))
            .await
            .unwrap();
        assert_eq!(count(&deps.history, "ran").await.unwrap(), 1);
        assert_eq!(count(&deps.history, "failed").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn each_name_counts_its_visits_and_the_alarms_they_set() {
        let deps = api();
        let read = async |path: &str| text(fetch(&deps, Request::get(path)).await).await;
        assert_eq!(read("/visits/shopping").await, "1");
        let shopping = deps.visits.named("shopping").unwrap();
        deps.visits.restart(&shopping).unwrap();
        assert_eq!(read("/visits/shopping").await, "2");
        assert_eq!(read("/visits/other").await, "1");
        assert_eq!(read("/seen/shopping").await, "2");

        assert_eq!(read("/rang/shopping").await, "0");
        deps.visits
            .advance(Duration::from_millis(10))
            .await
            .unwrap();
        assert_eq!(read("/rang/shopping").await, "1");
    }

    #[tokio::test]
    async fn the_gateway_forwards_to_the_api() {
        let notebook = Calls::answering(api());
        let api = std::rc::Rc::new(api());
        let gateway_deps = GatewayDeps {
            api: Service::answering(move |request| {
                let api = api.clone();
                async move { fetch(&api, request).await }
            }),
            notebook,
            publishing: publishing(),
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

    #[tokio::test]
    async fn a_proposal_is_saved_once_approved_and_one_too_long_is_refused() {
        let gateway_deps = GatewayDeps {
            api: Service::answering(|_| async { Ok(Response::error("unused", 500)) }),
            notebook: Calls::answering(api()),
            publishing: publishing(),
        };
        let proposal = |id: &str| gateway(&gateway_deps, Request::get(&format!("/proposal/{id}")));
        let id = text(gateway(&gateway_deps, Request::put("/propose/tea", "green")).await).await;
        assert_eq!(text(proposal(&id).await).await, "running");
        let instance = gateway_deps.publishing.get(&id).await.unwrap();
        let approval = Approval { by: "ana".into() };
        instance.send(&approval).await.unwrap();
        assert_eq!(
            text(proposal(&id).await).await,
            "tea published, approved by ana"
        );
        let long = gateway(
            &gateway_deps,
            Request::put("/propose/long", "milk and eggs"),
        )
        .await;
        let long = text(long).await;
        assert_eq!(
            text(proposal(&long).await).await,
            "errored: a note is at most 8 bytes"
        );
    }

    #[tokio::test]
    async fn approving_a_proposal_needs_the_token() {
        let deps = api();
        let proposal = Proposal {
            key: "tea".into(),
            text: "green".into(),
        };
        let proposed = deps.publishing.start(&proposal).await.unwrap();
        let path = format!("/approve/{}", proposed.id());
        let guessed = fetch(&deps, put(&path, "ana", "guess")).await;
        assert_eq!(guessed.unwrap().status(), 401);
        assert_eq!(proposed.status().await.unwrap(), Status::Running);
        assert_eq!(
            text(fetch(&deps, put(&path, "ana", "test-token")).await).await,
            "approved"
        );
        assert_eq!(
            proposed.status().await.unwrap(),
            Status::Complete("tea published, approved by ana".into())
        );
    }

    #[tokio::test]
    async fn the_gateway_reads_a_note_through_the_notebook_and_a_missing_one_is_404() {
        let deps = api();
        deps.notes.put("shopping", "milk".to_owned()).await.unwrap();
        let gateway_deps = GatewayDeps {
            api: Service::answering(|_| async { Ok(Response::error("unused", 500)) }),
            notebook: Calls::answering(deps),
            publishing: publishing(),
        };
        let read = gateway(&gateway_deps, Request::get("/read/shopping")).await;
        assert_eq!(read.unwrap().text_body().await.unwrap(), "milk");
        let missing = gateway(&gateway_deps, Request::get("/read/nobody"))
            .await
            .unwrap();
        assert_eq!(missing.status(), 404);
        assert_eq!(
            missing.text_body().await.unwrap(),
            "there is no note nobody"
        );
    }
}
