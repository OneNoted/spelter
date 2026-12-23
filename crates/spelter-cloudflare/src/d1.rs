//! D1: a SQLite database the provider creates, and the capability to
//! query one.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{d1, worker::{Request, Response}};
//!
//! declare! {
//!     pub Orders: d1::Database = d1::Database::new("Orders").migrations("migrations");
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     orders: d1::Sql<Orders>,
//! }
//!
//! #[derive(serde::Deserialize)]
//! struct Count {
//!     n: u64,
//! }
//!
//! async fn count(deps: &ApiDeps, _: Request) -> Result<Response> {
//!     let count: Option<Count> = deps.orders.first("SELECT count(*) AS n FROM orders", &[]).await?;
//!     Ok(Response::ok(format!("{} orders", count.map_or(0, |c| c.n))))
//! }
//! ```
//!
//! The directory `migrations` holds the database's tables, as files such as
//! `0001_orders.sql`: see [`Database::migrations`].

use std::marker::PhantomData;

use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

pub use crate::sql::Statement;

use crate::binding::{Allow, binding_name_of};
use crate::worker::{Env, Worker};
use serde::de::DeserializeOwned;

#[spelter::attrs]
pub struct DatabaseAttrs {
    /// The UUID a binding names.
    pub id: String,
    pub name: String,
    /// `None` in local Wrangler.
    pub account_id: Option<String>,
    /// Whether Cloudflare places [read replicas](https://developers.cloudflare.com/d1/configuration/data-location/#read-replica-locations) around the world.
    pub read_replication: Option<bool>,
}

#[spelter::resource("Cloudflare.D1.Database", attrs = DatabaseAttrs, provider = crate::Cloudflare)]
pub struct Database {
    /// The database's name, [unique in the account](https://github.com/cloudflare/workers-sdk/blob/b1ced56e11378efe3742c6eb51f96e70d572f0a4/packages/wrangler/src/d1/create.ts#L32-L55). Generated from the
    /// stack, stage and ID if omitted. Changing it replaces the database.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Where to place the primary, such as `weur` or `enam`. Cloudflare
    /// [chooses if omitted](https://developers.cloudflare.com/d1/configuration/data-location/#automatic-recommended). Changing it replaces the database.
    #[prop(immutable)]
    pub location: Option<String>,
    /// Let Cloudflare place [read replicas](https://developers.cloudflare.com/d1/best-practices/read-replication/#enable-read-replication) around the world. Off if
    /// omitted.
    pub read_replication: Option<bool>,
    #[prop(by_hand)]
    pub migrations: Option<Migrations>,
}

impl Database {
    /// The directory, from the package, of the SQL files that make this
    /// database's tables, such as `migrations/0001_orders.sql`.
    ///
    /// A deploy runs each file once, in the order of their numbers, before it
    /// uploads a Worker that has the database. A file runs whole or not at
    /// all, and one that fails stops the deploy. One that ran must stay as it
    /// is: write the next change as the next file.
    ///
    /// The database keeps their names in the table `d1_migrations`, as
    /// [Wrangler](https://developers.cloudflare.com/d1/reference/migrations/)
    /// does, so a file that Wrangler ran does not run again. A database that is
    /// only looked up, with `cx.lookup`, is left as it is.
    #[cfg_attr(spelter_function, allow(unused_mut, unused_variables))]
    pub fn migrations(mut self, directory: impl Into<String>) -> Self {
        #[cfg(not(spelter_function))]
        {
            let directory = directory.into();
            let from = directory.clone();
            let files = spelter::Output::compute(move || {
                let read = Migrations::of(from.clone());
                async { Ok(read?.files) }
            });
            let fields = [
                ("directory", Input::from(directory).erase()),
                ("files", Input::from(files).erase()),
            ];
            self.declaration
                .set("migrations", Input::<Migrations>::fields(fields));
        }
        self
    }
}

/// The capability to run SQL against the database `D`: reads, writes and
/// schema changes alike, as a [D1 binding](https://developers.cloudflare.com/d1/worker-api/d1-database/#exec) allows.
///
/// A statement is text of the program, or [`Statement::unchecked`].
/// Parameters are [numbered](https://developers.cloudflare.com/d1/worker-api/prepared-statements/#bind), `?1`, `?2`, and given as [`Value`]s. Rows
/// come back as any type that deserializes from columns by name.
///
/// With the `testing` feature, [`Sql::memory`] gives a SQLite database in
/// memory, the [engine D1 runs](https://developers.cloudflare.com/d1/worker-api/#type-conversion), so a handler can be called in a native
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

