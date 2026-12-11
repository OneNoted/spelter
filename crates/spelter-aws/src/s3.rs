//! Amazon S3: buckets, and the bindings that let a function use one.

use std::collections::BTreeMap;
use std::marker::PhantomData;

use aws_sdk_s3::operation::get_object::builders::GetObjectFluentBuilder;
use aws_sdk_s3::operation::put_object::builders::PutObjectFluentBuilder;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{
    BucketLocationConstraint, CreateBucketConfiguration, Delete as DeleteObjects, ObjectIdentifier,
    Tag, Tagging,
};
use spelter::prelude::*;
use spelter::{
    Attach, Connect, Context, Delete, Error, Found, Has, NameOptions, Provider, Read, Reconcile,
    binding_key,
};

use crate::aws::{Aws, code, describe, is_missing};
use crate::iam::Statement;
use crate::lambda::{FunctionBinding, FunctionResource};

/// What a deployed bucket reports.
#[spelter::attrs]
pub struct BucketAttrs {
    /// The bucket's name.
    pub name: String,
    /// The bucket's ARN.
    pub arn: String,
    /// The region the bucket is in.
    pub region: String,
}

/// An S3 bucket.
///
/// ```ignore
/// spelter::declare! {
///     /// Where photos are stored.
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
    /// Tags to put on the bucket.
    pub tags: BTreeMap<String, Input<String>>,
}

const STACK_TAG: &str = "spelter:stack";
const STAGE_TAG: &str = "spelter:stage";
const ID_TAG: &str = "spelter:id";

fn bucket_name(explicit: Option<&String>, cx: &Context<'_>) -> String {
    explicit.cloned().unwrap_or_else(|| {
        cx.physical_name_with(&NameOptions::default().lowercase().max_length(63))
    })
}

async fn client(aws: &Aws) -> aws_sdk_s3::Client {
    aws_sdk_s3::Client::new(aws.config().await)
}

async fn exists(aws: &Aws, name: &str) -> Result<bool> {
    match client(aws).await.head_bucket().bucket(name).send().await {
        Ok(_) => Ok(true),
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(describe(&error).context(format!("looking up bucket {name}"))),
    }
}

async fn tags(aws: &Aws, name: &str) -> Result<BTreeMap<String, String>> {
    match client(aws)
        .await
        .get_bucket_tagging()
        .bucket(name)
        .send()
        .await
    {
        Ok(tagging) => Ok(tagging
            .tag_set()
            .iter()
            .map(|tag| (tag.key().to_string(), tag.value().to_string()))
            .collect()),
        Err(error) if is_missing(&error) => Ok(BTreeMap::new()),
        Err(error) => Err(describe(&error).context(format!("reading the tags of bucket {name}"))),
    }
}

async fn empty(aws: &Aws, name: &str) -> Result<()> {
    let client = client(aws).await;
    let mut continuation: Option<String> = None;
    loop {
        let page = match client
            .list_objects_v2()
            .bucket(name)
            .set_continuation_token(continuation.take())
            .send()
            .await
        {
            Ok(page) => page,
            Err(error) if is_missing(&error) => return Ok(()),
            Err(error) => return Err(describe(&error).context(format!("listing bucket {name}"))),
        };
        let mut objects = Vec::new();
        for object in page.contents() {
            if let Some(key) = object.key() {
                objects.push(ObjectIdentifier::builder().key(key).build()?);
            }
        }
        if !objects.is_empty() {
            client
                .delete_objects()
                .bucket(name)
                .delete(
                    DeleteObjects::builder()
                        .set_objects(Some(objects))
                        .build()?,
                )
                .send()
                .await
                .map_err(|error| describe(&error).context(format!("emptying bucket {name}")))?;
        }
        match page.next_continuation_token() {
            Some(token) => continuation = Some(token.to_string()),
            None => return Ok(()),
        }
    }
}

