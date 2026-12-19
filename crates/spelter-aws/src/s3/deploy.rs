//! Deploying a bucket.
//!
//! A program built to run as a function is compiled without this file.

use std::collections::BTreeMap;

use aws_sdk_s3::types::{
    BucketLocationConstraint, BucketVersioningStatus, CreateBucketConfiguration,
    Delete as DeleteObjects, EncodingType, ObjectIdentifier, Tag, Tagging, VersioningConfiguration,
};
use spelter::prelude::*;
use spelter::{
    Apply, Delete, Error, Forecast, Found, Holder, Identity, NameOptions, Observe, Planning,
    Provider,
};

use super::{Bucket, BucketAttrs, BucketProps};
use crate::aws::{Aws, code, describe, is_missing};

use crate::ownership;

fn holder(id: Identity<'_>, recorded: bool, tags: &BTreeMap<String, String>) -> Holder {
    ownership::holder(id, recorded, |key| tags.get(key).map(String::as_str))
}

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

/// Whether a key can be written in an XML 1.0 document, which takes no
/// control character below a space but tab, line feed and carriage return,
/// and neither U+FFFE nor U+FFFF, even as a character reference
/// (<https://www.w3.org/TR/xml/#charsets>).
fn xml_carries(key: &str) -> bool {
    key.chars().all(|c| {
        matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}')
            || c >= '\u{10000}'
    })
}

async fn empty(aws: &Aws, name: &str) -> Result<()> {
    let client = client(aws).await;
    // Deleting just the current keys would insert delete markers, leaving
    // both the markers and all historical versions in the bucket.
    loop {
        let page = match client
            .list_object_versions()
            .bucket(name)
            .encoding_type(EncodingType::Url)
            .send()
            .await
        {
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
        let mut alone = Vec::new();
        for (key, version) in versions.chain(markers) {
            let key = super::listed_key(key)?;
            if xml_carries(&key) {
                objects.push(
                    ObjectIdentifier::builder()
                        .key(key)
                        .set_version_id(version.map(str::to_owned))
                        .build()?,
                );
            } else {
                alone.push((key, version.map(str::to_owned)));
            }
        }
        if objects.is_empty() && alone.is_empty() {
            return Ok(());
        }
        // A key XML cannot carry cannot be named in a `DeleteObjects`
        // request's body. `DeleteObject` names it in the URL.
        for (key, version) in alone {
            client
                .delete_object()
                .bucket(name)
                .key(&key)
                .set_version_id(version)
                .send()
                .await
                .map_err(|error| {
                    describe(&error).context(format!("emptying bucket {name} of {key:?}"))
                })?;
        }
        if objects.is_empty() {
            continue;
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
        for key in ownership::KEYS {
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
    fn describe(&self, _: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description::bindings_only()
    }

    async fn destination(&self) -> spelter::Result<Option<String>> {
        self.destination_id().await
    }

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

    /// AWS refuses to delete a bucket that holds objects. Only a bucket
    /// declared with `force_destroy` is emptied first.
    fn holds(&self, props: &BucketProps) -> Option<String> {
        props
            .force_destroy
            .then(|| "every object in it, in every version".to_owned())
    }

    async fn observe(&self, request: Observe<'_, Bucket>) -> Result<Option<Found<BucketAttrs>>> {
        let name = bucket_name(request.props, &request.identity);
        if !exists(self, &name).await? {
            return Ok(None);
        }
        let tags = tags(self, &name).await?;
        let holder = holder(request.identity, request.attrs.is_some(), &tags);
        let managed = match request.props.versioning {
            None => None,
            Some(_) => Some(versioning(self, &name).await?),
        };
        let attrs = self.bucket_attrs(name, tags, managed).await?;
        Ok(Some(Found { attrs, holder }))
    }

    /// A bucket's name, ARN and region follow from its identity and props,
    /// so a plan can say what they will be before the bucket exists.
    async fn plan(&self, request: Planning<'_, Bucket>) -> Result<Forecast<Bucket>> {
        let forecast = request.forecast();
        Ok(match request.props {
            Some(props) => {
                let name = bucket_name(props, &request.identity);
                if ownership::KEYS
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

        let mut desired = request.props.tags.clone();
        desired.extend(ownership::tags(request.identity));
        let tag_set = desired
            .iter()
            .map(|(key, value)| Tag::builder().key(key).value(value).build())
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !exists(self, &name).await? {
            if request.prior.is_some() {
                return Err(Error::conflict(format!(
                    "bucket {name} disappeared during update"
                )));
            }
            // Tag at creation. A crash after CreateBucket must never leave
            // an untagged bucket that a retry could mistake for a stranger.
            let mut cfg = CreateBucketConfiguration::builder().set_tags(Some(tag_set));
            if identity.region != "us-east-1" {
                cfg = cfg
                    .location_constraint(BucketLocationConstraint::from(identity.region.as_str()));
            }
            client
                .create_bucket()
                .bucket(&name)
                .create_bucket_configuration(cfg.build())
                .send()
                .await
                .map_err(|error| describe(&error).context(format!("creating bucket {name}")))?;
            if holder(request.identity, false, &tags(self, &name).await?) != Holder::Ours {
                return Err(Error::not_ready(format!(
                    "waiting for the ownership tags of bucket {name}"
                )));
            }
        } else {
            let actual = tags(self, &name).await?;
            if !ownership::may_write(
                holder(request.identity, request.attrs.is_some(), &actual),
                request.adopting,
            ) {
                return Err(Error::conflict(format!("no longer own bucket {name}")));
            }
            if actual != desired {
                client
                    .put_bucket_tagging()
                    .bucket(&name)
                    .tagging(Tagging::builder().set_tag_set(Some(tag_set)).build()?)
                    .send()
                    .await
                    .map_err(|error| describe(&error).context(format!("tagging bucket {name}")))?;
            }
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
        if !exists(self, &name).await? {
            return Ok(());
        }
        if holder(
            request.identity,
            request.attrs.is_some(),
            &tags(self, &name).await?,
        ) != Holder::Ours
        {
            return Err(Error::conflict(format!("no longer own bucket {name}")));
        }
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

#[cfg(test)]
mod tests {
    use super::xml_carries;

    #[test]
    fn a_key_xml_cannot_carry_is_deleted_by_itself() {
        for key in [
            "plain",
            "a b",
            "a&b<c>",
            "tab\there",
            "line\nbreak",
            "\r",
            "é中\u{10000}",
        ] {
            assert!(xml_carries(key), "{key:?}");
        }
        for key in ["a\u{1}b", "\u{1f}", "\u{0}", "a\u{FFFE}", "\u{FFFF}"] {
            assert!(!xml_carries(key), "{key:?}");
        }
    }

    #[test]
    fn a_listed_key_is_decoded_as_s3_encodes_it() {
        let decode = |key| super::super::listed_key(Some(key)).unwrap();
        assert_eq!(decode("a%01b"), "a\u{1}b");
        assert_eq!(decode("a+b%2Bc"), "a b+c");
        assert_eq!(decode("%C3%A9"), "é");
        assert!(super::super::listed_key(Some("%FF")).is_err());
        assert!(super::super::listed_key(None).is_err());
    }
}
