use std::time::Duration;

use spelter::{Bindings, Connected, Connector, Result, ResultExt};
use spelter_kubernetes::{CronJob, Deployment, Job, SecretKey, Service, generated_key};
use tokio_postgres::{Client, Config, NoTls};

generated_key!(Migrator, "postgres-migrator", "migrator");
generated_key!(pub Writer, "postgres-writer", "writer");
generated_key!(pub Reader, "postgres-reader", "reader");
generated_key!(pub Counter, "postgres-analytics", "analytics");
generated_key!(Janitor, "postgres-cleanup", "cleanup");

const POSTGRES: &str = "docker.io/library/postgres:18.3-alpine@sha256:54451ecb8ab38c24c3ec123f2fd501303a3a1856a5c66e98cecf2460d5e1e9d7";

spelter::declare! {
    pub Postgres: Deployment = Deployment::new("postgres")
        .image(POSTGRES)
        .port(5432)
        .recreate()
        .run_as(70)
        .writable_root()
        .env("PGDATA", "/tmp/pgdata")
        .env("POSTGRES_DB", "links")
        .env("POSTGRES_USER", Migrator::KEY)
        .secret::<Migrator>("POSTGRES_PASSWORD");
    /// Creates the tables and a login for each role. The program's other
    /// workloads wait for it.
    pub Migrate: Job<Migration> = Job::new("migrate").handler(migrate).runs_first();
    /// Expires clicks older than thirty days, nightly.
    pub Cleanup: CronJob<Expiry> = CronJob::new("cleanup", "0 3 * * *").handler(expire);
}

/// A live client that logs in as `Role`.
pub type Database<Role> = Connected<Login<Role>>;

#[derive(Bindings)]
pub struct Login<Role> {
    server: Service<Postgres>,
    role: Role,
}

impl<Role: SecretKey> Connector for Login<Role> {
    type Client = Client;

    async fn open(self) -> Result<Client> {
        login(&self.server, &role(&self.role), self.role.expose()).await
    }
}

/// The database role that a key logs in as.
fn role<K: SecretKey>(_: &K) -> String {
    format!("links_{}", K::KEY)
}

async fn login(server: &Service<Postgres>, user: &str, password: &str) -> Result<Client> {
    let mut config = Config::new();
    config
        .host(server.host())
        .port(server.port())
        .user(user)
        .password(password)
        .dbname("links")
        .connect_timeout(Duration::from_secs(3));
    let mut retries = 10;
    let (client, connection) = loop {
        match config.connect(NoTls).await {
            Ok(pair) => break pair,
            Err(_) if retries > 0 => {
                retries -= 1;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    tokio::spawn(async move {
        if connection.await.is_err() {
            eprintln!("database disconnected");
        }
    });
    Ok(client)
}

#[derive(Bindings)]
pub struct Migration {
    database: Service<Postgres>,
    admin: Migrator,
    writer: Writer,
    reader: Reader,
    analytics: Counter,
    cleanup: Janitor,
}

async fn migrate(keys: Migration) -> Result<()> {
    let mut db = login(&keys.database, Migrator::KEY, keys.admin.expose()).await?;
    let tx = db.transaction().await?;
    tx.batch_execute(include_str!("schema.sql"))
        .await
        .context("creating links tables")?;
    for (role, password) in [
        (role(&keys.writer), keys.writer.expose()),
        (role(&keys.reader), keys.reader.expose()),
        (role(&keys.analytics), keys.analytics.expose()),
        (role(&keys.cleanup), keys.cleanup.expose()),
    ] {
        tx.execute(
            "SELECT pg_temp.configure_login($1, $2)",
            &[&role, &password],
        )
        .await
        .map_err(|_| spelter::Error::msg(format!("could not configure {role}")))?;
    }
    tx.batch_execute(include_str!("permissions.sql"))
        .await
        .context("granting access")?;
    tx.commit().await?;
    println!("migration committed");
    Ok(())
}

#[derive(Bindings)]
pub struct Expiry {
    database: Database<Janitor>,
}

async fn expire(expiry: Expiry) -> Result<()> {
    let count = expiry
        .database
        .execute(
            "DELETE FROM clicks WHERE occurred < now() - interval '30 days'",
            &[],
        )
        .await?;
    println!("expired {count} clicks");
    Ok(())
}
