use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, header};
use spelter::{Error, Result, Secret};

use crate::{Blob, Image};

/// An OCI registry that takes a name and a password.
pub struct Registry {
    client: Client,
    url: Url,
    username: String,
    password: Secret<String>,
}

impl Registry {
    /// `url` is its origin, such as `https://registry.example.com`.
    pub fn new(
        client: Client,
        url: &str,
        username: impl Into<String>,
        password: Secret<String>,
    ) -> Result<Self> {
        let url = Url::parse(url)
            .map_err(|error| Error::invalid(format!("the registry address {url}: {error}")))?;
        Ok(Registry {
            client,
            url,
            username: username.into(),
            password,
        })
    }

    /// [Uploads](https://github.com/opencontainers/distribution-spec/blob/v1.1.1/spec.md#push) what `repository` lacks of `image`, then names it `tag`.
    pub async fn push(&self, repository: &str, tag: &str, image: &Image) -> Result<()> {
        for blob in &image.blobs {
            self.upload(repository, blob).await?;
        }
        let manifest = &image.manifest;
        let request = self
            .request(
                Method::PUT,
                self.at(repository, &format!("manifests/{tag}"))?,
            )
            .header(header::CONTENT_TYPE, manifest.media)
            .body(manifest.bytes.clone());
        self.send(request, repository).await?;
        Ok(())
    }

