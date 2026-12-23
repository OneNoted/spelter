use std::collections::BTreeSet;

use reqwest::Method;
use serde_json::{Value, json};
use spelter::{Error, Planning, Result};

use super::Api;
use super::resources::Remote;
use crate::d1::migrations::Ran;
use crate::d1::{Database, DatabaseAttrs, DatabaseProps};

const NO_DATABASE: u64 = 7404;

async fn rows(api: &Api, database: &str, sql: &str) -> Result<Vec<Value>> {
    let query = api
        .request(Method::POST, &format!("{database}/query"))
        .json(&json!({"sql": sql}));
    let none_yet = |errors: &Value| {
        let said = errors[0]["message"].as_str().unwrap_or_default();
        said.contains("no such table: ") || errors[0]["code"] == NO_DATABASE
    };
    Ok(match api.send_or_errors(query, none_yet).await? {
        Ok(mut answer) => serde_json::from_value(answer[0]["results"].take())?,
        Err(_) => Vec::new(),
    })
}

async fn ran(api: &Api, database: &str) -> Result<Ran> {
    let names = rows(api, database, "SELECT name FROM d1_migrations").await?;
    let digests = match names.is_empty() {
        true => Vec::new(),
        false => rows(api, database, "SELECT name, digest FROM spelter_migrations").await?,
    };
    Ok(Ran::of(&names, &digests))
}

pub(super) async fn foresee(
    api: &Api,
    account: &str,
    request: &Planning<'_, Database>,
    name: &str,
) -> Result<Vec<String>> {
    let Some(new) = request.props.and_then(|props| props.migrations.as_ref()) else {
        return Ok(Vec::new());
    };
    let replaced = ["name", "location"]
        .iter()
        .any(|prop| request.changes.prop(prop));
    let id = match request.prior {
        Some(_) if replaced => return Ok(Vec::new()),
        Some(prior) => {
            let before = prior.props.migrations.as_ref();
            if before.is_some_and(|before| before.files == new.files) {
                return Ok(Vec::new());
            }
            Some(prior.attrs.id.clone())
        }
        None if request.adopting => {
            let props = request.props.expect("planned with props");
            let found = Database::find(api, account, name, props, None).await?;
            found.map(|found| found.id)
        }
        None => None,
    };
    let (mut runs, mut gone) = (new.read()?, BTreeSet::new());
    if let Some(id) = id {
        let ran = ran(api, &format!("/accounts/{account}/d1/database/{id}")).await?;
        new.keep(&ran)?;
        runs.retain(|file| !ran.names.contains(&file.name));
        gone = ran.names;
        gone.retain(|name| !new.files.contains_key(name));
    }
    let mut said = Vec::new();
    if !gone.is_empty() {
        said.push(format!(
            "This program has no {}, which ran on it before: what that did stays.",
            Vec::from_iter(gone).join(", ")
        ));
    }
    if !runs.is_empty() {
        let runs: Vec<_> = runs.into_iter().map(|file| file.name).collect();
        said.push(format!("Runs the migrations {}.", runs.join(", ")));
    }
    Ok(said)
}