impl Value {
    pub(crate) fn to_js(&self) -> ::worker::wasm_bindgen::JsValue {
        use ::worker::wasm_bindgen::JsValue;
        match self {
            Value::Null => JsValue::NULL,
            // SQL gets a JavaScript number.
            // https://developers.cloudflare.com/d1/worker-api/#type-conversion
            Value::Integer(n) => JsValue::from_f64(*n as f64),
            Value::Real(n) => JsValue::from_f64(*n),
            Value::Text(text) => JsValue::from_str(text),
            Value::Blob(bytes) => ::worker::js_sys::Uint8Array::from(bytes.as_slice()).into(),
        }
    }
}

fn prepared(
    database: &::worker::D1Database,
    sql: &str,
    params: &[Value],
) -> spelter::Result<::worker::D1PreparedStatement> {
    let values: Vec<_> = params.iter().map(Value::to_js).collect();
    database
        .prepare(sql)
        .bind(&values)
        .map_err(crate::refusal::worker)
}

#[cfg(all(any(test, feature = "testing"), not(spelter_function)))]
pub(crate) mod memory;
#[cfg(not(spelter_function))]
pub(crate) mod migrations;
#[cfg(not(spelter_function))]
pub use migrations::Migrations;

/// The files of a database's directory of migrations.
#[cfg(spelter_function)]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Migrations {}

impl<D> Sql<D> {
    /// An empty in-memory SQLite database, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn memory() -> Self {
        Sql {
            backend: Backend::Memory(std::sync::Arc::new(std::sync::Mutex::new(
                memory::open().expect("SQLite opens a database with D1 limits"),
            ))),
            declared: PhantomData,
        }
    }

    /// An in-memory SQLite database on which `D`'s [migrations](Database::migrations)
    /// ran, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn migrated() -> spelter::Result<Self>
    where
        D: Declare<Resource = Database> + Default,
    {
        use spelter::Resource;
        let stack = spelter::StackInfo {
            name: "test".into(),
            stage: "test".into(),
        };
        let database = D::default().declare(&stack);
        let directory = database.declaration().text(&["migrations", "directory"]);
        let directory = directory.ok_or_else(|| {
            spelter::Error::invalid(format!("{} names no directory of migrations", D::NAME))
        })?;
        let sql = Self::memory();
        if let Backend::Memory(connection) = &sql.backend {
            memory::migrate(
                &mut connection.lock().unwrap(),
                &migrations::read(directory)?,
            )?;
        }
        Ok(sql)
    }

    /// Run a statement that returns no rows, such as `INSERT` or `CREATE
    /// TABLE`, and return how many rows it changed.
    pub async fn execute(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
    ) -> spelter::Result<u64> {
        let statement = statement.into();
        let sql = statement.text();
        match &self.backend {
            Backend::Live(database) => {
                let result = prepared(database, sql, params)?
                    .run()
                    .await
                    .map_err(crate::refusal::worker)?;
                Ok(result
                    .meta()
                    .map_err(crate::refusal::worker)?
                    .and_then(|meta| meta.changes)
                    .unwrap_or_default() as u64)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(connection) => {
                memory::execute(&connection.lock().unwrap(), sql, params)
            }
        }
    }

    /// Every row, each read as a `T` by column name.
    pub async fn query<T: DeserializeOwned>(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
    ) -> spelter::Result<Vec<T>> {
        let statement = statement.into();
        let sql = statement.text();
        match &self.backend {
            Backend::Live(database) => prepared(database, sql, params)?
                .all()
                .await
                .map_err(crate::refusal::worker)?
                .results::<T>()
                .map_err(crate::refusal::worker),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(connection) => memory::query(&connection.lock().unwrap(), sql, params),
        }
    }

    /// The first row read as a `T`, or `None`.
    pub async fn first<T: DeserializeOwned>(
        &self,
        statement: impl Into<Statement>,
        params: &[Value],
    ) -> spelter::Result<Option<T>> {
        Ok(self.query(statement, params).await?.into_iter().next())
    }

    /// [workers-rs's binding](https://docs.rs/worker/0.9.0/worker/d1/struct.D1Database.html#method.batch), for what these methods leave out, such as
    /// batches and sessions. `None` for a database in memory.
    pub fn binding(&self) -> Option<&::worker::D1Database> {
        match &self.backend {
            Backend::Live(database) => Some(database),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(_) => None,
        }
    }
}
