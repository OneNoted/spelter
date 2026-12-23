use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use spelter::{Error, Result};
use spelter_cloudflare::worker::{Body, Request, Response, header};

use super::{Read, Write, listed_key};
use crate::refusal::kind_of;
use crate::worker::Client;

#[cfg(test)]
mod tests;

pub(super) async fn read(
    client: &Client,
    bucket: &str,
    key: &str,
    read: Read,
) -> Result<Option<Vec<u8>>> {
    let request = reading(&client.region, bucket, key, read)?;
    was_read(client.fetch(request).await?).await
}

pub(super) async fn put(client: &Client, bucket: &str, key: &str, write: Write) -> Result<()> {
    let request = writing(&client.region, bucket, key, write)?;
    done(client.fetch(request).await?).await.map(drop)
}

pub(super) async fn delete(client: &Client, bucket: &str, key: &str) -> Result<()> {
    let request = Request::delete(&object(&client.region, bucket, key)?);
    done(client.fetch(request).await?).await.map(drop)
}

pub(super) async fn keys(client: &Client, bucket: &str, prefix: &str) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    let mut next = None;
    loop {
        let request = listing(&client.region, bucket, prefix, next.as_deref());
        let page = done(client.fetch(request).await?).await?;
        next = listed(&page.text().await?, &mut keys)?;
        if next.is_none() {
            return Ok(keys);
        }
    }
}

// https://datatracker.ietf.org/doc/html/rfc3986#section-2.3
const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const PATH: &AsciiSet = &QUERY.remove(b'/');

// https://docs.aws.amazon.com/AmazonS3/latest/userguide/VirtualHosting.html
fn address(region: &str, bucket: &str) -> String {
    match bucket.contains('.') {
        true => format!("https://s3.{region}.amazonaws.com/{bucket}"),
        false => format!("https://{bucket}.s3.{region}.amazonaws.com"),
    }
}

fn object(region: &str, bucket: &str, key: &str) -> Result<String> {
    // https://url.spec.whatwg.org/#double-dot-path-segment
    if key.split('/').any(|part| matches!(part, "." | "..")) {
        return Err(Error::invalid(
            "a Worker cannot name this key: a URL drops a part that is only . or .., so the request would reach another object",
        ));
    }
    let key = utf8_percent_encode(key, PATH);
    Ok(format!("{}/{key}", address(region, bucket)))
}

fn set(request: &mut Request, name: header::HeaderName, value: Option<String>) -> Result<()> {
    if let Some(value) = value {
        let value = value.parse().map_err(|_| {
            Error::invalid(format!(
                "{value:?} cannot be the value of the header {name}"
            ))
        })?;
        request.headers_mut().insert(name, value);
    }
    Ok(())
}

fn reading(region: &str, bucket: &str, key: &str, read: Read) -> Result<Request> {
    let mut address = object(region, bucket, key)?;
    if let Some(version) = &read.version {
        let version = utf8_percent_encode(version, QUERY);
        address = format!("{address}?versionId={version}");
    }
    let mut request = Request::get(&address);
    set(&mut request, header::RANGE, read.range)?;
    set(&mut request, header::IF_MATCH, read.if_match)?;
    set(&mut request, header::IF_NONE_MATCH, read.if_none_match)?;
    Ok(request)
}

async fn was_read(response: Response) -> Result<Option<Vec<u8>>> {
    if response.status().as_u16() == 304 {
        return Err(Error::msg(
            "NotModified: The object's ETag matches If-None-Match",
        ));
    }
    match done(response).await {
        Ok(body) => Ok(Some(body.bytes().await?.to_vec())),
        Err(error) if error.kind() == spelter::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn writing(region: &str, bucket: &str, key: &str, write: Write) -> Result<Request> {
    let mut request = Request::put(&object(region, bucket, key)?, write.body);
    let kind = write
        .content_type
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    set(&mut request, header::CONTENT_TYPE, Some(kind))?;
    set(&mut request, header::CACHE_CONTROL, write.cache_control)?;
    for (name, value) in write.metadata {
        let header = format!("x-amz-meta-{name}");
        let header = header.parse().map_err(|_| {
            Error::invalid(format!(
                "{name:?} cannot be the name of an object's metadata"
            ))
        })?;
        set(&mut request, header, Some(value))?;
    }
    Ok(request)
}

fn listing(region: &str, bucket: &str, prefix: &str, next: Option<&str>) -> Request {
    let prefix = utf8_percent_encode(prefix, QUERY);
    let mut address = format!(
        "{}/?list-type=2&encoding-type=url&prefix={prefix}",
        address(region, bucket)
    );
    if let Some(next) = next {
        let next = utf8_percent_encode(next, QUERY);
        address = format!("{address}&continuation-token={next}");
    }
    Request::get(&address)
}

fn listed(page: &str, keys: &mut Vec<String>) -> Result<Option<String>> {
    if !page.contains("<ListBucketResult") {
        return Err(Error::invalid("S3 answered a listing with something else"));
    }
    for key in elements(page, "Key") {
        keys.push(listed_key(Some(&key))?);
    }
    Ok(elements(page, "NextContinuationToken").next())
}

async fn done(response: Response) -> Result<Body> {
    let status = response.status();
    if status.is_success() {
        return Ok(response.into_inner().into_body());
    }
    let said = response
        .into_inner()
        .into_body()
        .text()
        .await
        .unwrap_or_default();
    let code = elements(&said, "Code").next();
    let kind = kind_of(code.as_deref(), Some(status.as_u16()));
    Err(Error::new(
        kind,
        match (code, elements(&said, "Message").next()) {
            (Some(code), Some(message)) => format!("{code}: {message}"),
            (Some(code), None) => code,
            _ => format!("S3 answered {status}"),
        },
    ))
}

fn elements(xml: &str, name: &str) -> impl Iterator<Item = String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let parts = xml.split(open.as_str()).skip(1);
    let texts = parts.filter_map(|part| part.split_once(close.as_str()));
    let texts: Vec<String> = texts.map(|(text, _)| plain(text)).collect();
    texts.into_iter()
}

// https://www.w3.org/TR/xml/#sec-predefined-ent
fn plain(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}
