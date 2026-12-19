use std::{collections::BTreeMap, path::Path};

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Method,
    multipart::{Form, Part},
};
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{Artifact, Error, Result};

use super::{Service, api::Api};

pub(super) fn modules(bundle: &Artifact) -> Result<Form> {
    let mut files = bundle.read_dir()?;
    let mut form = Form::new();
    for (name, mime) in [
        ("index.js", "application/javascript+module"),
        ("index_bg.wasm", "application/wasm"),
    ] {
        let bytes = files
            .remove(Path::new(name))
            .ok_or_else(|| Error::invalid(format!("worker-build output is missing {name}")))?;
        form = form.part(name, Part::bytes(bytes).file_name(name).mime_str(mime)?);
    }
    Ok(form)
}

struct File {
    base64: String,
    mime: String,
}

#[derive(Default)]
pub(super) struct Assets {
    manifest: BTreeMap<String, Value>,
    files: BTreeMap<String, File>,
}

#[derive(Deserialize)]
struct Session {
    jwt: String,
    buckets: Vec<Vec<String>>,
}

impl Assets {
    pub(super) fn read(dir: &Artifact) -> Result<Self> {
        let mut assets = Self::default();
        for (path, bytes) in dir.read_dir()? {
            let relative = path
                .to_str()
                .ok_or_else(|| Error::invalid("asset path must be UTF-8"))?;
            if relative.contains('\\')
                || relative.split('/').any(|p| p.starts_with('.'))
                || matches!(relative, "_headers" | "_redirects" | "_worker.js")
            {
                return Err(Error::invalid(format!(
                    "refusing to publish special asset {relative:?}"
                )));
            }
            // Wrangler uses the first 128 bits of BLAKE3(base64 + extension).
            // https://github.com/cloudflare/workers-sdk/blob/b1ced56e11378efe3742c6eb51f96e70d572f0a4/packages/deploy-helpers/src/deploy/helpers/hash.ts#L5-L13
            let base64 = STANDARD.encode(&bytes);
            let extension = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let hash = blake3::Hasher::new()
                .update(base64.as_bytes())
                .update(extension.as_bytes())
                .finalize()
                .to_hex()[..32]
                .to_owned();
            let mime = mime_guess::from_path(&path)
                .first_or_octet_stream()
                .to_string();
            assets.manifest.insert(
                format!("/{relative}"),
                json!({"size":bytes.len(),"hash":hash}),
            );
            assets.files.insert(hash, File { base64, mime });
        }
        Ok(assets)
    }

    pub(super) async fn upload(mut self, api: &Api, service: &Service) -> Result<String> {
        let url = format!("{}/assets-upload-session", service.path());
        let session: Session = api
            .send(
                api.request(Method::POST, &url)
                    .json(&json!({"manifest": self.manifest})),
            )
            .await?;
        if session.buckets.is_empty() {
            return Ok(session.jwt);
        }
        let mut completion = None;
        for bucket in session.buckets {
            let mut form = Form::new();
            for hash in bucket {
                let file = self
                    .files
                    .remove(&hash)
                    .ok_or_else(|| Error::invalid("Cloudflare requested an unknown asset"))?;
                let part = Part::text(file.base64)
                    .file_name(hash.clone())
                    .mime_str(&file.mime)?;
                form = form.part(hash, part);
            }
            let response: Value = api
                .send(
                    api.upload(&service.account_id, &session.jwt)
                        .multipart(form),
                )
                .await?;
            if let Some(jwt) = response["jwt"].as_str() {
                completion = Some(jwt.to_owned());
            }
        }
        completion.ok_or_else(|| Error::msg("Cloudflare did not confirm the asset upload"))
    }
}
