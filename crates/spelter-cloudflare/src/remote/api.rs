use std::{sync::Arc, time::Duration};

use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use spelter::{Error, Result};
use tokio::sync::OnceCell;

/// Cloudflare's Workers API. Credentials stay on the provider, never in props or state.
#[derive(Clone, Default)]
pub struct Cloudflare {
    api: Arc<OnceCell<Api>>,
    wrangler: bool,
    pub(super) publication: Option<Arc<std::sync::OnceLock<super::Permit>>>,
}

impl Cloudflare {
    /// Use the current Wrangler login if CLOUDFLARE_API_TOKEN is unset.
    /// The CLI is invoked only on the first request to Cloudflare.
    pub fn with_wrangler() -> Self {
        Self {
            wrangler: true,
            ..Self::default()
        }
    }

    async fn token(&self) -> Result<String> {
        if let Ok(token) = std::env::var("CLOUDFLARE_API_TOKEN")
            && !token.trim().is_empty()
        {
            return Ok(token);
        }
        if !self.wrangler {
            return Err(Error::invalid(
                "set CLOUDFLARE_API_TOKEN to manage Cloudflare Workers",
            ));
        }
        #[derive(Deserialize)]
        struct Login {
            token: String,
        }
        let output = tokio::task::spawn_blocking(|| {
            std::process::Command::new("wrangler")
                .args(["auth", "token", "--json"])
                .env("WRANGLER_SEND_METRICS", "false")
                .env("WRANGLER_HIDE_BANNER", "true")
                .output()
        })
        .await?
        .map_err(|_| Error::invalid("install Wrangler or set CLOUDFLARE_API_TOKEN"))?;
        if output.status.success()
            && let Ok(Login { token }) = serde_json::from_slice(&output.stdout)
            && !token.trim().is_empty()
        {
            return Ok(token);
        }
        Err(Error::invalid(
            "run wrangler login or set CLOUDFLARE_API_TOKEN",
        ))
    }

    pub(super) async fn api(&self) -> Result<&Api> {
        self.api
            .get_or_try_init(|| async {
                Api::new(
                    "https://api.cloudflare.com/client/v4".to_owned(),
                    self.token().await?,
                )
            })
            .await
    }

    #[cfg(test)]
    pub(super) fn mock(base: String) -> Self {
        Self {
            api: Arc::new(OnceCell::new_with(Some(
                Api::new(base, "test-credential".to_owned()).unwrap(),
            ))),
            wrangler: false,
            publication: None,
        }
    }
}

pub(super) struct Api {
    http: Client,
    base: String,
    token: String,
}

impl Api {
    pub(super) fn new(base: String, token: String) -> Result<Self> {
        let http = Client::builder()
            .user_agent(concat!("spelter-cloudflare/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self { http, base, token })
    }

    pub(super) fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
    }

    pub(super) fn upload(&self, account: &str, jwt: &str) -> RequestBuilder {
        self.http
            .post(format!(
                "{}/accounts/{account}/workers/assets/upload?base64=true",
                self.base
            ))
            .bearer_auth(jwt)
    }

    pub(super) async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.send(self.request(Method::GET, path)).await
    }

    pub(super) async fn send<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        let response = request.send().await?;
        let status = response.status();
        let path = response.url().path().to_owned();
        if status == StatusCode::NO_CONTENT {
            return Ok(serde_json::from_value(Value::Null)?);
        }
        let mut envelope: Value = response.json().await.unwrap_or_default();
        if status.is_success() && envelope["success"] == true && envelope.get("result").is_some() {
            return serde_json::from_value(envelope["result"].take())
                .map_err(|_| Error::msg(format!("unexpected Cloudflare response for {path}")));
        }
        // Error messages from uploads can include user code or binding values.
        let code = envelope["errors"][0]["code"].as_u64().unwrap_or_default();
        let message = format!("Cloudflare {path} returned {status} (code {code})");
        Err(match (status, code) {
            (StatusCode::NOT_FOUND, 10007) => Error::not_found(message),
            (StatusCode::TOO_MANY_REQUESTS, _) => Error::not_ready(message),
            (StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED, _) => Error::conflict(message),
            _ => Error::msg(message),
        })
    }
}
