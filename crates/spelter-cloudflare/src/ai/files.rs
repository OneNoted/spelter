use std::marker::PhantomData;

use serde::{Deserialize, Serialize};
use spelter::prelude::*;
use spelter::{Bindings, Error, Grant};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use super::search::{Instance, bound, grant, resolve};
use super::{SearchInstance, encode};
use crate::worker::{Env, Worker};

/// The capability to fill the AI Search instance `S` with files: to upload,
/// list and delete them.
///
/// The binding is the whole instance, as for [`Search`](super::Search). A
/// search finds a file some minutes after its upload.
pub struct Files<S> {
    backend: Backend,
    declared: PhantomData<fn() -> S>,
}

enum Backend {
    Cloudflare(Instance),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(Kept),
}

#[cfg(all(feature = "testing", not(spelter_function)))]
type Kept = std::sync::Mutex<Vec<(IndexedFile, Vec<u8>)>>;

/// A file of an AI Search instance.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct IndexedFile {
    pub id: String,
    /// The name it was uploaded under, or a page's address.
    pub key: String,
    /// `queued`, `running`, `completed`, `error`, `skipped` or `outdated`.
    /// Only a `completed` file is found by a search.
    pub status: String,
}

impl<S> Bindings<Worker> for Files<S>
where
    S: Declare<Resource = SearchInstance> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Worker, String>> {
        Ok(grant::<S>(cx, "Cloudflare.AiSearch.Files", "fill"))
    }

    async fn connect(name: String, env: &Env) -> Result<Self> {
        Ok(Files {
            backend: Backend::Cloudflare(bound(&name, env)?),
            declared: PhantomData,
        })
    }
}

#[wasm_bindgen]
extern "C" {
    type Items;
    #[wasm_bindgen(structural, method, catch)]
    fn upload(
        this: &Items,
        name: &str,
        content: &Content,
        options: JsValue,
    ) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch)]
    fn list(
        this: &Items,
        input: JsValue,
    ) -> std::result::Result<::worker::js_sys::Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch)]
    fn delete(this: &Items, id: &str) -> std::result::Result<::worker::js_sys::Promise, JsValue>;

    #[wasm_bindgen(js_name = Blob)]
    type Content;
    #[wasm_bindgen(constructor, js_class = "Blob", catch)]
    fn new(parts: &::worker::js_sys::Array) -> std::result::Result<Content, JsValue>;
}

fn items(instance: &Instance) -> Result<Items> {
    let items = ::worker::js_sys::Reflect::get(instance, &"items".into());
    Ok(crate::js(items)?.unchecked_into())
}

#[cfg(all(feature = "testing", not(spelter_function)))]
fn locked(files: &Kept) -> std::sync::MutexGuard<'_, Vec<(IndexedFile, Vec<u8>)>> {
    files
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn listed(items: &Items, search: Option<&str>) -> Result<Vec<IndexedFile>> {
    const PER_PAGE: usize = 50;
    #[derive(Serialize)]
    struct Asked<'a> {
        page: usize,
        per_page: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        search: Option<&'a str>,
    }
    #[derive(Deserialize)]
    struct Page {
        result: Vec<IndexedFile>,
    }
    let mut all = Vec::new();
    for page in 1.. {
        let asked = encode(Asked {
            page,
            per_page: PER_PAGE,
            search,
        })?;
        let found = resolve(crate::js(items.list(asked))?).await?;
        let found: Page = serde_wasm_bindgen::from_value(found)?;
        let last = found.result.len() < PER_PAGE;
        all.extend(found.result);
        if last {
            break;
        }
    }
    Ok(all)
}

