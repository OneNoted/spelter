//! Workers KV: a namespace the provider creates, and the capability to
//! use one.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{kv, worker::{Request, Response}};
//!
//! declare! {
//!     pub Notes: kv::Namespace = kv::Namespace::new("Notes");
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     notes: kv::Store<Notes>,
//! }
//!
//! async fn read(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     let note = deps.notes.get(request.path()).await?;
//!     Ok(Response::ok(note.unwrap_or_default()))
//! }
//! ```

use std::marker::PhantomData;

use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

use crate::binding::{Allow, binding_name_of};
use crate::worker::{Env, Worker};

/// What a deployed namespace reports.
#[spelter::attrs]
pub struct NamespaceAttrs {
    /// The namespace's ID, which a binding names.
    pub id: String,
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
    /// The namespace's title, [unique in the account](https://developers.cloudflare.com/api/kv/namespaces/methods/create/). Generated from the
    /// stack, stage and ID if omitted. Changing it renames the namespace.
    pub title: Option<String>,
    /// Keep the data in this [jurisdiction](https://developers.cloudflare.com/api/kv/namespaces/methods/create/): `eu`, `fedramp` or `us`.
    /// Changing it replaces the namespace.
    #[prop(immutable)]
    pub jurisdiction: Option<String>,
}

/// The capability to read, write, list and delete the keys of the
/// namespace `N`.
///
/// A [KV binding](https://developers.cloudflare.com/kv/api/) grants read and write access to the whole namespace.
/// The plan shows both permissions for `N`.
///
/// With the `testing` feature, [`Store::memory`] gives one that keeps its
/// keys in memory, so a handler can be called in a native test.
pub struct Store<N> {
    backend: Backend,
    namespace: PhantomData<fn() -> N>,
}

enum Backend {
    Live(::worker::kv::KvStore),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>),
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
            backend: Backend::Live(env.kv(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?),
            namespace: PhantomData,
        })
    }
}

/// The longest key KV takes, in bytes, and the largest value: "Keys have a
/// maximum length of 512 bytes" and "A key cannot be empty or be exactly
/// equal to `.` or `..`"
/// (<https://developers.cloudflare.com/kv/api/write-key-value-pairs/>);
/// a value is at most 25 MiB
/// (<https://developers.cloudflare.com/kv/platform/limits/>).
#[cfg(all(feature = "testing", not(spelter_function)))]
const LONGEST_KEY: usize = 512;
#[cfg(all(feature = "testing", not(spelter_function)))]
const LARGEST_VALUE: usize = 25 * 1024 * 1024;

#[cfg(all(feature = "testing", not(spelter_function)))]
fn refused(key: &str, operation: &str) -> spelter::Result<()> {
    let refusal = match key {
        "" => "Key name cannot be empty.".to_owned(),
        "." | ".." => format!("\"{key}\" is not allowed as a key name."),
        _ if key.len() > LONGEST_KEY => format!(
            "KV {operation} failed: 414 UTF-8 encoded length of {} exceeds key length limit of {LONGEST_KEY}.",
            key.len()
        ),
        _ => return Ok(()),
    };
    Err(spelter::Error::msg(refusal))
}

impl<N> Store<N> {
    /// A store that keeps its keys in memory, empty, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn memory() -> Self {
        Store {
            backend: Backend::Memory(Default::default()),
            namespace: PhantomData,
        }
    }

    /// The value of `key` as text, or `None` if there is none.
    pub async fn get(&self, key: &str) -> spelter::Result<Option<String>> {
        match self.get_bytes(key).await? {
            Some(bytes) => Ok(Some(String::from_utf8(bytes)?)),
            None => Ok(None),
        }
    }

    /// The value of `key` as bytes, or `None` if there is none.
    pub async fn get_bytes(&self, key: &str) -> spelter::Result<Option<Vec<u8>>> {
        match &self.backend {
            Backend::Live(store) => store.get(key).bytes().await.map_err(crate::refusal::kv),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(keys) => {
                refused(key, "GET")?;
                Ok(keys.lock().unwrap().get(key).cloned())
            }
        }
    }

    /// Set `key` to `value`.
    pub async fn put(&self, key: &str, value: impl AsRef<[u8]>) -> spelter::Result<()> {
        match &self.backend {
            Backend::Live(store) => store
                .put_bytes(key, value.as_ref())
                .map_err(crate::refusal::kv)?
                .execute()
                .await
                .map_err(crate::refusal::kv),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(keys) => {
                refused(key, "PUT")?;
                let length = value.as_ref().len();
                if length > LARGEST_VALUE {
                    return Err(spelter::Error::msg(format!(
                        "KV PUT failed: 413 Value length of {length} exceeds limit of {LARGEST_VALUE}."
                    )));
                }
                keys.lock()
                    .unwrap()
                    .insert(key.to_owned(), value.as_ref().to_vec());
                Ok(())
            }
        }
    }

    /// Remove `key`. Removing a key that is not there is not an error.
    pub async fn delete(&self, key: &str) -> spelter::Result<()> {
        match &self.backend {
            Backend::Live(store) => store.delete(key).await.map_err(crate::refusal::kv),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(keys) => {
                refused(key, "DELETE")?;
                keys.lock().unwrap().remove(key);
                Ok(())
            }
        }
    }

    /// Every key that starts with `prefix`, in order.
    pub async fn list(&self, prefix: &str) -> spelter::Result<Vec<String>> {
        match &self.backend {
            Backend::Live(store) => {
                let mut keys = Vec::new();
                let mut cursor = None;
                loop {
                    let mut list = store.list().prefix(prefix.to_owned());
                    if let Some(cursor) = cursor.take() {
                        list = list.cursor(cursor);
                    }
                    let page = list.execute().await.map_err(crate::refusal::kv)?;
                    keys.extend(page.keys.into_iter().map(|key| key.name));
                    match page.cursor {
                        Some(next) if !page.list_complete => cursor = Some(next),
                        _ => return Ok(keys),
                    }
                }
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(keys) => {
                if prefix.len() > LONGEST_KEY {
                    refused(prefix, "GET")?;
                }
                Ok(keys
                    .lock()
                    .unwrap()
                    .keys()
                    .filter(|key| key.starts_with(prefix))
                    .cloned()
                    .collect())
            }
        }
    }

    /// [workers-rs's binding](https://docs.rs/worker/0.9.0/worker/kv/struct.PutOptionsBuilder.html#method.metadata), for what these methods leave out, such as
    /// expiry and metadata. `None` for a store in memory.
    pub fn binding(&self) -> Option<&::worker::kv::KvStore> {
        match &self.backend {
            Backend::Live(store) => Some(store),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(_) => None,
        }
    }
}
