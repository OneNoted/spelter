//! Amazon S3: buckets, and the bindings that let a function use one.

use std::collections::BTreeMap;
use std::marker::PhantomData;

use aws_sdk_s3::operation::get_object::builders::GetObjectFluentBuilder;
use aws_sdk_s3::operation::put_object::builders::PutObjectFluentBuilder;
use aws_sdk_s3::primitives::ByteStream;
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

/// Define a capability on a bucket: a type that is both the permission and
/// the client.
macro_rules! bucket_capability {
    ($(#[$meta:meta])* $name:ident, may = $may:literal, actions = $actions:expr, list_bucket = $list:expr) => {
        $(#[$meta])*
        pub struct $name<B> {
            client: aws_sdk_s3::Client,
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
                    client: self.client.clone(),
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
                    client: aws_sdk_s3::Client::new(env.config()),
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
        Get {
            request: self.client.get_object().bucket(&self.bucket).key(key),
            bucket: &self.bucket,
            key: key.to_owned(),
        }
    }
}

/// A read of one object, from the bucket of the capability that made it.
/// Unlike the SDK's request, it cannot be pointed at another bucket.
#[must_use = "a read does nothing until it is sent"]
pub struct Get<'a> {
    request: GetObjectFluentBuilder,
    bucket: &'a str,
    key: String,
}

impl Get<'_> {
    /// Read only these bytes, as an HTTP range such as `bytes=0-99`.
    pub fn range(mut self, range: impl Into<String>) -> Self {
        self.request = self.request.range(range);
        self
    }

    /// Read only if the object's ETag is this one. Otherwise the read fails.
    pub fn if_match(mut self, etag: impl Into<String>) -> Self {
        self.request = self.request.if_match(etag);
        self
    }

    /// Read only if the object's ETag is not this one. Otherwise the read
    /// fails with S3's "not modified".
    pub fn if_none_match(mut self, etag: impl Into<String>) -> Self {
        self.request = self.request.if_none_match(etag);
        self
    }

    /// The bytes, or `None` if there is no such key.
    pub async fn send(self) -> Result<Option<Vec<u8>>> {
        let (bucket, key) = (self.bucket, self.key.as_str());
        match self.request.send().await {
            Ok(object) => collect(object.body, bucket, key).await.map(Some),
            Err(error) if is_missing(&error) => Ok(None),
            Err(error) => Err(describe(&error).context(format!("getting s3://{bucket}/{key}"))),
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
    /// Read the requested version. A missing version is an error.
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
        Get {
            request: self
                .client
                .get_object()
                .bucket(&self.bucket)
                .key(key)
                .version_id(version),
            bucket: &self.bucket,
            key: key.to_owned(),
        }
    }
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
        Put {
            request: self
                .client
                .put_object()
                .bucket(&self.bucket)
                .key(key)
                .body(ByteStream::from(body.into())),
            bucket: &self.bucket,
            key: key.to_owned(),
        }
    }
}

/// A write of one object, to the bucket of the capability that made it.
/// Unlike the SDK's request, it cannot be pointed at another bucket.
#[must_use = "a write does nothing until it is sent"]
pub struct Put<'a> {
    request: PutObjectFluentBuilder,
    bucket: &'a str,
    key: String,
}

impl Put<'_> {
    /// The object's `Content-Type`, such as `text/plain; charset=utf-8`.
    pub fn content_type(mut self, value: impl Into<String>) -> Self {
        self.request = self.request.content_type(value);
        self
    }

    /// The object's `Cache-Control`.
    pub fn cache_control(mut self, value: impl Into<String>) -> Self {
        self.request = self.request.cache_control(value);
        self
    }

    /// One piece of user metadata, stored as `x-amz-meta-{name}`.
    pub fn metadata(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.request = self.request.metadata(name, value);
        self
    }

    /// Store the object, replacing any object already there.
    pub async fn send(self) -> Result<()> {
        let (bucket, key) = (self.bucket, self.key);
        self.request
            .send()
            .await
            .map_err(|error| describe(&error).context(format!("putting s3://{bucket}/{key}")))?;
        Ok(())
    }
}

bucket_capability! {
    /// The capability to delete objects from the bucket `B`:
    /// `s3:DeleteObject` on its objects.
    DeleteObject, may = "delete from", actions = ["s3:DeleteObject"], list_bucket = false
}

impl<B> DeleteObject<B> {
    /// Delete the object under `key`. Deleting a missing key succeeds.
    pub async fn delete(&self, key: &str) -> Result<()> {
        self.client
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

bucket_capability! {
    /// The capability to list the keys of the bucket `B`: `s3:ListBucket`
    /// on the bucket.
    ListObjects, may = "list", actions = [] as [&str; 0], list_bucket = true
}

impl<B> ListObjects<B> {
    /// Every key that starts with `prefix`, in order. Pass `""` for all.
    pub async fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        let mut keys = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let page = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(prefix)
                .set_continuation_token(continuation.take())
                .send()
                .await
                .map_err(|error| {
                    describe(&error).context(format!("listing s3://{}/{prefix}", self.bucket))
                })?;
            keys.extend(
                page.contents()
                    .iter()
                    .filter_map(|object| object.key().map(str::to_string)),
            );
            match page.next_continuation_token() {
                Some(token) => continuation = Some(token.to_string()),
                None => return Ok(keys),
            }
        }
    }
}