pub(super) async fn run(
    api: &Api,
    account: &str,
    database: &DatabaseAttrs,
    props: &DatabaseProps,
    new: bool,
) -> Result<()> {
    let Some(migrations) = &props.migrations else {
        return Ok(());
    };
    let (path, name) = (
        format!("/accounts/{account}/d1/database/{}", database.id),
        &database.name,
    );
    let before = ran(api, &path).await?;
    migrations.keep(&before)?;
    let mut files = migrations.read()?;
    files.retain(|file| !before.names.contains(&file.name));
    if let Some(taken) = migrations.take(&before) {
        rows(api, &path, &taken).await?;
    }
    let bookmark: Value = match new || files.len() < 2 {
        true => Value::Null,
        false => api.get(&format!("{path}/time_travel/bookmark")).await?,
    };
    for (at, file) in files.iter().enumerate() {
        let query = api
            .request(Method::POST, &format!("{path}/query"))
            .json(&json!({"sql": file.recorded()}));
        let worded = |errors: &Value| errors[0]["message"].is_string();
        let error = match api.send_or_errors(query, worded).await {
            Ok(Ok(_)) => continue,
            Ok(Err(errors)) => errors[0]["message"].as_str().unwrap_or_default().to_owned(),
            Err(error) => error.to_string(),
        };
        let left = match ran(api, &path).await {
            Ok(ran) if ran.names.contains(&file.name) => continue,
            Ok(_) => "failed and left nothing behind",
            Err(_) => "may not have run. The next deploy asks the database first",
        };
        let mut said = format!("{}/{} {left}: {error}", migrations.directory, file.name);
        if let (1.., Some(bookmark)) = (at, bookmark["bookmark"].as_str()) {
            let ran: Vec<_> = files[..at].iter().map(|file| file.name.as_str()).collect();
            said += &format!(
                "\n{} ran before it and stays. To undo that too, and every write since: wrangler d1 time-travel restore {name} --bookmark={bookmark}",
                ran.join(", ")
            );
        }
        return Err(Error::msg(said));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};

    use spelter::prelude::*;
    use spelter::{Action, App, MemoryState, Options, Plan};

    use crate::Cloudflare;
    use crate::d1::{Database, Sql};
    use crate::remote::simulator::{self, ACCOUNT, Account};
    use crate::worker::{Request, Response, Worker};

    thread_local! {
        static DECLARED: RefCell<(String, Option<&'static str>)> = RefCell::default();
    }

    spelter::declare! {
        pub Orders: Database = |_cx: &Scope| {
            let (directory, name) = DECLARED.with_borrow(Clone::clone);
            let database = Database::new("Orders").migrations(directory);
            match name {
                Some(name) => database.name(name),
                None => database,
            }
        };
        pub Api: Worker<ApiDeps> = Worker::new("Api").handler(serve);
    }

    #[allow(dead_code)]
    #[derive(Bindings)]
    pub struct ApiDeps {
        orders: Sql<Orders>,
    }

    async fn serve(_: &ApiDeps, _: Request) -> Result<Response> {
        Ok(Response::ok(""))
    }

    async fn built<T>(future: impl Future<Output = T>) -> T {
        let module = crate::remote::deploy_tests::module();
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        let contract = &<ApiDeps as Bindings<Worker>>::CONTRACT;
        wasm.extend_from_slice(&crate::build::evidence(contract)[8..]);
        std::fs::write(module.path().join("index_bg.wasm"), wasm).unwrap();
        let prebuilt = spelter::Artifact::from_path(module.path()).unwrap();
        crate::build::PREBUILT.scope(prebuilt, future).await
    }

    struct Project {
        directory: tempfile::TempDir,
        server: wiremock::MockServer,
        account: Arc<Mutex<Account>>,
        state: MemoryState,
    }

    impl Project {
        async fn new(files: &[(&str, &str)]) -> Self {
            let (server, account) = simulator::account().await;
            let project = Project {
                directory: tempfile::tempdir().unwrap(),
                server,
                account,
                state: MemoryState::new(),
            };
            files
                .iter()
                .for_each(|(name, sql)| project.write(name, sql));
            project
        }

        fn write(&self, name: &str, sql: &str) {
            std::fs::write(self.directory.path().join(name), sql).unwrap();
        }

        fn app(&self, name: Option<&'static str>) -> App {
            let directory = self.directory.path().to_string_lossy().into_owned();
            DECLARED.set((directory, name));
            Stack::new("shop")
                .provide(Cloudflare::mock(self.server.uri()).account(ACCOUNT))
                .state(self.state.clone())
                .program(|cx| async move {
                    cx.add(Api);
                    Ok(outputs! {})
                })
        }

        async fn plan(&self, name: Option<&'static str>, options: Options) -> Result<Plan> {
            built(self.app(name).plan(&options)).await
        }

        async fn deploy(&self, name: Option<&'static str>, options: Options) -> Result<()> {
            built(self.app(name).deploy(&options)).await.map(drop)
        }

        fn names(&self, sql: &str) -> Vec<String> {
            let mut account = self.account.lock().unwrap();
            let id = account.databases.keys().next().unwrap().clone();
            let rows = account.query(&id, sql).unwrap();
            rows.iter()
                .map(|row| row["name"].as_str().unwrap().to_owned())
                .collect()
        }

        fn ran(&self) -> Vec<String> {
            self.names("SELECT name FROM d1_migrations ORDER BY id")
        }
    }

    fn prod() -> Options {
        Options::stage("prod")
    }

    #[tokio::test]
    async fn each_file_runs_once_in_the_order_of_its_number() {
        let project = Project::new(&[
            (
                "2_more.sql",
                "ALTER TABLE orders ADD COLUMN note TEXT; -- and",
            ),
            (
                "1_orders.sql",
                "CREATE TABLE orders (id INTEGER PRIMARY KEY)",
            ),
        ])
        .await;
        let plan = project.plan(None, prod()).await.unwrap();
        let said = plan.render(false);
        assert!(
            said.contains("Runs the migrations 1_orders.sql, 2_more.sql."),
            "{said}"
        );
        assert!(project.account.lock().unwrap().writes.is_empty());
        project.deploy(None, prod()).await.unwrap();
        assert_eq!(project.ran(), ["1_orders.sql", "2_more.sql"]);
        let again = project.plan(None, prod()).await.unwrap();
        assert_eq!(again.change("Orders").unwrap().action, Action::Noop);

        project.write("10_index.sql", "CREATE INDEX notes ON orders (note)");
        let said = project.plan(None, prod()).await.unwrap().render(false);
        assert!(said.contains("Runs the migrations 10_index.sql."), "{said}");
        project.deploy(None, prod()).await.unwrap();
        assert_eq!(project.ran().last().unwrap(), "10_index.sql");

        project.write("1_orders.sql", "CREATE TABLE orders (id TEXT)");
        let refused = project.plan(None, prod()).await.unwrap_err().to_string();
        assert!(
            refused.contains("1_orders.sql was changed after this database ran it"),
            "{refused}"
        );
        let elsewhere = project.plan(Some("orders"), prod()).await.unwrap();
        assert_eq!(elsewhere.change("Orders").unwrap().action, Action::Replace);
    }

    #[tokio::test]
    async fn an_older_program_deploys_and_a_newer_one_does_not_run_the_file_again() {
        let project = Project::new(&[("1.sql", "CREATE TABLE a (n)")]).await;
        project.write("2.sql", "CREATE TABLE b (n)");
        project.deploy(None, prod()).await.unwrap();
        std::fs::remove_file(project.directory.path().join("2.sql")).unwrap();
        let said = project.plan(None, prod()).await.unwrap().render(false);
        assert!(
            said.contains("This program has no 2.sql, which ran on it before"),
            "{said}"
        );
        project.deploy(None, prod()).await.unwrap();

        project.write("2.sql", "CREATE TABLE b (n)");
        let said = project.plan(None, prod()).await.unwrap().render(false);
        assert!(!said.contains("Runs the migrations"), "{said}");
        project.deploy(None, prod()).await.unwrap();
        assert_eq!(project.ran(), ["1.sql", "2.sql"]);
    }

    #[tokio::test]
    async fn a_file_that_fails_stops_the_deploy_before_the_worker() {
        let broken = "CREATE TABLE lines (id INTEGER); INSERT INTO nowhere VALUES (1)";
        let orders = Some("orders");
        let project = Project::new(&[("1.sql", "CREATE TABLE a (n)"), ("2.sql", broken)]).await;
        let failed = project.deploy(orders, prod()).await.unwrap_err();
        let failed = failed.to_string();
        assert!(failed.contains("the new database orders is removed again"));
        assert!(failed.contains("2.sql failed and left nothing behind: no such table: nowhere"));
        {
            let account = project.account.lock().unwrap();
            assert!(account.scripts.is_empty() && account.databases.is_empty());
        }

        project.write("2.sql", "CREATE TABLE lines (id INTEGER)");
        project.deploy(orders, prod()).await.unwrap();
        assert_eq!(project.ran(), ["1.sql", "2.sql"]);

        project.write("3.sql", "CREATE TABLE b (n)");
        project.write("4.sql", "INSERT INTO nowhere VALUES (1)");
        let failed = project.deploy(orders, prod()).await.unwrap_err();
        let failed = failed.to_string();
        for said in [
            "4.sql failed and left nothing behind: no such table: nowhere",
            "3.sql ran before it and stays",
            "wrangler d1 time-travel restore orders --bookmark=",
        ] {
            assert!(failed.contains(said), "{failed}");
        }
        project.write("3.sql", "CREATE TABLE b (n, m)");
        project.write("4.sql", "CREATE TABLE c (n)");
        let refused = project.plan(orders, prod()).await.unwrap_err().to_string();
        assert!(
            refused.contains("3.sql was changed after this database ran it"),
            "{refused}"
        );
        project.write("3.sql", "CREATE TABLE b (n)");
        project.deploy(orders, prod()).await.unwrap();
        assert_eq!(project.ran(), ["1.sql", "2.sql", "3.sql", "4.sql"]);
    }

    #[tokio::test]
    async fn a_file_whose_reply_was_lost_is_not_sent_again() {
        let project = Project::new(&[("1.sql", "CREATE TABLE a (n)")]).await;
        project.deploy(None, prod()).await.unwrap();
        project.write("2.sql", "CREATE TABLE b (n)");
        project.account.lock().unwrap().migration_replies_are_lost = true;
        project.deploy(None, prod()).await.unwrap();
        assert_eq!(project.ran(), ["1.sql", "2.sql"]);
    }

    #[tokio::test]
    async fn a_file_wrangler_ran_does_not_run_on_a_database_taken_over() {
        let mut project = Project::new(&[
            ("1.sql", "CREATE TABLE orders (id INTEGER)"),
            ("2.sql", "CREATE TABLE lines (id INTEGER)"),
        ])
        .await;
        {
            let mut account = project.account.lock().unwrap();
            let database = simulator::Database {
                name: "orders".into(),
                read_replication: false,
                location: None,
            };
            account.databases.insert("theirs".into(), database);
            let wrangler = "CREATE TABLE orders (id INTEGER); CREATE TABLE d1_migrations (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP NOT NULL); INSERT INTO d1_migrations (name) VALUES ('1.sql')";
            account.query("theirs", wrangler).unwrap();
        }
        let adopt = || Options {
            adopt: true,
            ..prod()
        };
        let said = project
            .plan(Some("orders"), adopt())
            .await
            .unwrap()
            .render(false);
        assert!(said.contains("Runs the migrations 2.sql."), "{said}");
        project.deploy(Some("orders"), adopt()).await.unwrap();
        assert_eq!(project.ran(), ["1.sql", "2.sql"]);
        project.write("1.sql", "CREATE TABLE other (id INTEGER)");
        project.state = MemoryState::new();
        let refused = project
            .plan(Some("orders"), adopt())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("1.sql was changed after this database ran it"),
            "{refused}"
        );
    }
}