impl<S> Files<S> {
    /// No files yet, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn memory() -> Self {
        Files {
            backend: Backend::Memory(Default::default()),
            declared: PhantomData,
        }
    }

    /// Queue a file for the index under `key`, at most 128 characters, whose
    /// ending says [what kind it is](https://developers.cloudflare.com/ai-search/configuration/data-source/#supported-file-types).
    /// It replaces a file that is there under the same key.
    pub async fn upload(&self, key: &str, content: impl AsRef<[u8]>) -> Result<()> {
        self.upload_with(key, content, &[]).await
    }

    /// [`upload`](Files::upload) with values for the instance's
    /// [`metadata`](SearchInstance::metadata) fields.
    pub async fn upload_with(
        &self,
        key: &str,
        content: impl AsRef<[u8]>,
        metadata: &[(&str, &str)],
    ) -> Result<()> {
        if key.is_empty() || key.chars().count() > 128 {
            return Err(Error::invalid("a file's key has 1 to 128 characters"));
        }
        match &self.backend {
            Backend::Cloudflare(instance) => {
                #[derive(Serialize)]
                struct Options<'a> {
                    metadata: std::collections::BTreeMap<&'a str, &'a str>,
                }
                let metadata = metadata.iter().copied().collect();
                let bytes = ::worker::js_sys::Uint8Array::from(content.as_ref());
                let content = crate::js(Content::new(&::worker::js_sys::Array::of1(&bytes)))?;
                let options = encode(Options { metadata })?;
                let sent = crate::js(items(instance)?.upload(key, &content, options))?;
                resolve(sent).await.map(drop)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(files) => {
                let mut files = locked(files);
                files.retain(|(file, _)| file.key != key);
                let file = IndexedFile {
                    id: key.to_owned(),
                    key: key.to_owned(),
                    status: "completed".to_owned(),
                };
                files.push((file, content.as_ref().to_vec()));
                Ok(())
            }
        }
    }

    /// Every file and page of the instance.
    pub async fn list(&self) -> Result<Vec<IndexedFile>> {
        match &self.backend {
            Backend::Cloudflare(instance) => listed(&items(instance)?, None).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(files) => {
                let files = locked(files);
                Ok(files.iter().map(|(file, _)| file.clone()).collect())
            }
        }
    }

    /// Delete the file `key` and what the index holds of it. `false` if the
    /// instance lists none, which it can still do for a moment after a delete.
    pub async fn delete(&self, key: &str) -> Result<bool> {
        match &self.backend {
            Backend::Cloudflare(instance) => {
                let items = items(instance)?;
                let mut found = listed(&items, Some(key)).await?;
                found.retain(|file| file.key == key);
                for file in &found {
                    resolve(crate::js(items.delete(&file.id))?).await?;
                }
                Ok(!found.is_empty())
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(files) => {
                let mut files = locked(files);
                let before = files.len();
                files.retain(|(file, _)| file.key != key);
                Ok(files.len() < before)
            }
        }
    }

    /// What was uploaded as `key` in a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn uploaded(&self, key: &str) -> Option<Vec<u8>> {
        let Backend::Memory(files) = &self.backend else {
            return None;
        };
        let files = locked(files);
        let found = files.iter().find(|(file, _)| file.key == key);
        found.map(|(_, content)| content.clone())
    }
}

#[cfg(all(test, not(spelter_function)))]
mod tests {
    use super::*;

    spelter::declare! {
        pub Help: SearchInstance = SearchInstance::new("Help");
    }

    #[tokio::test]
    async fn files_in_memory_act_as_uploaded_ones() {
        let files = Files::<Help>::memory();
        files.upload("seats.md", "A seat.").await.unwrap();
        files.upload("seats.md", "Another.").await.unwrap();
        assert_eq!(files.uploaded("seats.md").unwrap(), b"Another.");
        let listed = files.list().await.unwrap();
        assert_eq!((listed.len(), listed[0].key.as_str()), (1, "seats.md"));
        assert!(files.delete("seats.md").await.unwrap());
        assert!(!files.delete("seats.md").await.unwrap());
        let team = &[("team", "desk")];
        files.upload_with("seats.md", [0, 1], team).await.unwrap();
        assert_eq!(files.uploaded("seats.md").unwrap(), [0, 1]);
        for key in [String::new(), "a".repeat(129)] {
            files.upload(&key, "").await.unwrap_err();
        }
    }
}
