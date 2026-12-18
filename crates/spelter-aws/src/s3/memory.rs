//! A bucket in memory, for native tests of a handler.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use spelter::{Error, Result};

/// A bucket held in memory, for a native test of a handler. Every S3
/// capability made from one with `memory(&bucket)` reads and writes the
/// same objects, so a test can give a handler a reader and a writer of one
/// bucket:
///
/// ```
/// # spelter::declare! { pub Notes: spelter_aws::s3::Bucket = spelter_aws::s3::Bucket::new("Notes"); }
/// use spelter_aws::s3;
///
/// # tokio_test(async {
/// let notes = s3::Memory::new();
/// let read = s3::GetObject::<Notes>::memory(&notes);
/// let write = s3::PutObject::<Notes>::memory(&notes);
/// write.put("shopping", "milk").await?;
/// assert_eq!(read.get_string("shopping").await?.as_deref(), Some("milk"));
/// # Ok::<(), spelter::Error>(()) });
/// # fn tokio_test<F: std::future::Future>(f: F) -> F::Output {
/// #     tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(f)
/// # }
/// ```
///
/// It keeps every version, as a bucket with versioning does: a write adds
/// one, a delete adds a marker, and [`GetObjectVersion`](super::GetObjectVersion)
/// reads any of them by the ID [`Memory::versions`] lists. A read honours a
/// range and the `If-Match` and `If-None-Match` conditions on the object's
/// ETag, which here is a digest of its bytes in quotes. What a write sets
/// beside the bytes, such as a content type, is not kept.
#[derive(Clone, Default)]
pub struct Memory(Arc<Mutex<Objects>>);

/// One version of a key: its ID, and its bytes, or `None` for a delete
/// marker.
type Version = (String, Option<Vec<u8>>);

#[derive(Default)]
struct Objects {
    /// Each key's versions, oldest first.
    keys: BTreeMap<String, Vec<Version>>,
    next: u64,
}

/// How a read was asked for.
#[derive(Default)]
pub(super) struct Read {
    pub(super) version: Option<String>,
    pub(super) range: Option<String>,
    pub(super) if_match: Option<String>,
    pub(super) if_none_match: Option<String>,
}

impl Memory {
    /// An empty bucket.
    pub fn new() -> Self {
        Self::default()
    }

    fn objects(&self) -> MutexGuard<'_, Objects> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Store `body` under `key` as a new version, and return its ID.
    pub fn put(&self, key: &str, body: impl Into<Vec<u8>>) -> String {
        let mut objects = self.objects();
        objects.next += 1;
        let version = format!("v{}", objects.next);
        objects
            .keys
            .entry(key.to_owned())
            .or_default()
            .push((version.clone(), Some(body.into())));
        version
    }

