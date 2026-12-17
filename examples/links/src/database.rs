use std::time::Duration;

use spelter::{Bindings, Connected, Connector, Result, ResultExt};
use spelter_kubernetes::{Process, SecretKey, generated_key, service};
use tokio_postgres::{Client, Config, NoTls};

service!(Postgres, "postgres", 5432);
generated_key!(Migrator, "postgres-migrator", "migrator");
generated_key!(pub Writer, "postgres-writer", "writer");
generated_key!(pub Reader, "postgres-reader", "reader");
generated_key!(pub Counter, "postgres-analytics", "analytics");
generated_key!(Janitor, "postgres-cleanup", "cleanup");

pub type Database<Role> = Connected<Login<Role>>;

#[derive(Bindings)]
pub struct Login<Role> {
    server: Postgres,
    role: Role,
}

impl<Role: SecretKey> Connector for Login<Role> {
    type Client = Client;

    async fn open(self) -> Result<Client> {
        self.server
            .login(&format!("links_{}", Role::KEY), self.role.expose())
            .await
    }
}

#[cfg(feature = "deploy")]
pub fn deploy(ns: &spelter_kubernetes::Namespace) -> Result<()> {
    use spelter_kubernetes::Deployment;
    const POSTGRES: &str = "docker.io/library/postgres:18.3-alpine@sha256:54451ecb8ab38c24c3ec123f2fd501303a3a1856a5c66e98cecf2460d5e1e9d7";
    ns.deploy(
        Deployment::service::<Postgres>(POSTGRES)
            .recreate()
            .run_as(70)
            .writable_root()
            .env("PGDATA", "/tmp/pgdata")
            .env("POSTGRES_DB", "links")
            .env("POSTGRES_USER", Migrator::KEY)
            .secret::<Migrator>("POSTGRES_PASSWORD"),
    )?;
    Ok(())
}

impl Postgres {
    pub async fn login(&self, user: &str, password: &str) -> Result<Client> {
        let mut config = Config::new();
        config
            .host(self.host())
            .port(Self::PORT)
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
}

#[derive(Bindings)]
pub struct Migration {
    database: Postgres,
    admin: Migrator,
    writer: Writer,
    reader: Reader,
    analytics: Counter,
    cleanup: Janitor,
}

impl Process for Migration {
    const NAME: &'static str = "migrate";

    async fn run(self) -> Result<()> {
        let mut db = self
            .database
            .login(Migrator::KEY, self.admin.expose())
            .await?;
        let tx = db.transaction().await?;
        tx.batch_execute(include_str!("schema.sql"))
            .await
            .context("creating links tables")?;
        for (role, password) in [
            ("links_writer", self.writer.expose()),
            ("links_reader", self.reader.expose()),
            ("links_analytics", self.analytics.expose()),
            ("links_cleanup", self.cleanup.expose()),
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
}

#[derive(Bindings)]
pub struct Cleanup {
    database: Database<Janitor>,
}

impl Process for Cleanup {
    const NAME: &'static str = "cleanup";

    async fn run(self) -> Result<()> {
        let count = self
            .database
            .execute(
                "DELETE FROM clicks WHERE occurred < now() - interval '30 days'",
                &[],
            )
            .await?;
        println!("expired {count} clicks");
        Ok(())
    }
}
