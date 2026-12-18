//! Amazon S3: buckets, and the bindings that let a function use one.

use std::collections::BTreeMap;
use std::marker::PhantomData;

#[cfg(all(feature = "testing", not(spelter_function)))]
mod memory;
#[cfg(all(feature = "testing", not(spelter_function)))]
pub use memory::Memory;

use aws_sdk_s3::operation::get_object::builders::GetObjectFluentBuilder;
use aws_sdk_s3::operation::put_object::builders::PutObjectFluentBuilder;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::EncodingType;
use spelter::prelude::*;
use spelter::{Error, Grant};

use crate::aws::{Aws, describe, is_missing};
use crate::iam::Statement;
use crate::lambda::{self, Function};

/// What a deployed bucket reports.
#[spelter::attrs]
pub struct BucketAttrs {
    /// The bucket's name.
    pub name: String,
    /// The bucket's ARN.
    pub arn: String,
    /// The region the bucket is in.
    pub region: String,
    /// User tags, excluding the ownership tags.
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    /// Whether versioning is enabled, when managed by this declaration.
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
    /// The bucket name. Generated from the stack, stage and ID if omitted,
    /// which keeps stages apart and lets a replacement exist beside the
    /// original. Changing it replaces the bucket.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Delete the bucket's objects when the bucket is deleted. Without it,
    /// deleting a bucket that still holds objects fails.
    pub force_destroy: bool,
    /// Enable or suspend object versioning. Omit to leave it unmanaged.
    pub versioning: Option<bool>,
    /// Tags to put on the bucket.
    pub tags: BTreeMap<String, String>,
}

#[cfg(not(spelter_function))]
mod deploy;

/// What every bucket capability asks for: `actions` on the bucket's
/// objects, `s3:ListBucket` on the bucket if `list_bucket`, and the
/// bucket's name passed to the running code.
fn grant<B>(
    cx: &Scope,
    capability: &str,
    may: &str,
    actions: &[&str],
    list_bucket: bool,
) -> Result<Grant<Function, String>>
where
    B: Declare<Resource = Bucket> + Default + 'static,
{
    let bucket = cx.resolve::<B>();
    let mut grant = Grant::new(capability, &bucket.name).may(may, &bucket);
    if !actions.is_empty() {
        grant = grant.allow(Statement::allow(
            actions.iter().copied(),
            [interpolate!("{}/*", bucket.arn)],
        ));
    }
    if list_bucket {
        grant = grant.allow(Statement::allow(["s3:ListBucket"], [&bucket.arn]));
    }
    Ok(grant)
}

/// Where a capability's objects are: S3, or with the `testing` feature a
/// bucket in memory.
#[derive(Clone)]
enum Backend {
    Live(aws_sdk_s3::Client),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Memory),
}

/// Define a capability on a bucket: a type that is both the permission and
/// the client.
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
            /// The name of the bucket.
            pub fn bucket(&self) -> &str {
                &self.bucket
            }

            /// The capability on a bucket in memory, for a native test.
            /// Every capability made from one bucket sees the same objects.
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
            /// The running code needs the bucket's name.
            type Wiring = String;

            fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
                grant::<B>(
                    cx,
                    concat!("AWS.S3.", stringify!($name)),
                    $may,
                    &$actions,
                    $list,
                )
            }

            async fn connect(bucket: String, env: &lambda::Env) -> Result<Self> {
                Ok($name {
                    backend: Backend::Live(aws_sdk_s3::Client::new(env.config())),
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
    /// The object's bytes, or `None` if there is no such key.
    pub async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.request(key).send().await
    }

    /// The object as UTF-8 text, or `None` if there is no such key.
    pub async fn get_string(&self, key: &str) -> Result<Option<String>> {
        match self.get(key).await? {
            Some(bytes) => Ok(Some(String::from_utf8(bytes).map_err(|_| {
                Error::msg(format!("s3://{}/{key} is not UTF-8 text", self.bucket))
            })?)),
            None => Ok(None),
        }
    }

    /// A read of `key` with the options `get` does not cover: a range or
    /// a condition. It reads from this capability's bucket and no other.
    /// Reading a version needs [`GetObjectVersion`].
    pub fn request(&self, key: &str) -> Get<'_> {
        Get::new(&self.backend, &self.bucket, key, None)
    }
}

/// A read of one object, from the bucket of the capability that made it.
/// Unlike the SDK's request, it cannot be pointed at another bucket.
#[must_use = "a read does nothing until it is sent"]
pub struct Get<'a> {
    request: GetRequest,
    bucket: &'a str,
    key: String,
}

enum GetRequest {
    Live(Box<GetObjectFluentBuilder>),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Memory, memory::Read),
}

impl<'a> Get<'a> {
    fn new(backend: &Backend, bucket: &'a str, key: &str, version: Option<&str>) -> Self {
        let request = match backend {
            Backend::Live(client) => GetRequest::Live(Box::new(
                client
                    .get_object()
                    .bucket(bucket)
                    .key(key)
                    .set_version_id(version.map(str::to_owned)),
            )),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(memory) => GetRequest::Memory(
                memory.clone(),
                memory::Read {
                    version: version.map(str::to_owned),
                    ..Default::default()
                },
            ),
        };
        Get {
            request,
            bucket,
            key: key.to_owned(),
        }
    }

