//! Amazon S3 buckets and the bindings that let a function use one.

use std::collections::{BTreeMap, HashMap};
use std::marker::PhantomData;

#[cfg(all(feature = "testing", not(spelter_function)))]
mod memory;
#[cfg(all(feature = "testing", not(spelter_function)))]
pub use memory::Memory;

use spelter::prelude::*;
use spelter::{Error, Grant};

use crate::Aws;
use crate::iam::{Needs, Reaches};
use crate::lambda::{self, Function};
#[cfg(feature = "cloudflare")]
use spelter_cloudflare::worker::{Env, Worker};

#[spelter::attrs]
pub struct BucketAttrs {
    pub name: String,
    pub arn: String,
    pub region: String,
    /// Excluding the ownership tags.
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    /// When this declaration manages it.
    #[serde(default)]
    pub versioning: Option<bool>,
}

/// An S3 bucket.
///
/// ```
/// use spelter_aws::s3;
///
/// spelter::declare! {
///     pub Photos: s3::Bucket = s3::Bucket::new("Photos");
/// }
/// ```
#[spelter::resource("AWS.S3.Bucket", attrs = BucketAttrs, provider = Aws)]
pub struct Bucket {
    /// Generated from the stack, stage and ID if omitted, so stages stay apart
    /// and a replacement can exist beside the original. Changing it replaces
    /// the bucket.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Delete the bucket's objects with it. Without it, deleting a bucket that
    /// holds objects fails.
    pub force_destroy: bool,
    /// Omit to leave it unmanaged.
    pub versioning: Option<bool>,
    pub tags: BTreeMap<String, String>,
}

#[cfg(not(spelter_function))]
mod deploy;
#[cfg(not(target_arch = "wasm32"))]
mod live;
#[cfg(feature = "cloudflare")]
mod signed;

fn grant<H, B>(
    cx: &Scope,
    capability: &str,
    may: &str,
    actions: &[&str],
    list_bucket: bool,
) -> Result<Grant<H, String>>
where
    H: Reaches,
    B: Declare<Resource = Bucket> + Default + 'static,
{
    let bucket = cx.resolve::<B>();
    let mut needs = Vec::new();
    if !actions.is_empty() {
        let objects = interpolate!("{}/*", bucket.arn);
        needs.push(Needs::new(actions.iter().copied(), [objects]));
    }
    if list_bucket {
        needs.push(Needs::new(["s3:ListBucket"], [&bucket.arn]));
    }
    let grant = H::wired::<B>(capability, "BUCKET", &bucket.name).may(may, &bucket);
    H::reach::<B, _>(cx, capability, &needs, grant)
}

#[derive(Clone)]
enum Backend {
    #[cfg(not(target_arch = "wasm32"))]
    Live(aws_sdk_s3::Client),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Memory),
    #[cfg(feature = "cloudflare")]
    Signed(crate::worker::Client),
}

impl Backend {
    #[cfg(not(target_arch = "wasm32"))]
    fn connect(env: &lambda::Env) -> Result<Self> {
        Ok(Backend::Live(aws_sdk_s3::Client::new(env.config())))
    }

    #[cfg(target_arch = "wasm32")]
    fn connect(_: &lambda::Env) -> Result<Self> {
        Err(lambda::elsewhere())
    }

    async fn read(&self, bucket: &str, key: &str, read: Read) -> Result<Option<Vec<u8>>> {
        match *self {
            #[cfg(not(target_arch = "wasm32"))]
            Backend::Live(ref client) => live::read(client, bucket, key, read).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(ref memory) => memory.read(key, &read),
            #[cfg(feature = "cloudflare")]
            Backend::Signed(ref client) => signed::read(client, bucket, key, read).await,
        }
    }

    async fn put(&self, bucket: &str, key: &str, write: Write) -> Result<()> {
        match *self {
            #[cfg(not(target_arch = "wasm32"))]
            Backend::Live(ref client) => live::put(client, bucket, key, write).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(ref memory) => memory.put(key, write.body).map(drop),
            #[cfg(feature = "cloudflare")]
            Backend::Signed(ref client) => signed::put(client, bucket, key, write).await,
        }
    }

