//! D1: a SQLite database the provider creates, and the capability to
//! query one.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{d1, worker::{self, Request, Response}};
//!
//! declare! {
//!     pub Orders: d1::Database = d1::Database::new("Orders");
//! }
//!
//! #[derive(Bindings)]
//! pub struct Deps {
//!     orders: d1::Sql<Orders>,
//! }
//!
//! #[derive(serde::Deserialize)]
//! struct Count {
//!     n: u64,
//! }
//!
//! async fn count(deps: &Deps, _: Request) -> worker::Result<Response> {
//!     let count: Option<Count> = deps.orders.first("SELECT count(*) AS n FROM orders", &[]).await?;
//!     Ok(Response::ok(format!("{} orders", count.map_or(0, |c| c.n))))
//! }
//! ```

use std::marker::PhantomData;

use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

use crate::binding::{Allow, binding_name_of};
use crate::worker::{self, Env, Worker};
use serde::de::DeserializeOwned;

/// What a deployed database reports.
#[spelter::attrs]
pub struct DatabaseAttrs {
    /// The database's UUID, which a binding names.
    pub id: String,
    /// Its name.
    pub name: String,
    /// The account it is in. `None` in local Wrangler.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Whether Cloudflare places read replicas around the world.
    #[serde(default)]
    pub read_replication: Option<bool>,
}

/// A D1 database.
#[spelter::resource("Cloudflare.D1.Database", attrs = DatabaseAttrs, provider = crate::Cloudflare)]
pub struct Database {
    /// The database's name, unique in the account. Generated from the
    /// stack, stage and ID if omitted. Changing it replaces the database.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Where to place the primary, such as `weur` or `enam`. Cloudflare
    /// chooses if omitted. Changing it replaces the database.
    #[prop(immutable)]
    pub location: Option<String>,
    /// Let Cloudflare place read replicas around the world. Off if
    /// omitted.
    pub read_replication: Option<bool>,
}

/// The capability to run SQL against the database `D`: reads, writes and
/// schema changes alike, as a D1 binding allows.
///
/// Parameters are numbered, `?1`, `?2`, and given as [`Value`]s. Rows
/// come back as any type that deserializes from columns by name.
///
/// With the `testing` feature, [`Sql::memory`] gives a SQLite database in
/// memory, the engine D1 runs, so a handler can be called in a native
/// test.
pub struct Sql<D> {
    backend: Backend,
    declared: PhantomData<fn() -> D>,
}

enum Backend {
    Live(::worker::D1Database),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>),
}

/// A value bound to a statement.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

macro_rules! value_from {
    ($($from:ty => |$v:ident| $to:expr),* $(,)?) => {
        $(impl From<$from> for Value {
            fn from($v: $from) -> Self {
                $to
            }
        })*
    };
}

value_from!(
    i64 => |v| Value::Integer(v),
    i32 => |v| Value::Integer(v.into()),
    u32 => |v| Value::Integer(v.into()),
    f64 => |v| Value::Real(v),
    bool => |v| Value::Integer(v.into()),
    &str => |v| Value::Text(v.to_owned()),
    String => |v| Value::Text(v),
    &String => |v| Value::Text(v.clone()),
    Vec<u8> => |v| Value::Blob(v),
);

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map_or(Value::Null, Into::into)
    }
}

