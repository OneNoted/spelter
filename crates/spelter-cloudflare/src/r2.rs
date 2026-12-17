//! R2: a bucket the provider creates, and the capability to use one.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{r2, worker::{self, Request, Response}};
//!
//! declare! {
//!     pub Uploads: r2::Bucket = r2::Bucket::new("Uploads");
//! }
//!
//! #[derive(Bindings)]
//! pub struct Deps {
//!     uploads: r2::Objects<Uploads>,
//! }
//!
//! async fn store(deps: &Deps, request: Request) -> worker::Result<Response> {
//!     let key = request.path().trim_start_matches('/').to_owned();
//!     let body = request.bytes().await?;
//!     deps.uploads.put(&key, body.to_vec()).execute().await?;
//!     Ok(Response::ok("stored"))
//! }
//! ```

use std::marker::PhantomData;
use std::ops::Deref;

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
}

/// The storage class of new objects in a bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StorageClass {
    #[default]
    Standard,
    InfrequentAccess,
}

/// An R2 bucket.
#[spelter::resource("Cloudflare.R2.Bucket", attrs = BucketAttrs, provider = crate::Cloudflare)]
pub struct Bucket {
    /// The bucket's name: lowercase letters, digits and hyphens. Generated
    /// from the stack, stage and ID if omitted. Changing it replaces the
    /// bucket.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Where to place the bucket, such as `weur` or `enam`. Cloudflare
    /// chooses if omitted. Changing it replaces the bucket.
    #[prop(immutable)]
    pub location: Option<String>,
    /// The storage class new objects get. `Standard` if omitted.
    pub storage_class: Option<StorageClass>,
}

/// The capability to read, write, list and delete the objects of the
/// bucket `B`.
///
/// An R2 binding gives the Worker the whole bucket; Cloudflare has no
/// narrower binding. It dereferences to workers-rs's
/// [`Bucket`](::worker::Bucket).
pub struct Objects<B> {
    bucket: ::worker::Bucket,
    declared: PhantomData<fn() -> B>,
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
            bucket: env.bucket(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?,
            declared: PhantomData,
        })
    }
}

impl<B> Deref for Objects<B> {
    type Target = ::worker::Bucket;

    fn deref(&self) -> &Self::Target {
        &self.bucket
    }
}