impl Provider<Bucket> for Aws {
    async fn reconcile(&self, request: Reconcile<'_, Bucket>) -> Result<BucketAttrs> {
        let identity = self.identity().await?;
        let client = client(self).await;
        let name = bucket_name(request.news.name.as_ref(), &request.cx);

        // Observe, then ensure the bucket exists.
        if !exists(self, &name).await? {
            let mut create = client.create_bucket().bucket(&name);
            // us-east-1 is the default and must not be named.
            if identity.region != "us-east-1" {
                create = create.create_bucket_configuration(
                    CreateBucketConfiguration::builder()
                        .location_constraint(BucketLocationConstraint::from(
                            identity.region.as_str(),
                        ))
                        .build(),
                );
            }
            if let Err(error) = create.send().await {
                let ours = matches!(code(&error), Some("BucketAlreadyOwnedByYou"));
                if !ours {
                    return Err(describe(&error).context(format!("creating bucket {name}")));
                }
            }
        }

        // Sync the tags. The spelter tags record which stack owns the
        // bucket, so a later deploy with empty state recognizes it.
        let mut desired: BTreeMap<String, String> = request
            .news
            .tags
            .iter()
            .map(|(key, value)| (key.clone(), (**value).clone()))
            .collect();
        desired.insert(STACK_TAG.to_string(), request.cx.stack.to_string());
        desired.insert(STAGE_TAG.to_string(), request.cx.stage.to_string());
        desired.insert(ID_TAG.to_string(), request.cx.fqn.to_string());
        if tags(self, &name).await? != desired {
            let mut tag_set = Vec::with_capacity(desired.len());
            for (key, value) in &desired {
                tag_set.push(Tag::builder().key(key).value(value).build()?);
            }
            client
                .put_bucket_tagging()
                .bucket(&name)
                .tagging(Tagging::builder().set_tag_set(Some(tag_set)).build()?)
                .send()
                .await
                .map_err(|error| describe(&error).context(format!("tagging bucket {name}")))?;
        }

        Ok(BucketAttrs {
            arn: format!("arn:{}:s3:::{name}", identity.partition),
            region: identity.region.clone(),
            name,
        })
    }

    async fn delete(&self, request: Delete<'_, Bucket>) -> Result<()> {
        let name = &request.output.name;
        if request.olds.is_some_and(|olds| olds.force_destroy) {
            empty(self, name).await?;
        }
        match client(self).await.delete_bucket().bucket(name).send().await {
            Ok(_) => Ok(()),
            Err(error) if is_missing(&error) => Ok(()),
            Err(error) if code(&error) == Some("BucketNotEmpty") => Err(Error::msg(format!(
                "bucket {name} still holds objects; empty it, or declare it with .force_destroy(true) and deploy before removing it"
            ))),
            Err(error) => Err(describe(&error).context(format!("deleting bucket {name}"))),
        }
    }

    async fn read(&self, request: Read<'_, Bucket>) -> Result<Option<Found<BucketAttrs>>> {
        let name = bucket_name(request.news.name.as_ref(), &request.cx);
        if !exists(self, &name).await? {
            return Ok(None);
        }
        let identity = self.identity().await?;
        let tags = tags(self, &name).await?;
        let ours = tags.get(STACK_TAG).map(String::as_str) == Some(request.cx.stack)
            && tags.get(STAGE_TAG).map(String::as_str) == Some(request.cx.stage)
            && tags.get(ID_TAG).map(String::as_str) == Some(request.cx.fqn);
        let attrs = BucketAttrs {
            arn: format!("arn:{}:s3:::{name}", identity.partition),
            region: identity.region.clone(),
            name,
        };
        Ok(Some(if ours {
            Found::Owned(attrs)
        } else {
            Found::Unowned(attrs)
        }))
    }
}

fn variable(bucket_id: &str) -> String {
    format!("{}_BUCKET_NAME", binding_key(bucket_id))
}

/// Declare the bucket `B` stands for, grant `actions` on its objects to
/// the function being planned, and pass the function the bucket's name.
fn attach<B, P>(
    cx: &Attach<'_, FunctionResource, P>,
    actions: &[&str],
    list_bucket: bool,
) -> Result<()>
where
    B: Declare<Resource = Bucket>,
    P: Has<Aws>,
{
    let bucket = cx.declare::<B>();
    let mut statements = Vec::new();
    if !actions.is_empty() {
        statements.push(Statement::allow(
            actions.iter().copied(),
            [interpolate!("{}/*", bucket.arn)],
        ));
    }
    if list_bucket {
        statements.push(Statement::allow(["s3:ListBucket"], [bucket.arn.clone()]));
    }
    cx.attach(FunctionBinding {
        env: BTreeMap::from([(variable(bucket.fqn()), Input::from(&bucket.name))]),
        statements,
        ..FunctionBinding::default()
    });
    Ok(())
}

