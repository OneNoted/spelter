//! Shared PostgreSQL state. Every active stage gets its own database session.
//! An advisory lock held on that session protects its writes. Losing the
//! connection releases the lock and prevents further writes from that run.
//!
//! Use a database with direct connections or session pooling. Transaction
//! pooling cannot keep a session lock across provider calls.
use std::collections::BTreeMap;
use std::sync::Arc;

use spelter_core::{
    ArchiveFormat, BoxFuture, Error, Lock, Result, Row, Sealed, StateArchive, StateStore,
    WrappedKey,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_postgres::{Client, Socket, tls::MakeTlsConnect, types::Json};
pub use tokio_postgres::{Config, NoTls};

type Connect = dyn Fn() -> BoxFuture<'static, Result<Client>> + Send + Sync;

#[derive(Clone)]
pub struct PostgresState {
    address: String,
    connect: Arc<Connect>,
    reader: Arc<Client>,
}

// Only this client holds the advisory lock. Never reconnect a writer.
struct Guard {
    stack: String,
    stage: String,
    session: AsyncMutex<Client>,
}

fn db(error: tokio_postgres::Error) -> Error {
    if error.is_closed() {
        return Error::conflict("lost PostgreSQL state connection");
    }
    let detail = error
        .as_db_error()
        .map(|e| e.message().to_owned())
        .unwrap_or_else(|| error.to_string());
    Error::msg(format!("PostgreSQL state: {detail}"))
}

// Neither '' (outputs) nor '$key' (envelope) is a valid resource ID.
const WRITE: &str = "INSERT INTO spelter_state (stack,stage,id,payload) VALUES ($1,$2,$3,$4)
    ON CONFLICT(stack,stage,id) DO UPDATE SET payload=EXCLUDED.payload";

impl PostgresState {
    /// Connect using the caller's TLS connector and create the table if
    /// absent. Supply a fresh database connection per concurrent deploy.
    pub async fn connect<T>(config: Config, tls: T) -> Result<Self>
    where
        T: MakeTlsConnect<Socket> + Clone + Send + Sync + 'static,
        T::Stream: Send + 'static,
        T::TlsConnect: Send,
        <T::TlsConnect as tokio_postgres::tls::TlsConnect<Socket>>::Future: Send,
    {
        let hosts = format!("{:?}:{:?}", config.get_hosts(), config.get_ports());
        let connect: Arc<Connect> = Arc::new(move || {
            let config = config.clone();
            let tls = tls.clone();
            Box::pin(async move {
                let (client, connection) = config.connect(tls).await.map_err(db)?;
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                Ok(client)
            })
        });
        let reader = connect().await?;
        // Serialize first-use schema creation across processes.
        reader
            .batch_execute(
                "BEGIN;
            SELECT pg_advisory_xact_lock(1799712294,1);
            CREATE TABLE IF NOT EXISTS spelter_state (
                stack text NOT NULL, stage text NOT NULL, id text NOT NULL,
                payload json NOT NULL, PRIMARY KEY(stack,stage,id)
            );
            DO $$ BEGIN
                IF (SELECT atttypid FROM pg_attribute
                    WHERE attrelid = 'spelter_state'::regclass AND attname = 'payload') = 'jsonb'::regtype
                THEN
                    ALTER TABLE spelter_state ALTER COLUMN payload TYPE json USING payload::json;
                END IF;
            END $$;
            COMMIT;",
            )
            .await
            .map_err(db)?;
        let row = reader
            .query_one(
                "SELECT current_database(), current_schema(), 'spelter_state'::regclass::oid::text",
                &[],
            )
            .await
            .map_err(db)?;
        let address = format!(
            "postgres://{hosts}/{}/{}/{}",
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2)
        );
        Ok(Self {
            address,
            connect,
            reader: Arc::new(reader),
        })
    }
}

