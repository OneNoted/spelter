use aws_sdk_s3::Client;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::EncodingType;
use spelter::Error;
use spelter::prelude::*;

use super::{Read, Write, listed_key};
use crate::aws::{describe, is_missing};

pub(super) async fn read(
    client: &Client,
    bucket: &str,
    key: &str,
    read: Read,
) -> Result<Option<Vec<u8>>> {
    let request = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .set_version_id(read.version)
        .set_range(read.range)
        .set_if_match(read.if_match)
        .set_if_none_match(read.if_none_match);
    match request.send().await {
        Ok(object) => {
            let bytes = object.body.collect().await;
            let bytes = bytes.map_err(|error| Error::msg(error.to_string()))?;
            Ok(Some(bytes.to_vec()))
        }
        Err(error) if is_missing(&error) => Ok(None),
        Err(error)
            if (error.raw_response()).is_some_and(|response| response.status().as_u16() == 304) =>
        {
            Err(Error::msg(
                "NotModified: The object's ETag matches If-None-Match",
            ))
        }
        Err(error) => Err(describe(&error)),
    }
}

pub(super) async fn put(client: &Client, bucket: &str, key: &str, write: Write) -> Result<()> {
    let request = client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from(write.body))
        .set_content_type(write.content_type)
        .set_cache_control(write.cache_control)
        .set_metadata((!write.metadata.is_empty()).then_some(write.metadata));
    let sent = request.send().await;
    sent.map(drop).map_err(|error| describe(&error))
}

pub(super) async fn delete(client: &Client, bucket: &str, key: &str) -> Result<()> {
    let sent = client.delete_object().bucket(bucket).key(key).send().await;
    sent.map(drop).map_err(|error| describe(&error))
}

pub(super) async fn keys(client: &Client, bucket: &str, prefix: &str) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    let mut continuation: Option<String> = None;
    loop {
        let page = client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .encoding_type(EncodingType::Url)
            .set_continuation_token(continuation.take())
            .send()
            .await
            .map_err(|error| describe(&error))?;
        for object in page.contents() {
            keys.push(listed_key(object.key())?);
        }
        match page.next_continuation_token() {
            Some(token) => continuation = Some(token.to_string()),
            None => return Ok(keys),
        }
    }
}
