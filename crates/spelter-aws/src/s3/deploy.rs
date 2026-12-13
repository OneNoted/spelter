//! Deploying a bucket.
//!
//! A program built to run as a function is compiled without this file.

use std::collections::BTreeMap;

use aws_sdk_s3::types::{
    BucketLocationConstraint, BucketVersioningStatus, CreateBucketConfiguration,
    Delete as DeleteObjects, ObjectIdentifier, Tag, Tagging, VersioningConfiguration,
};
use spelter::prelude::*;
use spelter::{
    Apply, Delete, Error, Forecast, Found, Identity, NameOptions, Observe, Planning, Provider,
};

use super::{Bucket, BucketAttrs, BucketProps};
use crate::aws::{Aws, code, describe, is_missing};

const STACK_TAG: &str = "spelter:stack";
const STAGE_TAG: &str = "spelter:stage";
const ID_TAG: &str = "spelter:id";

fn bucket_name(props: &BucketProps, identity: &Identity<'_>) -> String {
    props.name.clone().unwrap_or_else(|| {
        identity.physical_name_with(&NameOptions::default().lowercase().max_length(63))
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

async fn versioning(aws: &Aws, name: &str) -> Result<bool> {
    let result = client(aws)
        .await
        .get_bucket_versioning()
        .bucket(name)
        .send()
        .await
        .map_err(|error| {
            describe(&error).context(format!("reading versioning of bucket {name}"))
        })?;
    Ok(result.status() == Some(&BucketVersioningStatus::Enabled))
}

async fn empty(aws: &Aws, name: &str) -> Result<()> {
    let client = client(aws).await;
    // Deleting just the current keys would insert delete markers, leaving
    // both the markers and all historical versions in the bucket.
    loop {
        let page = match client.list_object_versions().bucket(name).send().await {
            Ok(page) => page,
            Err(error) if is_missing(&error) => return Ok(()),
            Err(error) => return Err(describe(&error).context(format!("listing bucket {name}"))),
        };
        let mut objects = Vec::new();
        let versions = page.versions().iter().map(|v| (v.key(), v.version_id()));
        let markers = page
            .delete_markers()
            .iter()
            .map(|m| (m.key(), m.version_id()));
        for (key, version) in versions.chain(markers) {
            let key = key.ok_or_else(|| Error::invalid("S3 omitted an object key"))?;
            objects.push(
                ObjectIdentifier::builder()
                    .key(key)
                    .set_version_id(version.map(str::to_owned))
                    .build()?,
            );
        }
        if objects.is_empty() {
            return Ok(());
        }
        let deleted = client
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
        if let Some(error) = deleted.errors().first() {
            return Err(Error::msg(format!(
                "emptying bucket {name} failed: {}",
                error.code().unwrap_or("unknown S3 error")
            )));
        }
        if !page.is_truncated().unwrap_or(false) {
            return Ok(());
        }
    }
}

impl Aws {
    async fn bucket_attrs(
        &self,
        name: String,
        mut tags: BTreeMap<String, String>,
        versioning: Option<bool>,
    ) -> Result<BucketAttrs> {
        let identity = self.identity().await?;
        for key in [STACK_TAG, STAGE_TAG, ID_TAG] {
            tags.remove(key);
        }
        Ok(BucketAttrs {
            tags,
            versioning,
            arn: format!("arn:{}:s3:::{name}", identity.partition),
            region: identity.region.clone(),
            name,
        })
    }
}

impl Provider<Bucket> for Aws {
    async fn list(&self) -> Result<Vec<BucketAttrs>> {
        let region = &self.identity().await?.region;
        let mut pages = client(self)
            .await
            .list_buckets()
            .bucket_region(region)
            .max_buckets(1000)
            .into_paginator()
            .send();
        let mut buckets = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|e| describe(&e))?;
            for bucket in page.buckets() {
                if bucket.bucket_region().is_some_and(|r| r != region) {
                    continue;
                }
                let name = bucket
                    .name()
                    .ok_or_else(|| Error::invalid("S3 omitted the bucket name"))?;
                let user_tags = tags(self, name).await?;
                // ListBuckets and the detail reads are separate requests.
                // A concurrent destroy can remove the bucket between them.
                let enabled = match versioning(self, name).await {
                    Ok(enabled) => enabled,
                    Err(error) if error.kind() == spelter::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                buckets.push(
                    self.bucket_attrs(name.to_owned(), user_tags, Some(enabled))
                        .await?,
                );
            }
        }
        Ok(buckets)
    }

    fn version(&self) -> u32 {
        1
    }

    fn physical_key(&self, identity: Identity<'_>, props: &BucketProps) -> Result<String> {
        Ok(bucket_name(props, &identity))
    }

    async fn observe(&self, request: Observe<'_, Bucket>) -> Result<Option<Found<BucketAttrs>>> {
        let name = bucket_name(request.props, &request.identity);
        if !exists(self, &name).await? {
            return Ok(None);
        }
        let tags = tags(self, &name).await?;
        let ours = tags.get(STACK_TAG).map(String::as_str) == Some(request.identity.stack)
            && tags.get(STAGE_TAG).map(String::as_str) == Some(request.identity.stage)
            && tags.get(ID_TAG).map(String::as_str) == Some(request.identity.id);
        let managed = match request.props.versioning {
            None => None,
            Some(_) => Some(versioning(self, &name).await?),
        };
        let attrs = self.bucket_attrs(name, tags, managed).await?;
        Ok(Some(if ours {
            Found::Owned(attrs)
        } else {
            Found::Unowned(attrs)
        }))
    }

    /// A bucket's name, ARN and region follow from its identity and props,
    /// so a plan can say what they will be before the bucket exists.
    async fn plan(&self, request: Planning<'_, Bucket>) -> Result<Forecast<Bucket>> {
        let forecast = request.forecast();
        Ok(match request.props {
            Some(props) => {
                let name = bucket_name(props, &request.identity);
                if [STACK_TAG, STAGE_TAG, ID_TAG]
                    .iter()
                    .any(|key| props.tags.contains_key(*key))
                {
                    return Err(Error::invalid(
                        "bucket tags cannot override Spelter ownership",
                    ));
                }
                forecast.attrs(
                    &self
                        .bucket_attrs(name, props.tags.clone(), props.versioning)
                        .await?,
                )
            }
            None => forecast,
        })
    }

    async fn apply(&self, request: Apply<'_, Bucket>) -> Result<BucketAttrs> {
        let identity = self.identity().await?;
        let client = client(self).await;
        let name = bucket_name(request.props, &request.identity);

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
        let mut desired = request.props.tags.clone();
        desired.insert(STACK_TAG.to_string(), request.identity.stack.to_string());
        desired.insert(STAGE_TAG.to_string(), request.identity.stage.to_string());
        desired.insert(ID_TAG.to_string(), request.identity.id.to_string());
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

        if let Some(enabled) = request.props.versioning
            && enabled != versioning(self, &name).await?
        {
            let status = if enabled {
                BucketVersioningStatus::Enabled
            } else {
                BucketVersioningStatus::Suspended
            };
            client
                .put_bucket_versioning()
                .bucket(&name)
                .versioning_configuration(VersioningConfiguration::builder().status(status).build())
                .send()
                .await
                .map_err(|error| {
                    describe(&error).context(format!("setting versioning of bucket {name}"))
                })?;
        }
        self.bucket_attrs(name, request.props.tags.clone(), request.props.versioning)
            .await
    }

    /// The bucket is found from its identity and props. Nothing here needs
    /// what an earlier deploy reported.
    async fn delete(&self, request: Delete<'_, Bucket>) -> Result<()> {
        let name = bucket_name(request.props, &request.identity);
        if request.props.force_destroy {
            empty(self, &name).await?;
        }
        match client(self)
            .await
            .delete_bucket()
            .bucket(&name)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if is_missing(&error) => Ok(()),
            Err(error) if code(&error) == Some("BucketNotEmpty") => Err(Error::invalid(format!(
                "bucket {name} still holds objects; empty it, or declare it with .force_destroy(true) and deploy before removing it"
            ))),
            Err(error) => Err(describe(&error).context(format!("deleting bucket {name}"))),
        }
    }
}