impl Guard {
    async fn install(
        &self,
        rows: &BTreeMap<String, Row>,
        restore: Option<&StateArchive>,
        replace: bool,
    ) -> Result<()> {
        let (stack, stage) = (&self.stack, &self.stage);
        match restore {
            Some(archive) => archive.check(stack, stage)?,
            None => StateArchive::check_rows(rows)?,
        }
        let mut client = self.session.lock().await;
        let tx = client.transaction().await.map_err(db)?;
        if let Some(archive) = restore {
            if replace {
                tx.execute(
                    "DELETE FROM spelter_state WHERE stack=$1 AND stage=$2",
                    &[stack, stage],
                )
                .await
                .map_err(db)?;
            } else if tx
                .query_opt(
                    "SELECT 1 FROM spelter_state WHERE stack=$1 AND stage=$2 LIMIT 1",
                    &[stack, stage],
                )
                .await
                .map_err(db)?
                .is_some()
            {
                return Err(Error::conflict("the destination stage already has state"));
            }
            if let Some(key) = &archive.key {
                tx.execute(
                    WRITE,
                    &[
                        stack,
                        stage,
                        &"$key",
                        &Json((ArchiveFormat::Protected, key)),
                    ],
                )
                .await
                .map_err(db)?;
            }
            if let Some(outputs) = &archive.outputs {
                tx.execute(WRITE, &[stack, stage, &"", &Json(outputs)])
                    .await
                    .map_err(db)?;
            }
        } else {
            tx.execute(
                "DELETE FROM spelter_state WHERE stack=$1 AND stage=$2 AND id NOT IN ('','$key')",
                &[stack, stage],
            )
            .await
            .map_err(db)?;
        }
        let write = tx.prepare(WRITE).await.map_err(db)?;
        for (id, row) in rows {
            tx.execute(&write, &[stack, stage, &id, &Json(row)])
                .await
                .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }
}

impl StateStore for PostgresState {
    fn wrapped_key<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<WrappedKey>>> {
        Box::pin(async move {
            self.reader
                .query_opt(
                    "SELECT payload FROM spelter_state WHERE stack=$1 AND stage=$2 AND id='$key'",
                    &[&stack, &stage],
                )
                .await
                .map_err(db)?
                .map(|r| {
                    // A standalone envelope must also fence older deployers
                    // when the stage has no private values or rows yet.
                    match r.try_get::<_, Json<(ArchiveFormat, WrappedKey)>>(0) {
                        Ok(Json((ArchiveFormat::Protected, key))) => Ok(key),
                        _ => Err(Error::invalid("unsupported PostgreSQL stage key format. Use the original deployer or restore a complete backup")),
                    }
                })
                .transpose()
        })
    }

    fn address(&self) -> Result<String> {
        Ok(self.address.clone())
    }

    fn lock<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Lock>> {
        Box::pin(async move {
            let client = (self.connect)().await?;
            let locked: bool = client
                .query_one(
                    "SELECT pg_try_advisory_lock(hashtextextended($1, 0))",
                    &[&format!("spelter/{stack}/{stage}")],
                )
                .await
                .map_err(db)?
                .get(0);
            if !locked {
                return Err(Error::conflict(format!(
                    "another deploy holds {stack}/{stage}"
                )));
            }
            Ok(Box::new(Guard {
                stack: stack.into(),
                stage: stage.into(),
                session: AsyncMutex::new(client),
            }) as Lock)
        })
    }

    fn list<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(async move {
            self.reader
                .query("SELECT id,payload FROM spelter_state WHERE stack=$1 AND stage=$2 AND id NOT IN ('','$key') ORDER BY id", &[&stack, &stage])
                .await
                .map_err(db)?
                .into_iter()
                .map(|r| {
                    let id = r.get::<_, &str>(0);
                    let row = r.try_get::<_, Json<Row>>(1).map_err(|_| {
                        Error::invalid(format!("invalid PostgreSQL resource record {id:?}. Restore a complete stage backup"))
                    })?.0;
                    if id != row.id() {
                        return Err(Error::invalid(format!("the resource ID in PostgreSQL record {id:?} does not match its key. Restore a complete stage backup")));
                    }
                    Ok(row)
                })
                .collect()
        })
    }

    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Sealed>>> {
        Box::pin(async move {
            self.reader
                .query_opt(
                    "SELECT payload FROM spelter_state WHERE stack=$1 AND stage=$2 AND id=''",
                    &[&stack, &stage],
                )
                .await
                .map_err(db)?
                .map(|r| {
                    r.try_get::<_, Json<Sealed>>(0).map(|j| j.0).map_err(|_| {
                        Error::invalid(
                            "invalid PostgreSQL output record. Restore a complete stage backup",
                        )
                    })
                })
                .transpose()
        })
    }

    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            Ok(self
                .reader
                .query(
                    "SELECT DISTINCT stage FROM spelter_state WHERE stack=$1 ORDER BY stage",
                    &[&stack],
                )
                .await
                .map_err(db)?
                .into_iter()
                .map(|r| r.get(0))
                .collect())
        })
    }
}