    async fn upload(&self, repository: &str, blob: &Blob) -> Result<()> {
        let held = self.at(repository, &format!("blobs/{}", blob.digest))?;
        let held = self.answer(self.request(Method::HEAD, held)).await?;
        if held.status().is_success() {
            return Ok(());
        }
        if held.status() != StatusCode::NOT_FOUND {
            return Err(self.refusal(held, repository).await);
        }
        let open = self.request(Method::POST, self.at(repository, "blobs/uploads/")?);
        let opened = self
            .send(open.header(header::CONTENT_LENGTH, 0), repository)
            .await?;
        let mut session = self.session(&opened)?;
        // Cloudflare's registry takes at most this much in one request.
        // https://github.com/cloudflare/serverless-registry/blob/a73605d6d5587286eb9cfcb910148f7d1423f218/src/router.ts#L468-L472
        let most = opened.headers().get("oci-chunk-max-length");
        let most = most.and_then(|most| most.to_str().ok()?.parse().ok());
        let most = most.filter(|most| *most > 0).unwrap_or(usize::MAX);
        let mut start = 0;
        for chunk in blob.bytes.chunks(most) {
            let end = start + chunk.len();
            let request = self
                .request(Method::PATCH, session)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_RANGE, format!("{start}-{}", end - 1))
                .body(chunk.to_vec());
            session = self.session(&self.send(request, repository).await?)?;
            start = end;
        }
        session
            .query_pairs_mut()
            .append_pair("digest", &blob.digest);
        let close = self.request(Method::PUT, session);
        self.send(close.header(header::CONTENT_LENGTH, 0), repository)
            .await?;
        Ok(())
    }

    fn at(&self, repository: &str, path: &str) -> Result<Url> {
        self.join(&format!("/v2/{repository}/{path}"))
    }

    fn join(&self, location: &str) -> Result<Url> {
        self.url
            .join(location)
            .map_err(|error| Error::invalid(format!("the registry address {location}: {error}")))
    }

    fn session(&self, answer: &Response) -> Result<Url> {
        let location = answer.headers().get(header::LOCATION);
        let location = location.and_then(|location| location.to_str().ok());
        self.join(location.ok_or_else(|| {
            Error::msg(format!(
                "the registry {} did not say where to upload",
                self.host()
            ))
        })?)
    }

    fn host(&self) -> &str {
        self.url.host_str().unwrap_or_default()
    }

    fn request(&self, method: Method, url: Url) -> RequestBuilder {
        let ours = url.origin() == self.url.origin();
        let request = self.client.request(method, url);
        if ours {
            request.basic_auth(&self.username, Some(self.password.expose()))
        } else {
            request
        }
    }

    async fn answer(&self, request: RequestBuilder) -> Result<Response> {
        request.send().await.map_err(|error| {
            let error = error.without_url();
            Error::msg(format!(
                "could not reach the registry {}: {error}",
                self.host()
            ))
        })
    }

    async fn send(&self, request: RequestBuilder, repository: &str) -> Result<Response> {
        let answer = self.answer(request).await?;
        if answer.status().is_success() {
            Ok(answer)
        } else {
            Err(self.refusal(answer, repository).await)
        }
    }

    async fn refusal(&self, answer: Response, repository: &str) -> Error {
        let status = answer.status();
        let said: String = answer
            .text()
            .await
            .unwrap_or_default()
            .trim()
            .chars()
            .take(500)
            .collect();
        let colon = if said.is_empty() { "" } else { ": " };
        Error::msg(format!(
            "the registry {} refused a push to {repository}, {status}{colon}{said}",
            self.host()
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use base64::Engine;
    use spelter::Artifact;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

    use super::*;
    use crate::Architecture;

    const MOST: usize = 50_000;
    const PASSWORD: &str = "canary-registry-password";

    #[derive(Default)]
    struct Stored {
        blobs: BTreeMap<String, Vec<u8>>,
        uploads: Vec<Vec<u8>>,
        tags: BTreeMap<String, Vec<u8>>,
        patches: usize,
    }

    impl Stored {
        fn answer(&mut self, request: &Request) -> ResponseTemplate {
            let signed = base64::engine::general_purpose::STANDARD.encode(format!("v1:{PASSWORD}"));
            if request.headers.get("authorization").unwrap() != &format!("Basic {signed}") {
                return ResponseTemplate::new(401).set_body_string("who are you?");
            }
            let path = request.url.path().strip_prefix("/v2/team/echo/").unwrap();
            let at = |upload: usize, step: usize| {
                ResponseTemplate::new(202).insert_header(
                    "location",
                    format!("/v2/team/echo/blobs/uploads/{upload}?step={step}"),
                )
            };
            let upload = || {
                let upload = path.strip_prefix("blobs/uploads/").unwrap();
                upload.parse::<usize>().unwrap()
            };
            let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
            match request.method.as_str() {
                "HEAD" => {
                    let held = self
                        .blobs
                        .contains_key(path.strip_prefix("blobs/").unwrap());
                    ResponseTemplate::new(if held { 200 } else { 404 })
                }
                "POST" => {
                    self.uploads.push(Vec::new());
                    at(self.uploads.len() - 1, 0)
                        .insert_header("oci-chunk-max-length", MOST.to_string())
                }
                "PATCH" => {
                    let received = &mut self.uploads[upload()];
                    let start = received.len();
                    received.extend(&request.body);
                    assert!(request.body.len() <= MOST);
                    assert_eq!(
                        request.headers["content-range"],
                        format!("{start}-{}", received.len() - 1)
                    );
                    assert_eq!(query["step"], start.to_string());
                    self.patches += 1;
                    at(upload(), self.uploads[upload()].len())
                }
                "PUT" if path.starts_with("blobs/") => {
                    let received = self.uploads[upload()].clone();
                    assert_eq!(query["step"], received.len().to_string());
                    let digest = format!("sha256:{}", Artifact::content_digest(&received));
                    assert_eq!(query["digest"], digest);
                    self.blobs.insert(digest, received);
                    ResponseTemplate::new(201)
                }
                "PUT" => {
                    let tag = path.strip_prefix("manifests/").unwrap();
                    let manifest: serde_json::Value = request.body_json().unwrap();
                    assert_eq!(
                        request.headers["content-type"],
                        manifest["mediaType"].as_str().unwrap()
                    );
                    let layers = manifest["layers"].as_array().unwrap();
                    for blob in layers.iter().chain([&manifest["config"]]) {
                        assert!(self.blobs.contains_key(blob["digest"].as_str().unwrap()));
                    }
                    self.tags.insert(tag.to_owned(), request.body.clone());
                    ResponseTemplate::new(201)
                }
                method => panic!("unexpected {method} {path}"),
            }
        }
    }

    async fn stand_in() -> (MockServer, Arc<Mutex<Stored>>) {
        let server = MockServer::start().await;
        let stored = Arc::new(Mutex::new(Stored::default()));
        let answering = stored.clone();
        Mock::given(any())
            .respond_with(move |request: &Request| answering.lock().unwrap().answer(request))
            .mount(&server)
            .await;
        (server, stored)
    }

    fn registry(url: &str, password: &str) -> Registry {
        Registry::new(Client::new(), url, "v1", Secret::new(password.to_owned())).unwrap()
    }

    #[tokio::test]
    async fn an_image_arrives_whole_in_chunks_and_only_once() {
        let (server, stored) = stand_in().await;
        let registry = registry(&server.uri(), PASSWORD);
        let image = Image::pack(b"binary", "/app", None, Architecture::Amd64, true).unwrap();
        registry.push("team/echo", "one", &image).await.unwrap();
        {
            let stored = stored.lock().unwrap();
            for blob in &image.blobs {
                assert_eq!(stored.blobs[&blob.digest], blob.bytes);
            }
            assert_eq!(stored.tags["one"], image.manifest.bytes);
            assert!(image.blobs[1].bytes.len() > MOST && stored.patches > 2);
        }
        registry.push("team/echo", "two", &image).await.unwrap();
        let stored = stored.lock().unwrap();
        assert_eq!(stored.uploads.len(), image.blobs.len());
        assert_eq!(stored.tags["two"], stored.tags["one"]);
    }

    #[tokio::test]
    async fn a_refusal_says_what_the_registry_said_and_not_the_password() {
        let (server, _) = stand_in().await;
        let mut image = Image::pack(b"binary", "/app", None, Architecture::Amd64, true).unwrap();
        image.blobs.clear();
        let refused = registry(&server.uri(), "canary-expired")
            .push("team/echo", "one", &image)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            refused,
            "the registry 127.0.0.1 refused a push to team/echo, 401 Unauthorized: who are you?"
        );
    }

    #[test]
    fn an_upload_sent_to_another_host_gets_no_password() {
        let registry = registry("https://registry.example.com", PASSWORD);
        let signed = |url: &str| {
            let request = registry.request(Method::PATCH, registry.join(url).unwrap());
            let request = request.build().unwrap();
            request.headers().contains_key("authorization")
        };
        assert!(signed("/v2/team/echo/blobs/uploads/1"));
        assert!(!signed("https://storage.example.net/uploads/1"));
    }
}