    async fn delete(&self, bucket: &str, key: &str) -> Result<()> {
        match *self {
            #[cfg(not(target_arch = "wasm32"))]
            Backend::Live(ref client) => live::delete(client, bucket, key).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(ref memory) => {
                memory.delete(key);
                Ok(())
            }
            #[cfg(feature = "cloudflare")]
            Backend::Signed(ref client) => signed::delete(client, bucket, key).await,
        }
    }

    async fn keys(&self, bucket: &str, prefix: &str) -> Result<Vec<String>> {
        match *self {
            #[cfg(not(target_arch = "wasm32"))]
            Backend::Live(ref client) => live::keys(client, bucket, prefix).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(ref memory) => Ok(memory.keys(prefix)),
            #[cfg(feature = "cloudflare")]
            Backend::Signed(ref client) => signed::keys(client, bucket, prefix).await,
        }
    }
}

#[derive(Default)]
struct Read {
    version: Option<String>,
    range: Option<String>,
    if_match: Option<String>,
    if_none_match: Option<String>,
}

#[derive(Default)]
struct Write {
    body: Vec<u8>,
    content_type: Option<String>,
    cache_control: Option<String>,
    metadata: HashMap<String, String>,
}

macro_rules! bucket_capability {
    ($(#[$meta:meta])* $name:ident, may = $may:literal, actions = $actions:expr, list_bucket = $list:expr) => {
        $(#[$meta])*
        ///
        /// With the `testing` feature, `memory(&bucket)` gives one on a
        /// [`Memory`] bucket, so a handler can be called in a native test.
        pub struct $name<B> {
            backend: Backend,
            bucket: String,
            declared: PhantomData<fn() -> B>,
        }

        #[cfg(not(spelter_function))]
        impl<B: Declare<Resource = Bucket> + Default + 'static> crate::DeploymentClient for $name<B> {
            type Target = Bucket;
            fn wiring(attrs: BucketAttrs) -> String {
                attrs.name
            }
        }

        impl<B> Clone for $name<B> {
            fn clone(&self) -> Self {
                $name {
                    backend: self.backend.clone(),
                    bucket: self.bucket.clone(),
                    declared: PhantomData,
                }
            }
        }

        impl<B> $name<B> {
            pub fn bucket(&self) -> &str {
                &self.bucket
            }

            /// For a native test. Every capability made from one bucket sees
            /// the same objects.
            #[cfg(all(feature = "testing", not(spelter_function)))]
            pub fn memory(bucket: &Memory) -> Self {
                $name {
                    backend: Backend::Memory(bucket.clone()),
                    bucket: "memory".to_owned(),
                    declared: PhantomData,
                }
            }
        }

        impl<B> Bindings<Function> for $name<B>
        where
            B: Declare<Resource = Bucket> + Default + 'static,
        {
            type Wiring = String;

            fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
                grant::<_, B>(
                    cx,
                    concat!("AWS.S3.", stringify!($name)),
                    $may,
                    &$actions,
                    $list,
                )
            }

            async fn connect(bucket: String, env: &lambda::Env) -> Result<Self> {
                Ok($name {
                    backend: Backend::connect(env)?,
                    bucket,
                    declared: PhantomData,
                })
            }
        }

        #[cfg(feature = "cloudflare")]
        impl<B> Bindings<Worker> for $name<B>
        where
            B: Declare<Resource = Bucket> + Default + 'static,
        {
            type Wiring = String;

            fn grant(cx: &Scope) -> Result<Grant<Worker, String>> {
                grant::<_, B>(
                    cx,
                    concat!("AWS.S3.", stringify!($name)),
                    $may,
                    &$actions,
                    $list,
                )
            }

            async fn connect(wired: String, env: &Env) -> Result<Self> {
                let (client, bucket) = crate::worker::Client::connect(env, &wired)?;
                Ok($name {
                    backend: Backend::Signed(client),
                    bucket,
                    declared: PhantomData,
                })
            }
        }
    };
}