impl spelter_core::StateWriter for Guard {
    fn put_key<'a>(&'a self, key: &'a WrappedKey) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.session
                .lock()
                .await
                .execute(
                    WRITE,
                    &[
                        &self.stack,
                        &self.stage,
                        &"$key",
                        &Json((ArchiveFormat::Protected, key)),
                    ],
                )
                .await
                .map_err(db)?;
            Ok(())
        })
    }

    fn replace_stage<'a>(&'a self, archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.install(&archive.rows, Some(archive), true))
    }

    fn prepare_clear(&self) -> Result<BoxFuture<'_, Result<()>>> {
        Ok(Box::pin(async move {
            let (stack, stage) = (&self.stack, &self.stage);
            self.session
                .lock()
                .await
                .execute(
                    "DELETE FROM spelter_state WHERE stack=$1 AND stage=$2",
                    &[stack, stage],
                )
                .await
                .map_err(db)?;
            Ok(())
        }))
    }

    fn put<'a>(&'a self, row: &'a Row) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (stack, stage) = (&self.stack, &self.stage);
            if let Some(reason) = spelter_core::invalid_id(row.id()) {
                return Err(Error::invalid(reason));
            }
            self.session
                .lock()
                .await
                .execute(WRITE, &[stack, stage, &row.id(), &Json(row)])
                .await
                .map_err(db)?;
            Ok(())
        })
    }

    fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (stack, stage) = (&self.stack, &self.stage);
            if spelter_core::invalid_id(id).is_some() {
                return Err(Error::invalid("invalid resource ID"));
            }
            self.session
                .lock()
                .await
                .execute(
                    "DELETE FROM spelter_state WHERE stack=$1 AND stage=$2 AND id=$3",
                    &[stack, stage, &id],
                )
                .await
                .map_err(db)?;
            Ok(())
        })
    }

    fn replace_rows<'a>(&'a self, rows: &'a BTreeMap<String, Row>) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.install(rows, None, false))
    }

    fn restore<'a>(&'a self, archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.install(&archive.rows, Some(archive), false))
    }

    fn put_outputs<'a>(&'a self, outputs: Option<&'a Sealed>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (stack, stage) = (&self.stack, &self.stage);
            let client = self.session.lock().await;
            if let Some(outputs) = outputs {
                client
                    .execute(WRITE, &[stack, stage, &"", &Json(outputs)])
                    .await
                    .map_err(db)?;
            } else {
                client
                    .execute(
                        "DELETE FROM spelter_state WHERE stack=$1 AND stage=$2 AND id=''",
                        &[stack, stage],
                    )
                    .await
                    .map_err(db)?;
            }
            Ok(())
        })
    }
}

/// Linking this crate supplies a local Unix socket backend to the CLI.
/// For network connections use `PostgresState::connect` with a TLS connector.
#[cfg(all(unix, not(spelter_function)))]
mod cli {
    use super::*;
    spelter::contribute!(spelter::Contribution {
        name: "postgres",
        commands: &[],
        dev: None,
        backends: &[spelter::StateBackend {
            name: "postgres",
            description: "PostgreSQL over a Unix socket in SPELTER_POSTGRES_SOCKET",
            connect: || Box::pin(async {
                let socket = spelter::lookup_secret("SPELTER_POSTGRES_SOCKET")?;
                let socket = std::path::Path::new(socket.expose());
                if !socket.is_absolute() {
                    return Err(Error::invalid(
                        "SPELTER_POSTGRES_SOCKET must be an absolute directory",
                    ));
                }
                let mut config = Config::new();
                config.host_path(socket).dbname(
                    std::env::var("SPELTER_POSTGRES_DATABASE")
                        .unwrap_or_else(|_| "postgres".to_string()),
                );
                Ok(Arc::new(PostgresState::connect(config, NoTls).await?) as Arc<dyn StateStore>)
            }),
        }],
    });
}
