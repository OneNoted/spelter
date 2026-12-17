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
//! async fn count(deps: &Deps, _: Request) -> worker::Result<Response> {
//!     let rows = deps.orders.prepare("SELECT count(*) AS n FROM orders").all().await?;
//!     Ok(Response::ok(format!("{} rows", rows.results::<serde_json::Value>()?.len())))
//! }
//! ```

use std::marker::PhantomData;
use std::ops::Deref;

use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

use crate::binding::{Allow, binding_name_of};
use crate::worker::{Env, Worker};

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
/// It dereferences to workers-rs's [`D1Database`](::worker::D1Database).
pub struct Sql<D> {
    database: ::worker::D1Database,
    declared: PhantomData<fn() -> D>,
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
            database: env.d1(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?,
            declared: PhantomData,
        })
    }
}

impl<D> Deref for Sql<D> {
    type Target = ::worker::D1Database;

    fn deref(&self) -> &Self::Target {
        &self.database
    }
}