bucket_capability! {
    /// The capability to read objects from the bucket `B`.
    ///
    /// Grants `s3:GetObject` on current objects and `s3:ListBucket` on
    /// the bucket so a missing key can be distinguished from an access
    /// denial. Bind [`GetObjectVersion`] for reads by version ID.
    ///
    /// ```no_run
    /// use spelter::prelude::*;
    /// use spelter_aws::s3;
    ///
    /// declare! { pub Photos: s3::Bucket = s3::Bucket::new("Photos"); }
    ///
    /// #[derive(Bindings)]
    /// struct ApiDeps {
    ///     photos: s3::GetObject<Photos>,
    /// }
    ///
    /// async fn thumbnail(deps: &ApiDeps) -> Result<Option<Vec<u8>>> {
    ///     deps.photos.get("cat.jpg").await
    /// }
    /// ```
    GetObject, may = "read", actions = ["s3:GetObject"], list_bucket = true
}

impl<B> GetObject<B> {
    /// `None` if there is no such key.
    pub async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.request(key).send().await
    }

    /// As UTF-8 text. `None` if there is no such key.
    pub async fn get_string(&self, key: &str) -> Result<Option<String>> {
        match self.get(key).await? {
            Some(bytes) => Ok(Some(String::from_utf8(bytes).map_err(|_| {
                Error::msg(format!("s3://{}/{key} is not UTF-8 text", self.bucket))
            })?)),
            None => Ok(None),
        }
    }

    /// A read of `key` with a range or a condition, from this capability's
    /// bucket only. Reading a version needs [`GetObjectVersion`].
    pub fn request(&self, key: &str) -> Get<'_> {
        Get::new(&self.backend, &self.bucket, key, None)
    }
}

/// A read of one object from the capability's bucket. It cannot be pointed at
/// another bucket.
#[must_use = "a read does nothing until it is sent"]
pub struct Get<'a> {
    backend: &'a Backend,
    bucket: &'a str,
    key: String,
    read: Read,
}

impl<'a> Get<'a> {
    fn new(backend: &'a Backend, bucket: &'a str, key: &str, version: Option<&str>) -> Self {
        Get {
            backend,
            bucket,
            key: key.to_owned(),
            read: Read {
                version: version.map(str::to_owned),
                ..Read::default()
            },
        }
    }

    /// An HTTP range such as `bytes=0-99`. A range S3 does not apply, such as
    /// two ranges or `bytes=5-2`, reads the whole object. One starting past the
    /// end fails with `InvalidRange`.
    pub fn range(mut self, range: impl Into<String>) -> Self {
        self.read.range = Some(range.into());
        self
    }

    /// Read only if the object's ETag is this one, quoted or not. Otherwise the
    /// read fails with `PreconditionFailed`.
    pub fn if_match(mut self, etag: impl Into<String>) -> Self {
        self.read.if_match = Some(etag.into());
        self
    }

    /// Read only if the object's ETag is none of these: one ETag, a list, or
    /// `*`. Otherwise the read fails with `NotModified`.
    pub fn if_none_match(mut self, etag: impl Into<String>) -> Self {
        self.read.if_none_match = Some(etag.into());
        self
    }

    /// `None` if there is no such key or version. A delete marker fails with
    /// `MethodNotAllowed`, and a version ID S3 could not have given with
    /// `InvalidArgument`.
    pub async fn send(self) -> Result<Option<Vec<u8>>> {
        let (bucket, key) = (self.bucket, self.key.as_str());
        let read = async {
            check_key(key)?;
            self.backend.read(bucket, key, self.read).await
        };
        read.await
            .map_err(|error| error.context(format!("getting s3://{bucket}/{key}")))
    }
}

bucket_capability! {
    /// Read specific versions of objects in `B`, given the version ID. Grants
    /// only `s3:GetObjectVersion` on its objects.
    GetObjectVersion, may = "read versions of", actions = ["s3:GetObjectVersion"], list_bucket = false
}

impl<B> GetObjectVersion<B> {
    /// A missing version is an error here.
    pub async fn get(&self, key: &str, version: &str) -> Result<Vec<u8>> {
        self.request(key, version).send().await?.ok_or_else(|| {
            Error::msg(format!(
                "s3://{}/{key} has no version {version}",
                self.bucket
            ))
        })
    }

    /// A read of one version of `key` with more options, from this capability's
    /// bucket only.
    pub fn request(&self, key: &str, version: &str) -> Get<'_> {
        Get::new(&self.backend, &self.bucket, key, Some(version))
    }
}