    /// The current bytes under `key`, if there are any.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let objects = self.objects();
        objects.keys.get(key)?.last()?.1.clone()
    }

    /// The ETag of the current object under `key`, for a conditional read.
    pub fn etag(&self, key: &str) -> Option<String> {
        self.get(key).map(|body| etag(&body))
    }

    /// The IDs of `key`'s versions, oldest first, delete markers included.
    pub fn versions(&self, key: &str) -> Vec<String> {
        self.objects()
            .keys
            .get(key)
            .map(|versions| versions.iter().map(|(id, _)| id.clone()).collect())
            .unwrap_or_default()
    }

    /// Delete `key`: a marker becomes its current version.
    pub(super) fn delete(&self, key: &str) {
        let mut objects = self.objects();
        objects.next += 1;
        let marker = format!("v{}", objects.next);
        if let Some(versions) = objects.keys.get_mut(key) {
            versions.push((marker, None));
        }
    }

    /// The keys that have a current object and start with `prefix`, in
    /// order.
    pub(super) fn keys(&self, prefix: &str) -> Vec<String> {
        self.objects()
            .keys
            .iter()
            .filter(|(key, versions)| {
                key.starts_with(prefix) && versions.last().is_some_and(|(_, body)| body.is_some())
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// What a read of `key` returns: `None` for no current object. A
    /// missing version is an error, as S3's `NoSuchVersion` is.
    pub(super) fn read(&self, key: &str, read: &Read) -> Result<Option<Vec<u8>>> {
        let objects = self.objects();
        let versions = objects.keys.get(key);
        let body = match &read.version {
            Some(version) => versions
                .and_then(|versions| versions.iter().find(|(id, _)| id == version))
                .ok_or_else(|| Error::not_found(format!("NoSuchVersion: no version {version}")))?
                .1
                .clone(),
            None => versions.and_then(|versions| versions.last()?.1.clone()),
        };
        let Some(body) = body else {
            return Ok(None);
        };
        let etag = etag(&body);
        if read.if_match.as_ref().is_some_and(|wanted| *wanted != etag) {
            return Err(Error::invalid(
                "PreconditionFailed: the ETag does not match",
            ));
        }
        if read.if_none_match.as_ref() == Some(&etag) {
            return Err(Error::invalid("NotModified: the ETag matches"));
        }
        match &read.range {
            Some(range) => Ok(Some(slice(&body, range)?.to_vec())),
            None => Ok(Some(body)),
        }
    }
}

/// The ETag of these bytes in memory: a digest in quotes, as S3 quotes its
/// own.
fn etag(body: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(body);
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("\"{hex}\"")
}

/// The bytes an HTTP range selects: `bytes=FIRST-LAST`, `bytes=FIRST-` or
/// `bytes=-SUFFIX`.
fn slice<'a>(body: &'a [u8], range: &str) -> Result<&'a [u8]> {
    let invalid = || Error::invalid(format!("InvalidRange: {range}"));
    let spec = range.strip_prefix("bytes=").ok_or_else(invalid)?;
    let (first, last) = spec.split_once('-').ok_or_else(invalid)?;
    let len = body.len();
    let (start, end) = match (first.is_empty(), last.is_empty()) {
        (true, false) => {
            let suffix: usize = last.parse().map_err(|_| invalid())?;
            (len.saturating_sub(suffix), len)
        }
        (false, true) => (first.parse().map_err(|_| invalid())?, len),
        (false, false) => {
            let first: usize = first.parse().map_err(|_| invalid())?;
            let last: usize = last.parse().map_err(|_| invalid())?;
            (first, (last + 1).min(len))
        }
        (true, true) => return Err(invalid()),
    };
    if start >= len || start >= end {
        return Err(invalid());
    }
    Ok(&body[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_takes_a_range_a_version_and_conditions() {
        let bucket = Memory::new();
        let first = bucket.put("note", "milk and eggs");
        bucket.put("note", "bread");
        let read = |read: Read| bucket.read("note", &read);
        assert_eq!(read(Read::default()).unwrap().unwrap(), b"bread");
        let range = |range: &str| Read {
            range: Some(range.into()),
            ..Read::default()
        };
        assert_eq!(read(range("bytes=1-2")).unwrap().unwrap(), b"re");
        assert_eq!(read(range("bytes=-2")).unwrap().unwrap(), b"ad");
        assert_eq!(read(range("bytes=3-")).unwrap().unwrap(), b"ad");
        assert!(read(range("bytes=9-")).is_err());
        let old = Read {
            version: Some(first),
            ..Read::default()
        };
        assert_eq!(read(old).unwrap().unwrap(), b"milk and eggs");
        let missing = Read {
            version: Some("v99".into()),
            ..Read::default()
        };
        assert!(read(missing).is_err());
        let current = etag(b"bread");
        let unchanged = Read {
            if_none_match: Some(current.clone()),
            ..Read::default()
        };
        assert!(read(unchanged).is_err());
        let changed = Read {
            if_match: Some(etag(b"milk")),
            ..Read::default()
        };
        assert!(read(changed).is_err());
        let matching = Read {
            if_match: Some(current),
            ..Read::default()
        };
        assert_eq!(read(matching).unwrap().unwrap(), b"bread");
    }

    #[test]
    fn a_delete_leaves_a_marker_and_the_versions() {
        let bucket = Memory::new();
        bucket.put("a/1", "one");
        bucket.put("b/1", "two");
        bucket.delete("a/1");
        assert_eq!(bucket.get("a/1"), None);
        assert_eq!(bucket.keys(""), ["b/1"]);
        assert_eq!(bucket.keys("a/"), Vec::<String>::new());
        assert_eq!(bucket.versions("a/1").len(), 2);
        assert_eq!(bucket.read("a/1", &Read::default()).unwrap(), None);
    }
}