impl<D> Bindings<Worker> for Sql<D>
where
    D: Declare<Resource = Database> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<D>();
        let database = cx.resolve::<D>();
        Ok(Grant::new("Cloudflare.D1.Sql", name.clone())
            .may("read and write", &database)
            .allow(Allow::binding(
                &name,
                "d1",
                [("database_id", Input::from(&database.id).erase())],
            )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        Ok(Sql {
            backend: Backend::Live(env.d1(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?),
            declared: PhantomData,
        })
    }
}

fn statement(
    database: &::worker::D1Database,
    sql: &str,
    params: &[Value],
) -> worker::Result<::worker::D1PreparedStatement> {
    use ::worker::wasm_bindgen::JsValue;
    let values: Vec<JsValue> = params
        .iter()
        .map(|value| match value {
            Value::Null => JsValue::NULL,
            // A D1 number is a JavaScript number.
            Value::Integer(n) => JsValue::from_f64(*n as f64),
            Value::Real(n) => JsValue::from_f64(*n),
            Value::Text(text) => JsValue::from_str(text),
            Value::Blob(bytes) => ::worker::js_sys::Uint8Array::from(bytes.as_slice()).into(),
        })
        .collect();
    Ok(database.prepare(sql).bind(&values)?)
}

#[cfg(all(feature = "testing", not(spelter_function)))]
fn sqlite_params(params: &[Value]) -> Vec<rusqlite::types::Value> {
    use rusqlite::types::Value as Sqlite;
    params
        .iter()
        .map(|value| match value {
            Value::Null => Sqlite::Null,
            Value::Integer(n) => Sqlite::Integer(*n),
            Value::Real(n) => Sqlite::Real(*n),
            Value::Text(text) => Sqlite::Text(text.clone()),
            Value::Blob(bytes) => Sqlite::Blob(bytes.clone()),
        })
        .collect()
}

/// Every row as a JSON object by column name, as D1 gives rows.
#[cfg(all(feature = "testing", not(spelter_function)))]
fn sqlite_rows(
    connection: &rusqlite::Connection,
    sql: &str,
    params: &[Value],
) -> worker::Result<Vec<serde_json::Value>> {
    use rusqlite::types::ValueRef;
    let mut statement = connection.prepare(sql)?;
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let rows = statement.query_map(rusqlite::params_from_iter(sqlite_params(params)), |row| {
        let mut object = serde_json::Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => serde_json::Value::Null,
                ValueRef::Integer(n) => n.into(),
                ValueRef::Real(n) => n.into(),
                ValueRef::Text(text) => String::from_utf8_lossy(text).into_owned().into(),
                ValueRef::Blob(bytes) => bytes.to_vec().into(),
            };
            object.insert(name.clone(), value);
        }
        Ok(serde_json::Value::Object(object))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

impl<D> Sql<D> {
    /// A SQLite database in memory, empty, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn memory() -> Self {
        Sql {
            backend: Backend::Memory(std::sync::Arc::new(std::sync::Mutex::new(
                rusqlite::Connection::open_in_memory().expect("SQLite opens a database in memory"),
            ))),
            declared: PhantomData,
        }
    }

    /// Run a statement that returns no rows, such as an `INSERT` or a
    /// `CREATE TABLE`, and return how many rows it changed.
    pub async fn execute(&self, sql: &str, params: &[Value]) -> worker::Result<u64> {
        match &self.backend {
            Backend::Live(database) => {
                let result = statement(database, sql, params)?.run().await?;
                Ok(result
                    .meta()?
                    .and_then(|meta| meta.changes)
                    .unwrap_or_default() as u64)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(connection) => Ok(connection
                .lock()
                .unwrap()
                .execute(sql, rusqlite::params_from_iter(sqlite_params(params)))?
                as u64),
        }
    }

    /// Every row a query returns, each read as a `T` by column name.
    pub async fn query<T: DeserializeOwned>(
        &self,
        sql: &str,
        params: &[Value],
    ) -> worker::Result<Vec<T>> {
        match &self.backend {
            Backend::Live(database) => Ok(statement(database, sql, params)?
                .all()
                .await?
                .results::<T>()?),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(connection) => {
                let rows = sqlite_rows(&connection.lock().unwrap(), sql, params)?;
                Ok(rows
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<Result<_, _>>()?)
            }
        }
    }

    /// The first row a query returns, read as a `T`, or `None`.
    pub async fn first<T: DeserializeOwned>(
        &self,
        sql: &str,
        params: &[Value],
    ) -> worker::Result<Option<T>> {
        Ok(self.query(sql, params).await?.into_iter().next())
    }

    /// workers-rs's binding, for what these methods leave out, such as
    /// batches and sessions. `None` for a database in memory.
    pub fn binding(&self) -> Option<&::worker::D1Database> {
        match &self.backend {
            Backend::Live(database) => Some(database),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(_) => None,
        }
    }
}
