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

    /// The tags of `repository`, none when it does not exist.
    pub async fn tags(&self, repository: &str) -> Result<Vec<String>> {
        let listed = self.request(Method::GET, self.at(repository, "tags/list")?);
        let listed = self.answer(listed).await?;
        if listed.status() == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !listed.status().is_success() {
            return Err(self.refusal(listed, repository).await);
        }
        let unreadable = || {
            Error::msg(format!(
                "the registry {} gave no list of the tags of {repository}",
                self.host()
            ))
        };
        let body = listed.bytes().await.map_err(|_| unreadable())?;
        let body: serde_json::Value = serde_json::from_slice(&body).map_err(|_| unreadable())?;
        match &body["tags"] {
            serde_json::Value::Null => Ok(Vec::new()),
            tags => serde_json::from_value(tags.clone()).map_err(|_| unreadable()),
        }
    }

    /// Deletes a manifest by its digest, or a tag. One that is gone already is
    /// no error.
    pub async fn delete(&self, repository: &str, reference: &str) -> Result<()> {
        let at = self.at(repository, &format!("manifests/{reference}"))?;
        let answer = self.answer(self.request(Method::DELETE, at)).await?;
        if answer.status().is_success() || answer.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(self.refusal(answer, repository).await)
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
            "the registry {} refused a request for {repository}, {status}{colon}{said}",
            self.host()
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use wiremock::{Mock, MockServer, Request, matchers::any};

    use super::*;
    use crate::{Architecture, testing::StandIn};

    async fn stand_in() -> (MockServer, Arc<Mutex<StandIn>>) {
        let server = MockServer::start().await;
        let stored = Arc::new(Mutex::new(StandIn::default()));
        let answering = stored.clone();
        Mock::given(any())
            .respond_with(move |request: &Request| answering.lock().unwrap().answer(request))
            .mount(&server)
            .await;
        (server, stored)
    }

    fn registry(url: &str, password: &str) -> Registry {
        let (name, password) = (StandIn::USERNAME, Secret::new(password.to_owned()));
        Registry::new(Client::new(), url, name, password).unwrap()
    }

    fn image(binary: &[u8]) -> Image {
        Image::pack(
            binary,
            (crate::Runs::Entrypoint, "/app"),
            None,
            Architecture::Amd64,
            true,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn an_image_arrives_whole_in_chunks_and_only_once() {
        let (server, stored) = stand_in().await;
        let registry = registry(&server.uri(), StandIn::PASSWORD);
        let image = image(b"binary");
        registry.push("team/echo", "one", &image).await.unwrap();
        {
            let stored = stored.lock().unwrap();
            for blob in &image.blobs {
                assert_eq!(stored.blobs[&blob.digest], blob.bytes);
            }
            assert_eq!(stored.tags["team/echo"]["one"], image.manifest.digest);
            assert!(image.blobs[1].bytes.len() > StandIn::CHUNK && stored.patches > 2);
        }
        registry.push("team/echo", "two", &image).await.unwrap();
        assert_eq!(stored.lock().unwrap().uploads(), image.blobs.len());
        assert_eq!(registry.tags("team/echo").await.unwrap(), ["one", "two"]);
    }

    #[tokio::test]
    async fn a_deleted_image_and_its_tag_are_gone_and_others_stay() {
        let (server, stored) = stand_in().await;
        let registry = registry(&server.uri(), StandIn::PASSWORD);
        assert!(registry.tags("team/echo").await.unwrap().is_empty());
        let (old, new) = (image(b"old"), image(b"new"));
        registry.push("team/echo", "old", &old).await.unwrap();
        registry.push("team/echo", "new", &new).await.unwrap();
        for reference in [old.manifest.digest.as_str(), "old", "old"] {
            registry.delete("team/echo", reference).await.unwrap();
        }
        assert_eq!(registry.tags("team/echo").await.unwrap(), ["new"]);
        assert!(
            stored
                .lock()
                .unwrap()
                .holds("team/echo", &new.manifest.digest)
        );
        assert!(
            !stored
                .lock()
                .unwrap()
                .holds("team/echo", &old.manifest.digest)
        );
    }

    #[tokio::test]
    async fn a_refusal_says_what_the_registry_said_and_not_the_password() {
        let (server, _) = stand_in().await;
        let registry = registry(&server.uri(), "canary-expired");
        let refused = registry.tags("team/echo").await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the registry 127.0.0.1 refused a request for team/echo, 401 Unauthorized: who are you?"
        );
    }

    #[test]
    fn an_upload_sent_to_another_host_gets_no_password() {
        let registry = registry("https://registry.example.com", StandIn::PASSWORD);
        let signed = |url: &str| {
            let request = registry.request(Method::PATCH, registry.join(url).unwrap());
            let request = request.build().unwrap();
            request.headers().contains_key("authorization")
        };
        assert!(signed("/v2/team/echo/blobs/uploads/1"));
        assert!(!signed("https://storage.example.net/uploads/1"));
    }
}