/// The SDK refuses an empty key before sending, with a message about its
/// own request builder; S3's keys are 1 to 1,024 bytes
/// (<https://docs.aws.amazon.com/AmazonS3/latest/API/API_PutObject.html>).
fn check_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(Error::invalid("an S3 key cannot be empty"));
    }
    Ok(())
}

bucket_capability! {
    /// The capability to write objects to the bucket `B`: `s3:PutObject`
    /// on its objects.
    PutObject, may = "write to", actions = ["s3:PutObject"], list_bucket = false
}

impl<B> PutObject<B> {
    /// Replaces any object already there.
    pub async fn put(&self, key: &str, body: impl Into<Vec<u8>>) -> Result<()> {
        self.request(key, body).send().await
    }

    /// A write with content type, caching or metadata, to this capability's
    /// bucket only.
    pub fn request(&self, key: &str, body: impl Into<Vec<u8>>) -> Put<'_> {
        Put {
            backend: &self.backend,
            bucket: &self.bucket,
            key: key.to_owned(),
            write: Write {
                body: body.into(),
                ..Write::default()
            },
        }
    }
}

/// A write of one object to the capability's bucket. It cannot be pointed at
/// another bucket.
#[must_use = "a write does nothing until it is sent"]
pub struct Put<'a> {
    backend: &'a Backend,
    bucket: &'a str,
    key: String,
    write: Write,
}

impl Put<'_> {
    /// Such as `text/plain; charset=utf-8`.
    pub fn content_type(mut self, value: impl Into<String>) -> Self {
        self.write.content_type = Some(value.into());
        self
    }

    pub fn cache_control(mut self, value: impl Into<String>) -> Self {
        self.write.cache_control = Some(value.into());
        self
    }

    /// Stored as `x-amz-meta-{name}`.
    pub fn metadata(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.write.metadata.insert(name.into(), value.into());
        self
    }

    /// Replaces any object already there.
    pub async fn send(self) -> Result<()> {
        let (bucket, key) = (self.bucket, self.key.as_str());
        let put = async {
            check_key(key)?;
            self.backend.put(bucket, key, self.write).await
        };
        put.await
            .map_err(|error| error.context(format!("putting s3://{bucket}/{key}")))
    }
}

bucket_capability! {
    /// The capability to delete objects from the bucket `B`:
    /// `s3:DeleteObject` on its objects.
    DeleteObject, may = "delete from", actions = ["s3:DeleteObject"], list_bucket = false
}

impl<B> DeleteObject<B> {
    /// Deleting a missing key succeeds. With versioning, a delete marker
    /// becomes the key's current version.
    pub async fn delete(&self, key: &str) -> Result<()> {
        let bucket = self.bucket.as_str();
        let delete = async {
            check_key(key)?;
            self.backend.delete(bucket, key).await
        };
        delete
            .await
            .map_err(|error| error.context(format!("deleting s3://{bucket}/{key}")))
    }
}

/// XML 1.0 cannot carry most control characters, so a listing that holds a
/// key such as `a\u{1}b` cannot be parsed unless S3 encodes its keys, as
/// <https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-keys.html>
/// advises. S3 encodes them as a form does: a space is `+`, and `+` itself
/// is `%2B`.
#[cfg(any(feature = "cloudflare", not(target_arch = "wasm32")))]
pub(crate) fn listed_key(key: Option<&str>) -> Result<String> {
    let key = key.ok_or_else(|| Error::invalid("S3 omitted an object key"))?;
    percent_encoding::percent_decode_str(&key.replace('+', " "))
        .decode_utf8()
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| Error::invalid(format!("S3 listed a key that is not UTF-8: {key}")))
}

bucket_capability! {
    /// The capability to list the keys of the bucket `B`: `s3:ListBucket`
    /// on the bucket.
    ListObjects, may = "list", actions = [] as [&str; 0], list_bucket = true
}

impl<B> ListObjects<B> {
    /// In order. Pass `""` for all.
    pub async fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        let bucket = self.bucket.as_str();
        let keys = self.backend.keys(bucket, prefix).await;
        keys.map_err(|error| error.context(format!("listing s3://{bucket}/{prefix}")))
    }
}
