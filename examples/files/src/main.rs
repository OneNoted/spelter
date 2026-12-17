//! A provider written from scratch.
//!
//! Anything with an API can be a spelter resource. This example manages
//! files on disk, so it runs without an account or credentials:
//!
//! ```sh
//! cargo run -p files -- deploy
//! cargo run -p files -- destroy
//! ```
//!
//! A provider for a real service has the same parts: the props, the
//! attributes, and a provider that can observe, apply and delete.

#[cfg(feature = "postgres")]
use spelter_postgres as _;

use std::io::Write;
use std::path::Path;

use spelter::prelude::*;
use spelter::{Apply, Delete, Forecast, Found, Observe, Planning, Provider};

/// 1. The props: what you ask for, written as the provider reads them.
///    This makes `File::new("Greeting", path).content("...")`, where each
///    value may also be an output of another resource.
#[spelter::resource("Example.File", attrs = FileAttrs, provider = Files)]
pub struct File {
    /// Where the file goes. Changing it replaces the file: the new one is
    /// written, then the old one is deleted.
    #[prop(required, immutable)]
    pub path: String,
    /// What the file contains.
    pub content: String,
}

/// 2. The attributes: what you get back once it exists.
#[spelter::attrs]
pub struct FileAttrs {
    /// The absolute path of the file.
    pub path: String,
    /// The size of the file in bytes.
    pub bytes: u64,
    /// Content digest, so drift detects equal-length edits too.
    #[serde(default)]
    pub sha256: String,
}

/// 3. The provider: how to make the world match the props. A real one
///    would hold an API client. A stack builds one with `Default` the
///    first time a `File` is declared.
#[derive(Clone, Default)]
pub struct Files;

// The resource types this provider manages. Leave one out and it does not
// compile.
spelter::manages!(Files: File);

// Resolve the existing ancestors even when the file has yet to be
// created. A different working directory or a redirected parent changes
// the approved physical key. The local filesystem itself must be trusted.
fn address(path: &str) -> Result<String> {
    let path = std::path::absolute(path)?;
    if path.is_symlink()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("use a file path without a final symlink or ..");
    }
    let mut existing = path.as_path();
    while !existing.try_exists()? {
        existing = existing
            .parent()
            .ok_or_else(|| spelter::Error::invalid("invalid file path"))?;
    }
    let resolved = existing.canonicalize()?.join(path.strip_prefix(existing)?);
    Ok(resolved
        .to_str()
        .ok_or_else(|| spelter::Error::invalid("file path must be UTF-8"))?
        .trim_end_matches(std::path::MAIN_SEPARATOR)
        .into())
}

fn attrs(props: &FileProps) -> Result<FileAttrs> {
    Ok(FileAttrs {
        path: address(&props.path)?,
        bytes: props.content.len() as u64,
        sha256: spelter::Artifact::content_digest(props.content.as_bytes()),
    })
}

impl Provider<File> for Files {
    fn describe(&self, _: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description::bindings_only()
    }

    fn physical_key(&self, _: spelter::Identity<'_>, props: &FileProps) -> Result<String> {
        address(&props.path)
    }

    /// Check existence and ownership before creation or replacement.
    async fn observe(&self, request: Observe<'_, File>) -> Result<Option<Found<FileAttrs>>> {
        let path = Path::new(&request.props.path);
        match std::fs::metadata(path) {
            // A file has no ownership tags. Only a previously recorded
            // generation at the same path can establish that we manage it.
            Ok(metadata) => {
                let found = FileAttrs {
                    path: self.physical_key(request.identity, request.props)?,
                    bytes: metadata.len(),
                    sha256: spelter::Artifact::content_digest(&std::fs::read(path)?),
                };
                Ok(Some(
                    if request.attrs.is_some_and(|prior| prior.path == found.path) {
                        Found::Owned(found)
                    } else {
                        Found::Unowned(found)
                    },
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Called for creates and updates alike. Look at what exists, then
    /// change only what differs. It must be safe to run twice.
    async fn apply(&self, request: Apply<'_, File>) -> Result<FileAttrs> {
        let desired = attrs(request.props)?;
        let path = Path::new(&desired.path);
        let directory = path
            .parent()
            .ok_or_else(|| spelter::Error::invalid("expected a file name"))?;
        std::fs::create_dir_all(directory)?;
        if let Some(prior) = request.attrs {
            if prior.path != desired.path {
                bail!("the file's location changed since observation");
            }
            if std::fs::read(path).is_ok_and(|bytes| bytes == request.props.content.as_bytes()) {
                return Ok(desired);
            }
        }
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(request.props.content.as_bytes())?;
        file.as_file().sync_all()?;
        if request.attrs.is_some() {
            file.persist(path)?;
        } else {
            file.persist_noclobber(path)?;
        }
        Ok(desired)
    }

    /// A file that is already gone counts as deleted.
    async fn delete(&self, request: Delete<'_, File>) -> Result<()> {
        let path = address(&request.props.path)?;
        if request.attrs.is_some_and(|prior| prior.path != path) {
            bail!("the file's location changed since observation");
        }
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Optional. Everything about a file follows from its props, so the
    /// plan can show what depends on it before anything is written.
    async fn plan(&self, request: Planning<'_, File>) -> Result<Forecast<File>> {
        let forecast = request.forecast();
        Ok(match request.props {
            Some(props) => forecast.attrs(&attrs(props)?),
            None => forecast,
        })
    }
}

fn main() -> spelter::App {
    Stack::new("files").program(|cx| async move {
        // Each stage gets a directory of its own, so `dev` and `prod`
        // never write the same file.
        let directory = format!("target/files-example/{}", cx.stage());
        let greeting = cx.add(
            File::new("Greeting", format!("{directory}/greeting.txt"))
                .content(format!("Hello from the {} stage.\n", cx.stage())),
        );
        // An output of one resource as a prop of another: the index is
        // written after the greeting, and rewritten when it changes.
        let index = cx.add(
            File::new("Index", format!("{directory}/index.txt")).content(interpolate!(
                "{} ({} bytes)\n",
                greeting.path,
                greeting.bytes
            )),
        );
        Ok(outputs! { greeting: greeting.path, index: index.path })
    })
}
