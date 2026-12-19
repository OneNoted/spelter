//! R2: a bucket the provider creates, and the capability to use one.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{r2, worker::{Request, Response}};
//!
//! declare! {
//!     pub Uploads: r2::Bucket = r2::Bucket::new("Uploads");
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     uploads: r2::Objects<Uploads>,
//! }
//!
//! async fn store(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     let key = request.path().trim_start_matches('/').to_owned();
//!     let body = request.bytes().await?;
//!     deps.uploads.put(&key, body.to_vec()).await?;
//!     Ok(Response::ok("stored"))
//! }
//! ```

use std::marker::PhantomData;

use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

use crate::binding::{Allow, binding_name_of};
use crate::worker::{Env, Worker};

/// What a deployed bucket reports.
#[spelter::attrs]
pub struct BucketAttrs {
    /// The bucket's name, which a binding names.
    pub name: String,
    /// The account it is in. `None` in local Wrangler.
    #[serde(default)]
    pub account_id: Option<String>,
    /// The storage class new objects get.
    #[serde(default)]
    pub storage_class: Option<StorageClass>,
    /// When Cloudflare created it, as Cloudflare reports it. A bucket of
    /// the same name created at another time is another bucket. `None` in
    /// local Wrangler.
    #[serde(default)]
    pub created: Option<String>,
}

/// The storage class of new objects in a bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StorageClass {
    #[default]
    Standard,
    InfrequentAccess,
}

#[spelter::resource("Cloudflare.R2.Bucket", attrs = BucketAttrs, provider = crate::Cloudflare)]
pub struct Bucket {
    /// The bucket's name: [lowercase letters, digits and hyphens](https://developers.cloudflare.com/r2/buckets/create-buckets/). Generated
    /// from the stack, stage and ID if omitted. Changing it replaces the
    /// bucket.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Where to place the bucket, such as [`weur` or `enam`](https://developers.cloudflare.com/r2/reference/data-location/#location-hints). Cloudflare
    /// chooses if omitted. Changing it replaces the bucket.
    #[prop(immutable)]
    pub location: Option<String>,
    /// The storage class new objects get. [`Standard`](https://developers.cloudflare.com/r2/buckets/storage-classes/#standard-storage) if omitted.
    pub storage_class: Option<StorageClass>,
}

/// The capability to read, write, list and delete the objects of the
/// bucket `B`.
///
/// An [R2 binding](https://developers.cloudflare.com/r2/api/workers/workers-api-reference/#bucket-method-definitions) gives the Worker access to the whole bucket.
///
/// With the `testing` feature, [`Objects::memory`] gives a bucket in
/// memory, so a handler can be called in a native test.
pub struct Objects<B> {
    backend: Backend,
    declared: PhantomData<fn() -> B>,
}

enum Backend {
    Live(::worker::Bucket),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>),
}

impl<B> Bindings<Worker> for Objects<B>
where
    B: Declare<Resource = Bucket> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<B>();
        let bucket = cx.resolve::<B>();
        Ok(Grant::new("Cloudflare.R2.Objects", name.clone())
            .may("read and write", &bucket)
            .allow(Allow::binding(
                &name,
                "r2_bucket",
                [("bucket_name", Input::from(&bucket.name).erase())],
            )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        Ok(Objects {
            backend: Backend::Live(env.bucket(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?),
            declared: PhantomData,
        })
    }
}

/// The longest key R2 takes: "Object key length 1,024 bytes"
/// (<https://developers.cloudflare.com/r2/platform/limits/>).
#[cfg(all(feature = "testing", not(spelter_function)))]
const LONGEST_KEY: usize = 1024;

#[cfg(all(feature = "testing", not(spelter_function)))]
fn refused(key: &str, operation: &str) -> spelter::Result<()> {
    if key.len() > LONGEST_KEY {
        return Err(spelter::Error::msg(format!(
            "{operation}: The specified object name is not valid. (10020)"
        )));
    }
    Ok(())
}

impl<B> Objects<B> {
    /// A bucket in memory, empty, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn memory() -> Self {
        Objects {
            backend: Backend::Memory(Default::default()),
            declared: PhantomData,
        }
    }

    /// The object `key`, or `None` if there is none.
    pub async fn get(&self, key: &str) -> spelter::Result<Option<Vec<u8>>> {
        match &self.backend {
            Backend::Live(bucket) => match bucket
                .get(key)
                .execute()
                .await
                .map_err(crate::refusal::worker)?
            {
                Some(object) => match object.body() {
                    Some(body) => Ok(Some(body.bytes().await.map_err(crate::refusal::worker)?)),
                    None => Ok(Some(Vec::new())),
                },
                None => Ok(None),
            },
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(objects) => {
                refused(key, "get")?;
                Ok(objects.lock().unwrap().get(key).cloned())
            }
        }
    }

    /// The object `key` as text, or `None` if there is none.
    pub async fn get_text(&self, key: &str) -> spelter::Result<Option<String>> {
        match self.get(key).await? {
            Some(bytes) => Ok(Some(String::from_utf8(bytes)?)),
            None => Ok(None),
        }
    }

    /// Write the object `key`.
    pub async fn put(&self, key: &str, body: impl Into<Vec<u8>>) -> spelter::Result<()> {
        match &self.backend {
            Backend::Live(bucket) => {
                bucket
                    .put(key, body.into())
                    .execute()
                    .await
                    .map_err(crate::refusal::worker)?;
                Ok(())
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(objects) => {
                refused(key, "put")?;
                objects.lock().unwrap().insert(key.to_owned(), body.into());
                Ok(())
            }
        }
    }

    /// Delete the object `key`. Deleting one that is not there is not an
    /// error.
    pub async fn delete(&self, key: &str) -> spelter::Result<()> {
        match &self.backend {
            Backend::Live(bucket) => bucket.delete(key).await.map_err(crate::refusal::worker),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(objects) => {
                refused(key, "delete")?;
                objects.lock().unwrap().remove(key);
                Ok(())
            }
        }
    }

    /// The key of every object that starts with `prefix`, in order.
    pub async fn list(&self, prefix: &str) -> spelter::Result<Vec<String>> {
        match &self.backend {
            Backend::Live(bucket) => {
                let mut keys = Vec::new();
                let mut cursor = None;
                loop {
                    let mut list = bucket.list().prefix(prefix);
                    if let Some(cursor) = cursor.take() {
                        list = list.cursor(cursor);
                    }
                    let page = list.execute().await.map_err(crate::refusal::worker)?;
                    keys.extend(page.objects().iter().map(|object| object.key()));
                    match page.cursor() {
                        Some(next) if page.truncated() => cursor = Some(next),
                        _ => return Ok(keys),
                    }
                }
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(objects) => Ok(objects
                .lock()
                .unwrap()
                .keys()
                .filter(|key| key.starts_with(prefix))
                .cloned()
                .collect()),
        }
    }

    /// [workers-rs's binding](https://docs.rs/worker/0.9.0/worker/struct.Bucket.html#method.create_multipart_upload), for what these methods leave out, such as
    /// ranges, conditions and multipart uploads. `None` for a bucket in
    /// memory.
    pub fn binding(&self) -> Option<&::worker::Bucket> {
        match &self.backend {
            Backend::Live(bucket) => Some(bucket),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(_) => None,
        }
    }
}