/// Inside the function: the S3 client and the name of the bucket `B`
/// stands for, as the deploy passed it.
fn connect<B: Declare<Resource = Bucket>>(
    cx: &Connect<'_, FunctionResource>,
) -> Result<(aws_sdk_s3::Client, String)> {
    let name = cx.env().var(&variable(&cx.id_of::<B>()))?;
    Ok((aws_sdk_s3::Client::new(cx.env().config()), name))
}

/// Define a capability on a bucket: a type that is both the permission and
/// the client.
macro_rules! bucket_capability {
    ($(#[$meta:meta])* $name:ident, actions = $actions:expr, list_bucket = $list:expr) => {
        $(#[$meta])*
        pub struct $name<B> {
            client: aws_sdk_s3::Client,
            bucket: String,
            declared: PhantomData<fn() -> B>,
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

        impl<B, P> Bindings<FunctionResource, P> for $name<B>
        where
            B: Declare<Resource = Bucket>,
            P: Has<Aws>,
        {
            fn attach(cx: &Attach<'_, FunctionResource, P>) -> Result<()> {
                attach::<B, P>(cx, &$actions, $list)
            }

            async fn connect(cx: &Connect<'_, FunctionResource>) -> Result<Self> {
                let (client, bucket) = connect::<B>(cx)?;
                Ok($name {
                    client,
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
    /// A function given one may call `s3:GetObject` on that bucket's
    /// objects, and `s3:ListBucket` on the bucket so that a missing key is
    /// reported as missing rather than as access denied.
    ///
    /// ```ignore
    /// #[derive(Bindings)]
    /// struct Api {
    ///     photos: s3::GetObject<Photos>,
    /// }
    ///
    /// // in the handler:
    /// let bytes = api.photos.get("cat.jpg").await?;
    /// ```
    GetObject, actions = ["s3:GetObject", "s3:GetObjectVersion"], list_bucket = true
}

impl<B> GetObject<B> {
    /// The object's bytes, or `None` if there is no such key.
    pub async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match self.request(key).send().await {
            Ok(object) => {
                let bytes = object.body.collect().await.map_err(|error| {
                    Error::msg(format!("reading s3://{}/{key}: {error}", self.bucket))
                })?;
                Ok(Some(bytes.to_vec()))
            }
            Err(error) if is_missing(&error) => Ok(None),
            Err(error) => {
                Err(describe(&error).context(format!("getting s3://{}/{key}", self.bucket)))
            }
        }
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

    /// A `GetObject` request for `key` with the bucket filled in, for the
    /// options `get` does not cover (ranges, versions, conditions).
    pub fn request(&self, key: &str) -> GetObjectFluentBuilder {
        self.client.get_object().bucket(&self.bucket).key(key)
    }
}

bucket_capability! {
    /// The capability to write objects to the bucket `B`: `s3:PutObject`
    /// on its objects.
    PutObject, actions = ["s3:PutObject"], list_bucket = false
}

impl<B> PutObject<B> {
    /// Store `body` under `key`, replacing any object already there.
    pub async fn put(&self, key: &str, body: impl Into<Vec<u8>>) -> Result<()> {
        self.request(key)
            .body(ByteStream::from(body.into()))
            .send()
            .await
            .map_err(|error| {
                describe(&error).context(format!("putting s3://{}/{key}", self.bucket))
            })?;
        Ok(())
    }

    /// A `PutObject` request for `key` with the bucket filled in, for the
    /// options `put` does not cover (content type, metadata, storage class).
    pub fn request(&self, key: &str) -> PutObjectFluentBuilder {
        self.client.put_object().bucket(&self.bucket).key(key)
    }
}

bucket_capability! {
    /// The capability to delete objects from the bucket `B`:
    /// `s3:DeleteObject` on its objects.
    DeleteObject, actions = ["s3:DeleteObject"], list_bucket = false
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
    ListObjects, actions = [] as [&str; 0], list_bucket = true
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
