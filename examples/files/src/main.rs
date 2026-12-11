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
//! attributes, and a provider with `reconcile` and `delete`.

use std::path::Path;
use std::process::ExitCode;

use spelter::prelude::*;
use spelter::{Delete, Provider, Reconcile};

/// 1. The props: what you ask for.
#[spelter::resource("Example.File", attrs = FileAttrs, provider = Files)]
pub struct File {
    /// Where the file goes. Changing it replaces the file: the new one is
    /// written, then the old one is deleted.
    #[prop(required, immutable)]
    pub path: Input<String>,
    /// What the file contains.
    pub content: Input<String>,
}

/// 2. The attributes: what you get back once it exists.
#[spelter::attrs]
pub struct FileAttrs {
    /// The absolute path of the file.
    pub path: String,
    /// The size of the file in bytes.
    pub bytes: u64,
}

/// 3. The provider: how to make the world match the props. A real one
///    would hold an API client. A stack must be given one before it can
///    declare a `File`; leaving it out is a compile error.
#[derive(Clone)]
pub struct Files;

spelter::provider_set!(Files: File);

impl Provider<File> for Files {
    /// Called for creates and updates alike. Look at what exists, then
    /// change only what differs. It must be safe to run twice.
    async fn reconcile(&self, request: Reconcile<'_, File>) -> Result<FileAttrs> {
        let path = Path::new(request.news.path.as_str());
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let existing = std::fs::read_to_string(path).ok();
        if existing.as_deref() != Some(request.news.content.as_str()) {
            std::fs::write(path, request.news.content.as_bytes())?;
        }
        Ok(FileAttrs {
            path: std::path::absolute(path)?.to_string_lossy().into_owned(),
            bytes: request.news.content.len() as u64,
        })
    }

    /// A file that is already gone counts as deleted.
    async fn delete(&self, request: Delete<'_, File>) -> Result<()> {
        match std::fs::remove_file(&request.output.path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

fn main() -> ExitCode {
    Stack::new("files")
        .providers(Files)
        .program(|cx| async move {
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
        .main()
}