    /// Read only these bytes, as an HTTP range such as `bytes=0-99`. A range
    /// S3 does not apply, such as two ranges or `bytes=5-2`, reads the
    /// whole object; one that starts past the end fails with S3's
    /// `InvalidRange`.
    pub fn range(mut self, range: impl Into<String>) -> Self {
        match &mut self.request {
            GetRequest::Live(request) => **request = (**request).clone().range(range),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            GetRequest::Memory(_, read) => read.range = Some(range.into()),
        }
        self
    }

    /// Read only if the object's ETag is this one, with or without its
    /// quotes. Otherwise the read fails with S3's `PreconditionFailed`.
    pub fn if_match(mut self, etag: impl Into<String>) -> Self {
        match &mut self.request {
            GetRequest::Live(request) => **request = (**request).clone().if_match(etag),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            GetRequest::Memory(_, read) => read.if_match = Some(etag.into()),
        }
        self
    }

    /// Read only if the object's ETag is none of these: one ETag, a list,
    /// or `*` for any. Otherwise the read fails with `NotModified`, S3's
    /// `304 Not Modified`.
    pub fn if_none_match(mut self, etag: impl Into<String>) -> Self {
        match &mut self.request {
            GetRequest::Live(request) => **request = (**request).clone().if_none_match(etag),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            GetRequest::Memory(_, read) => read.if_none_match = Some(etag.into()),
        }
        self
    }

    /// The bytes, or `None` if there is no such key, or no such version of
    /// it (S3's `NoSuchKey` and `NoSuchVersion`). A version that is a
    /// delete marker is S3's `MethodNotAllowed` error, and a version ID S3
    /// could not have given is its `InvalidArgument`.
    pub async fn send(self) -> Result<Option<Vec<u8>>> {
        let (bucket, key) = (self.bucket, self.key.as_str());
        check_key(key).map_err(|error| error.context(format!("getting s3://{bucket}/{key}")))?;
        match self.request {
            GetRequest::Live(request) => match request.send().await {
                Ok(object) => collect(object.body, bucket, key).await.map(Some),
                Err(error) if is_missing(&error) => Ok(None),
                Err(error)
                    if error
                        .raw_response()
                        .is_some_and(|response| response.status().as_u16() == 304) =>
                {
                    Err(not_modified().context(format!("getting s3://{bucket}/{key}")))
                }
                Err(error) => Err(describe(&error).context(format!("getting s3://{bucket}/{key}"))),
            },
            #[cfg(all(feature = "testing", not(spelter_function)))]
            GetRequest::Memory(memory, read) => memory
                .read(key, &read)
                .map_err(|error| error.context(format!("getting s3://{bucket}/{key}"))),
        }
    }
}

bucket_capability! {
    /// Read specific versions of objects in `B`. Grants only
    /// `s3:GetObjectVersion` on the bucket's objects. The caller must
    /// supply the version ID, for example from a prior upload.
    GetObjectVersion, may = "read versions of", actions = ["s3:GetObjectVersion"], list_bucket = false
}

impl<B> GetObjectVersion<B> {
    /// Read the requested version. A version S3 does not have, whose
    /// request answers `None`, is an error here.
    pub async fn get(&self, key: &str, version: &str) -> Result<Vec<u8>> {
        self.request(key, version).send().await?.ok_or_else(|| {
            Error::msg(format!(
                "s3://{}/{key} has no version {version}",
                self.bucket
            ))
        })
    }

    /// A read of one version of `key`, with the options `get` does not
    /// cover. It reads from this capability's bucket and no other.
    pub fn request(&self, key: &str, version: &str) -> Get<'_> {
        Get::new(&self.backend, &self.bucket, key, Some(version))
    }
}

/// Refuse a key S3 cannot be asked about: an empty one. The SDK refuses
/// it too, before sending, with a message about its own request builder;
/// S3's keys are 1 to 1,024 bytes
/// (<https://docs.aws.amazon.com/AmazonS3/latest/API/API_PutObject.html>).
fn check_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(Error::invalid("an S3 key cannot be empty"));
    }
    Ok(())
}

/// What a read whose `If-None-Match` matched the object is told. S3
/// answers `304 Not Modified` with no code of its own.
fn not_modified() -> Error {
    Error::msg("NotModified: The object's ETag matches If-None-Match")
}

async fn collect(body: ByteStream, bucket: &str, key: &str) -> Result<Vec<u8>> {
    let bytes = body
        .collect()
        .await
        .map_err(|error| Error::msg(format!("reading s3://{bucket}/{key}: {error}")))?;
    Ok(bytes.to_vec())
}

