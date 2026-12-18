//! A bucket in memory, for native tests of a handler.
//!
//! It answers every call the bucket capabilities make as S3 answers it.
//! The differential test in `examples/jobs/tests/differential.rs` makes
//! each call against the AWS Emulator and against this bucket, and is the
//! definition of what "as S3 answers it" means here.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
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
/// [`Memory::new`] is a bucket without versioning, as a new S3 bucket is:
/// a write replaces the object, a delete removes it, and the only version
/// is `null`. [`Memory::versioned`] is one declared with
/// `.versioning(true)`: a write adds a version, a delete adds a marker,
/// and [`GetObjectVersion`](super::GetObjectVersion) reads any of them by
/// the ID [`Memory::versions`] lists.
///
/// The ETag is S3's for an object written in one request, the MD5 of its
/// bytes in quotes. A read honours a range and the `If-Match` and
/// `If-None-Match` conditions in S3's order, and a refusal carries S3's
/// error code and message. What a write sets beside the bytes, such as a
/// content type, is not kept.
#[derive(Clone)]
pub struct Memory(Arc<Mutex<Objects>>);

impl Default for Memory {
    fn default() -> Self {
        Self::new()
    }
}

/// One version of a key: its ID, and its bytes, or `None` for a delete
/// marker.
struct Version {
    id: String,
    body: Option<Vec<u8>>,
}

struct Objects {
    versioned: bool,
    /// Each key's versions, oldest first. Without versioning a key has at
    /// most one, `null`.
    keys: BTreeMap<String, Vec<Version>>,
}

/// How a read was asked for.
#[derive(Default)]
pub(super) struct Read {
    pub(super) version: Option<String>,
    pub(super) range: Option<String>,
    pub(super) if_match: Option<String>,
    pub(super) if_none_match: Option<String>,
}

/// The longest key S3 stores, in bytes of UTF-8:
/// <https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-keys.html>.
const LONGEST_KEY: usize = 1024;

/// Every version ID a bucket in memory gives starts with this, and is as
/// long as S3's.
const VERSION_PREFIX: &str = "spelter.memory.";

fn next_version() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{VERSION_PREFIX}{n:017}")
}

/// S3's refusal with this code and message. Every one is of the kind
/// [`describe`](crate::aws::describe) gives the same code from S3.
fn refused(code: &str, message: &str) -> Error {
    Error::msg(format!("{code}: {message}"))
}

impl Memory {
    /// An empty bucket without versioning, as a new S3 bucket is.
    pub fn new() -> Self {
        Self::with_versioning(false)
    }

    /// An empty bucket with versioning, as one declared with
    /// `.versioning(true)` is.
    pub fn versioned() -> Self {
        Self::with_versioning(true)
    }

    fn with_versioning(versioned: bool) -> Self {
        Memory(Arc::new(Mutex::new(Objects {
            versioned,
            keys: BTreeMap::new(),
        })))
    }

    fn objects(&self) -> MutexGuard<'_, Objects> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Store `body` under `key`, as `PutObject` does, and return the new
    /// version's ID: `null` without versioning.
    pub fn put(&self, key: &str, body: impl Into<Vec<u8>>) -> Result<String> {
        super::check_key(key)?;
        if key.len() > LONGEST_KEY {
            return Err(refused("KeyTooLongError", "Your key is too long"));
        }
        let mut objects = self.objects();
        let body = Some(body.into());
        if objects.versioned {
            let id = next_version();
            let versions = objects.keys.entry(key.to_owned()).or_default();
            versions.push(Version {
                id: id.clone(),
                body,
            });
            Ok(id)
        } else {
            let id = "null".to_owned();
            objects.keys.insert(
                key.to_owned(),
                vec![Version {
                    id: id.clone(),
                    body,
                }],
            );
            Ok(id)
        }
    }

