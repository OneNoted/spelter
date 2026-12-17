//! Workers KV: a namespace the provider creates, and the capability to
//! use one.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{kv, worker::{self, Request, Response}};
//!
//! declare! {
//!     pub Notes: kv::Namespace = kv::Namespace::new("Notes");
//! }
//!
//! #[derive(Bindings)]
//! pub struct Deps {
//!     notes: kv::Store<Notes>,
//! }
//!
//! async fn read(deps: &Deps, request: Request) -> worker::Result<Response> {
//!     let note = deps.notes.get(request.path()).text().await?;
//!     Ok(Response::ok(note.unwrap_or_default()))
//! }
//! ```

use std::marker::PhantomData;
use std::ops::Deref;

use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

use crate::binding::{Allow, binding_name_of};
use crate::worker::{Env, Worker};

/// What a deployed namespace reports.
#[spelter::attrs]
pub struct NamespaceAttrs {
    /// The namespace's ID, which a binding names.
    pub id: String,
    /// Its title.
    pub title: String,
    /// The account it is in. `None` in local Wrangler.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Where its data is kept, if restricted.
    #[serde(default)]
    pub jurisdiction: Option<String>,
}

/// A Workers KV namespace.
///
/// ```
/// use spelter_cloudflare::kv;
///
/// spelter::declare! {
///     pub Sessions: kv::Namespace = kv::Namespace::new("Sessions");
/// }
/// ```
#[spelter::resource("Cloudflare.KV.Namespace", attrs = NamespaceAttrs, provider = crate::Cloudflare)]
pub struct Namespace {
    /// The namespace's title, unique in the account. Generated from the
    /// stack, stage and ID if omitted. Changing it renames the namespace.
    pub title: Option<String>,
    /// Keep the data in this jurisdiction: `eu`, `fedramp` or `us`.
    /// Changing it replaces the namespace.
    #[prop(immutable)]
    pub jurisdiction: Option<String>,
}

/// The capability to read, write, list and delete the keys of the
/// namespace `N`.
///
/// A KV binding gives the Worker the whole namespace; Cloudflare has no
/// read-only binding. The plan says the Worker may read and write `N`.
/// It dereferences to workers-rs's [`KvStore`](::worker::kv::KvStore).
pub struct Store<N> {
    store: ::worker::kv::KvStore,
    namespace: PhantomData<fn() -> N>,
}

impl<N> Bindings<Worker> for Store<N>
where
    N: Declare<Resource = Namespace> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<N>();
        let namespace = cx.resolve::<N>();
        Ok(Grant::new("Cloudflare.KV.Store", name.clone())
            .may("read and write", &namespace)
            .allow(Allow::binding(
                &name,
                "kv_namespace",
                [("namespace_id", Input::from(&namespace.id).erase())],
            )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        Ok(Store {
            store: env.kv(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?,
            namespace: PhantomData,
        })
    }
}

impl<N> Deref for Store<N> {
    type Target = ::worker::kv::KvStore;

    fn deref(&self) -> &Self::Target {
        &self.store
    }
}