bucket_capability! {
    /// The capability to write objects to the bucket `B`: `s3:PutObject`
    /// on its objects.
    PutObject, may = "write to", actions = ["s3:PutObject"], list_bucket = false
}

impl<B> PutObject<B> {
    /// Store `body` under `key`, replacing any object already there.
    pub async fn put(&self, key: &str, body: impl Into<Vec<u8>>) -> Result<()> {
        self.request(key, body).send().await
    }

    /// A write of `body` under `key` with the options `put` does not
    /// cover: content type, caching, metadata. It writes to this
    /// capability's bucket and no other.
    pub fn request(&self, key: &str, body: impl Into<Vec<u8>>) -> Put<'_> {
        let body = body.into();
        let request = match &self.backend {
            Backend::Live(client) => PutRequest::Live(Box::new(
                client
                    .put_object()
                    .bucket(&self.bucket)
                    .key(key)
                    .body(ByteStream::from(body)),
            )),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(memory) => PutRequest::Memory(memory.clone(), body),
        };
        Put {
            request,
            bucket: &self.bucket,
            key: key.to_owned(),
        }
    }
}

/// A write of one object, to the bucket of the capability that made it.
/// Unlike the SDK's request, it cannot be pointed at another bucket.
#[must_use = "a write does nothing until it is sent"]
pub struct Put<'a> {
    request: PutRequest,
    bucket: &'a str,
    key: String,
}

enum PutRequest {
    Live(Box<PutObjectFluentBuilder>),
    /// A bucket in memory keeps the bytes; the headers have nowhere to go.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Memory, Vec<u8>),
}

impl Put<'_> {
    fn with(
        mut self,
        change: impl FnOnce(PutObjectFluentBuilder) -> PutObjectFluentBuilder,
    ) -> Self {
        self.request = match self.request {
            PutRequest::Live(request) => PutRequest::Live(Box::new(change(*request))),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            memory => memory,
        };
        self
    }

    /// The object's `Content-Type`, such as `text/plain; charset=utf-8`.
    pub fn content_type(self, value: impl Into<String>) -> Self {
        self.with(|request| request.content_type(value))
    }

    /// The object's `Cache-Control`.
    pub fn cache_control(self, value: impl Into<String>) -> Self {
        self.with(|request| request.cache_control(value))
    }

    /// One piece of user metadata, stored as `x-amz-meta-{name}`.
    pub fn metadata(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.with(|request| request.metadata(name, value))
    }

    /// Store the object, replacing any object already there.
    pub async fn send(self) -> Result<()> {
        let (bucket, key) = (self.bucket, self.key);
        check_key(&key).map_err(|error| error.context(format!("putting s3://{bucket}/{key}")))?;
        match self.request {
            PutRequest::Live(request) => {
                request.send().await.map_err(|error| {
                    describe(&error).context(format!("putting s3://{bucket}/{key}"))
                })?;
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            PutRequest::Memory(memory, body) => {
                memory
                    .put(&key, body)
                    .map_err(|error| error.context(format!("putting s3://{bucket}/{key}")))?;
            }
        }
        Ok(())
    }
}

bucket_capability! {
    /// The capability to delete objects from the bucket `B`:
    /// `s3:DeleteObject` on its objects.
    DeleteObject, may = "delete from", actions = ["s3:DeleteObject"], list_bucket = false
}

impl<B> DeleteObject<B> {
    /// Delete the object under `key`. Deleting a missing key succeeds. In a
    /// bucket with versioning, a delete marker becomes the key's current
    /// version, whether or not it had an object.
    pub async fn delete(&self, key: &str) -> Result<()> {
        check_key(key)
            .map_err(|error| error.context(format!("deleting s3://{}/{key}", self.bucket)))?;
        let client = match &self.backend {
            Backend::Live(client) => client,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(memory) => {
                memory.delete(key);
                return Ok(());
            }
        };
        client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|error| {
                describe(&error).context(format!("deleting s3://{}/{key}", self.bucket))
            })?;
        Ok(())
    }
}

/// A key as a listing asked for with `encoding-type=url` gives it.
///
/// XML 1.0 cannot carry most control characters, so a listing that holds a
/// key such as `a\u{1}b` cannot be parsed unless S3 encodes its keys, as
/// <https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-keys.html>
/// advises. S3 encodes them as a form does: a space is `+`, and `+` itself
/// is `%2B`.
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
    /// Every key that starts with `prefix`, in order. Pass `""` for all.
    pub async fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        let client = match &self.backend {
            Backend::Live(client) => client,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(memory) => return Ok(memory.keys(prefix)),
        };
        let mut keys = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let page = client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(prefix)
                .encoding_type(EncodingType::Url)
                .set_continuation_token(continuation.take())
                .send()
                .await
                .map_err(|error| {
                    describe(&error).context(format!("listing s3://{}/{prefix}", self.bucket))
                })?;
            for object in page.contents() {
                keys.push(listed_key(object.key())?);
            }
            match page.next_continuation_token() {
                Some(token) => continuation = Some(token.to_string()),
                None => return Ok(keys),
            }
        }
    }
}
