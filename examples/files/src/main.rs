#[cfg(feature = "postgres")]
use spelter_postgres as _;

use std::io::Write;
use std::path::Path;

use spelter::prelude::*;
use spelter::{Apply, Delete, Forecast, Found, Observe, Planning, Provider};

#[spelter::resource("Example.File", attrs = FileAttrs, provider = Files)]
pub struct File {
    #[prop(required, immutable)]
    pub path: String,
    pub content: String,
}

#[spelter::attrs]
pub struct FileAttrs {
    pub path: String,
    pub bytes: u64,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Clone, Default)]
pub struct Files;

spelter::manages!(Files: File);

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

    async fn observe(&self, request: Observe<'_, File>) -> Result<Option<Found<FileAttrs>>> {
        let path = Path::new(&request.props.path);
        match std::fs::metadata(path) {
            Ok(metadata) => {
                let found = FileAttrs {
                    path: self.physical_key(request.identity, request.props)?,
                    bytes: metadata.len(),
                    sha256: spelter::Artifact::content_digest(&std::fs::read(path)?),
                };
                let recorded = match request.attrs {
                    Some(prior) if prior.path == found.path => spelter::AsRecorded::Same,
                    _ => spelter::AsRecorded::Unknown,
                };
                let evidence = spelter::Evidence {
                    recorded,
                    ..spelter::Evidence::default()
                };
                Ok(Some(Found::new(found, evidence)))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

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
        let directory = format!("target/files-example/{}", cx.stage());
        let greeting = cx.add(
            File::new("Greeting", format!("{directory}/greeting.txt"))
                .content(format!("Hello from the {} stage.\n", cx.stage())),
        );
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