    /// The current bytes under `key`, if there are any.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let objects = self.objects();
        objects.keys.get(key)?.last()?.body.clone()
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
            .map(|versions| versions.iter().map(|v| v.id.clone()).collect())
            .unwrap_or_default()
    }

    /// Delete `key`, as `DeleteObject` without a version does: with
    /// versioning a marker becomes its current version, whether or not
    /// there was an object; without, the object goes.
    pub(super) fn delete(&self, key: &str) {
        let mut objects = self.objects();
        if objects.versioned {
            objects
                .keys
                .entry(key.to_owned())
                .or_default()
                .push(Version {
                    id: next_version(),
                    body: None,
                });
        } else {
            objects.keys.remove(key);
        }
    }

    /// The keys that have a current object and start with `prefix`, in the
    /// order of their bytes, as `ListObjectsV2` gives them.
    pub(super) fn keys(&self, prefix: &str) -> Vec<String> {
        self.objects()
            .keys
            .iter()
            .filter(|(key, versions)| {
                key.starts_with(prefix) && versions.last().is_some_and(|v| v.body.is_some())
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// What a read of `key` returns, in the order S3 decides it: the
    /// version, then `If-Match`, then `If-None-Match`, then the range.
    /// `None` is what the live capability returns for S3's `NoSuchKey` and
    /// `NoSuchVersion`.
    pub(super) fn read(&self, key: &str, read: &Read) -> Result<Option<Vec<u8>>> {
        let objects = self.objects();
        let versions = objects.keys.get(key);
        let body = match &read.version {
            Some(version) => {
                // S3 refuses a version ID it could not have given. Which
                // IDs those are is not documented, so a bucket in memory
                // takes only its own and `null`.
                if version != "null" && !version.starts_with(VERSION_PREFIX) {
                    return Err(refused("InvalidArgument", "Invalid version id specified"));
                }
                let Some(found) = versions.and_then(|v| v.iter().find(|v| v.id == *version)) else {
                    return Ok(None);
                };
                // <https://docs.aws.amazon.com/AmazonS3/latest/userguide/DeleteMarker.html>
                found.body.as_ref().ok_or_else(|| {
                    refused(
                        "MethodNotAllowed",
                        "The specified method is not allowed against this resource.",
                    )
                })?
            }
            None => match versions.and_then(|v| v.last()?.body.as_ref()) {
                Some(body) => body,
                None => return Ok(None),
            },
        };
        let etag = etag(body);
        if let Some(wanted) = &read.if_match
            && !strong_match(wanted, &etag)
        {
            return Err(refused(
                "PreconditionFailed",
                "At least one of the pre-conditions you specified did not hold",
            ));
        }
        if let Some(listed) = &read.if_none_match
            && weak_match(listed, &etag)
        {
            return Err(refused(
                "NotModified",
                "The object's ETag matches If-None-Match",
            ));
        }
        match read.range.as_deref().map(|range| select(body.len(), range)) {
            None | Some(Selected::Whole) => Ok(Some(body.clone())),
            Some(Selected::Bytes(start, end)) => Ok(Some(body[start..end].to_vec())),
            Some(Selected::Unsatisfiable) => Err(refused(
                "InvalidRange",
                "The requested range is not satisfiable",
            )),
        }
    }
}

/// The ETag S3 gives an object written in one request: the MD5 of its
/// bytes, in hex, in quotes.
fn etag(body: &[u8]) -> String {
    use md5::{Digest, Md5};
    let hex: String = Md5::digest(body)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("\"{hex}\"")
}

/// The ETag without its quotes, which S3 does not require.
fn bare(tag: &str) -> &str {
    let tag = tag.trim();
    tag.strip_prefix('"')
        .and_then(|tag| tag.strip_suffix('"'))
        .unwrap_or(tag)
}

/// S3's `If-Match` on `GetObject`: the object only "if its ETag matches
/// the one provided"
/// (<https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-reads.html>).
/// One ETag, with or without quotes; a weak one, a list or `*` does not
/// match.
fn strong_match(wanted: &str, etag: &str) -> bool {
    bare(wanted) == bare(etag)
}

/// S3's `If-None-Match` on `GetObject`: true if `*`, or if any listed
/// ETag, weak or not, quoted or not, is the object's. RFC 9110, section
/// 13.1.2, uses the weak comparison here.
fn weak_match(listed: &str, etag: &str) -> bool {
    listed.trim() == "*"
        || listed.split(',').any(|tag| {
            let tag = tag.trim();
            bare(tag.strip_prefix("W/").unwrap_or(tag)) == bare(etag)
        })
}

/// What a `Range` header selects from `len` bytes.
#[derive(Debug, PartialEq)]
enum Selected {
    /// The range is not one S3 applies, so the whole object is the answer.
    Whole,
    Bytes(usize, usize),
    Unsatisfiable,
}

/// The range RFC 9110, section 14, describes, as S3 applies it: one
/// `bytes=FIRST-LAST`, `bytes=FIRST-` or `bytes=-SUFFIX`. S3 "doesn't
/// support retrieving multiple ranges"
/// (<https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html>),
/// and a server "MAY ignore or reject" an invalid one (section 14.2); S3
/// ignores both and answers with the whole object. A range is satisfiable
/// if its first byte is inside the object, or if it is a suffix of at
/// least one byte, which on an empty object selects nothing (section
/// 14.1.2).
fn select(len: usize, range: &str) -> Selected {
    let Some(set) = range.trim().strip_prefix("bytes=") else {
        return Selected::Whole;
    };
    let specs: Vec<&str> = set.split(',').map(str::trim).collect();
    let [spec] = specs.as_slice() else {
        return Selected::Whole;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return Selected::Whole;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // A number too large for memory is past the end of any object.
    let number = |s: &str| s.parse::<usize>().unwrap_or(usize::MAX);
    match (first.is_empty(), last.is_empty()) {
        (true, false) if digits(last) => match number(last) {
            0 => Selected::Unsatisfiable,
            suffix => Selected::Bytes(len.saturating_sub(suffix), len),
        },
        (false, true) if digits(first) => match number(first) {
            start if start < len => Selected::Bytes(start, len),
            _ => Selected::Unsatisfiable,
        },
        (false, false) if digits(first) && digits(last) => {
            let (start, end) = (number(first), number(last));
            if end < start {
                Selected::Whole
            } else if start < len {
                Selected::Bytes(start, end.saturating_add(1).min(len))
            } else {
                Selected::Unsatisfiable
            }
        }
        _ => Selected::Whole,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_selects_what_s3_selects() {
        assert_eq!(select(5, "bytes=1-2"), Selected::Bytes(1, 3));
        assert_eq!(select(5, "bytes=3-100"), Selected::Bytes(3, 5));
        assert_eq!(select(5, "bytes=-2"), Selected::Bytes(3, 5));
        assert_eq!(select(5, "bytes=-100"), Selected::Bytes(0, 5));
        assert_eq!(select(5, "bytes= 1-2 "), Selected::Bytes(1, 3));
        assert_eq!(select(5, "bytes=5-"), Selected::Unsatisfiable);
        assert_eq!(select(5, "bytes=-0"), Selected::Unsatisfiable);
        assert_eq!(
            select(5, "bytes=99999999999999999999999-"),
            Selected::Unsatisfiable
        );
        assert_eq!(select(5, "bytes=3-2"), Selected::Whole);
        assert_eq!(select(5, "0-3"), Selected::Whole);
        assert_eq!(select(5, "bytes=0-0,2-3"), Selected::Whole);
        assert_eq!(select(5, "bytes=a-b"), Selected::Whole);
        assert_eq!(select(0, "bytes=0-"), Selected::Unsatisfiable);
        assert_eq!(select(0, "bytes=-1"), Selected::Bytes(0, 0));
    }

    #[test]
    fn conditions_compare_as_s3_does() {
        let tag = "\"abc\"";
        assert!(strong_match("\"abc\"", tag));
        assert!(strong_match("abc", tag));
        assert!(!strong_match("*", tag));
        assert!(!strong_match("W/\"abc\"", tag));
        assert!(!strong_match("\"x\", \"abc\"", tag));
        assert!(weak_match("*", tag));
        assert!(weak_match("W/\"abc\"", tag));
        assert!(weak_match("\"x\", \"abc\"", tag));
        assert!(!weak_match("\"x\"", tag));
    }

    #[test]
    fn versions_follow_the_buckets_versioning() {
        let plain = Memory::new();
        assert_eq!(plain.put("a", "one").unwrap(), "null");
        plain.put("a", "two").unwrap();
        assert_eq!(plain.versions("a"), ["null"]);
        plain.delete("a");
        plain.delete("ghost");
        assert!(plain.versions("a").is_empty() && plain.versions("ghost").is_empty());

        let versioned = Memory::versioned();
        let first = versioned.put("a", "one").unwrap();
        versioned.delete("a");
        versioned.delete("ghost");
        assert_eq!(versioned.versions("a").len(), 2);
        assert_eq!(versioned.versions("ghost").len(), 1);
        assert_eq!(first.len(), 32);
        assert!(versioned.keys("").is_empty());
    }
}
