use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use spelter::{Error, Result};
use tokio::sync::OnceCell;

/// Cloudflare's REST API, or local Wrangler. Credentials stay on the provider,
/// never in props or state.
#[derive(Clone, Default)]
pub struct Cloudflare {
    api: Arc<OnceCell<Api>>,
    wrangler: bool,
    token_env: Option<String>,
    local: bool,
    account: Option<String>,
    pub(super) publication: Option<Arc<std::sync::OnceLock<super::Permit>>>,
}

impl Cloudflare {
    /// Stand every resource in for itself in local Wrangler, as `cargo spelter
    /// dev` does. Nothing reaches Cloudflare.
    pub fn local() -> Self {
        Self {
            local: true,
            ..Self::default()
        }
    }

    /// True for [`Cloudflare::local`].
    pub fn is_local(&self) -> bool {
        self.local
    }

    /// Without it, the provider reads `CLOUDFLARE_ACCOUNT_ID`.
    pub fn account(mut self, id: impl Into<String>) -> Self {
        self.account = Some(id.into());
        self
    }

    pub(crate) fn account_id(&self) -> Result<String> {
        match &self.account {
            Some(id) => {
                super::validate_id(id)?;
                Ok(id.clone())
            }
            None => super::selected_account(),
        }
    }

    /// Use the current Wrangler login if `CLOUDFLARE_API_TOKEN` is unset.
    /// Wrangler runs only on the first request to Cloudflare.
    pub fn with_wrangler() -> Self {
        Self {
            wrangler: true,
            ..Self::default()
        }
    }

    /// Read the token from this environment variable, for one named client. It
    /// never falls back to another token or a Wrangler login.
    pub fn with_token_env(name: impl Into<String>) -> Self {
        Self {
            token_env: Some(name.into()),
            ..Self::default()
        }
    }

    /// Check a token using the account or user verification endpoint.
    /// An active token does not imply [access to a particular Worker or zone](https://developers.cloudflare.com/fundamentals/api/how-to/create-via-api/#permission-groups).
    pub async fn verify_token(&self, account: Option<&str>) -> Result<spelter::AuthIdentity> {
        #[derive(Deserialize)]
        struct Verification {
            id: String,
            status: String,
        }
        let path = if let Some(account) = account {
            super::validate_id(account)?;
            format!("/accounts/{account}/tokens/verify")
        } else {
            "/user/tokens/verify".to_owned()
        };
        let result: Verification = self.api().await?.get(&path).await?;
        super::validate_id(&result.id)?;
        if result.status != "active" {
            return Err(Error::invalid("the Cloudflare token is not active"));
        }
        Ok(spelter::AuthIdentity {
            principal: format!("token:{}", result.id),
            destination: account.map(|id| format!("cloudflare:{id}")),
        })
    }

    async fn token(&self) -> Result<String> {
        let variable = self.token_env.as_deref().unwrap_or("CLOUDFLARE_API_TOKEN");
        if let Ok(token) = std::env::var(variable)
            && !token.trim().is_empty()
        {
            return Ok(token);
        }
        if !self.wrangler {
            return Err(Error::invalid(format!(
                "the Cloudflare API token is not set. Set {variable} to a token for the account"
            )));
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
        .map_err(crate::dev::wrangler_error)?;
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

    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn mock(base: String) -> Self {
        Self {
            api: Arc::new(OnceCell::new_with(Some(
                Api::new(base, "test-credential".to_owned()).unwrap(),
            ))),
            wrangler: false,
            token_env: None,
            local: false,
            account: None,
            publication: None,
        }
    }
}

fn login(scopes: &[String]) -> Result<()> {
    if spelter::profile().is_some()
        || std::env::var("CLOUDFLARE_API_TOKEN").is_ok_and(|s| !s.trim().is_empty())
    {
        return Err(Error::invalid(
            "omit --profile and unset CLOUDFLARE_API_TOKEN before signing into Wrangler",
        ));
    }
    // Omitting --scopes requests all default scopes. An empty --scopes just lists them.
    // https://developers.cloudflare.com/workers/wrangler/commands/general/#login
    // https://github.com/cloudflare/workers-sdk/blob/b1ced56e11378efe3742c6eb51f96e70d572f0a4/packages/wrangler/src/user/commands.ts#L145-L167
    if scopes.is_empty()
        || scopes.iter().any(|scope| {
            scope.is_empty()
                || scope.starts_with('-')
                || !scope
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || b":._-".contains(&ch))
        })
    {
        return Err(Error::invalid(
            "choose explicit Wrangler permissions with --scope NAME (repeatable). See wrangler login --scopes-list",
        ));
    }
    let mut command = std::process::Command::new("wrangler");
    spelter::tool_environment(&mut command);
    spelter::login_environment(&mut command);
    let status = command
        .env("WRANGLER_SEND_METRICS", "false")
        .args(["login", "--scopes"])
        .args(scopes)
        .status()
        .map_err(crate::dev::wrangler_error)?;
    if !status.success() {
        return Err(Error::msg("Wrangler login failed"));
    }
    Ok(())
}

spelter::contribute!(spelter::AuthProvider {
    name: "cloudflare",
    environment: &["CLOUDFLARE_API_TOKEN", "CLOUDFLARE_ACCOUNT_ID"],
    setup: "Set CLOUDFLARE_API_TOKEN. For an account token also set CLOUDFLARE_ACCOUNT_ID. Omit --profile.",
    profiles: None,
    login: Some(login),
    status: || Box::pin(async {
        if spelter::profile().is_some() {
            return Err(Error::invalid("Cloudflare uses API tokens"));
        }
        let cloud = Cloudflare::default();
        if let Ok(account) = std::env::var("CLOUDFLARE_ACCOUNT_ID") {
            super::validate_id(&account)?;
            if let Ok(identity) = cloud.verify_token(Some(&account)).await {
                return Ok(identity);
            }
        }
        cloud.verify_token(None).await
    }),
});

type PassCache = Mutex<(u64, BTreeMap<String, Arc<OnceCell<(Value, Value)>>>)>;

pub(crate) struct Api {
    http: Client,
    pub(super) base: String,
    token: String,
    cache: PassCache,
    /// What this deploy wrote, by kind, address and instance, to the ID.
    wrote: Mutex<BTreeMap<String, String>>,
}

pub(crate) fn written_key(kind: &str, address: &str, instance: &str) -> String {
    format!("{kind}/{address}/{instance}")
}

impl Api {
    pub(super) fn new(base: String, token: String) -> Result<Self> {
        let http = Client::builder()
            .user_agent(concat!("spelter-cloudflare/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            http,
            base,
            token,
            cache: Mutex::default(),
            wrote: Mutex::default(),
        })
    }

    pub(super) fn wrote(&self, key: String, id: &str) {
        let mut wrote = self.wrote.lock().unwrap_or_else(|e| e.into_inner());
        wrote.insert(key, id.to_owned());
    }

    pub(super) fn written(&self, key: &str) -> Option<String> {
        let wrote = self.wrote.lock().unwrap_or_else(|e| e.into_inner());
        wrote.get(key).cloned()
    }

    pub(super) fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.bearer(method, path, &self.token)
    }

    pub(super) fn bearer(&self, method: Method, path: &str, token: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token)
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

    /// The API reference shows a `result` for [R2 bucket deletion](https://developers.cloudflare.com/api/r2/buckets/methods/delete/) and
    /// none for [queue consumer deletion](https://developers.cloudflare.com/api/queues/consumers/methods/delete/).
    pub(super) async fn delete(&self, path: &str) -> Result<()> {
        let _: Value = self.send(self.request(Method::DELETE, path)).await?;
        Ok(())
    }

    pub(super) async fn send<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        Ok(self.send_listing(request).await?.0)
    }

    pub(super) async fn send_listing<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
    ) -> Result<(T, Value)> {
        let built = request.build()?;
        let path = built.url().path().to_owned();
        let (result, info) = match (built.method(), spelter::pass_id(), cache_prefix(&path)) {
            (&Method::GET, Some(pass), Some((_, true))) => {
                let cell = {
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if cache.0 != pass {
                        *cache = (pass, BTreeMap::new());
                    }
                    cache
                        .1
                        .entry(built.url().as_str().to_owned())
                        .or_default()
                        .clone()
                };
                cell.get_or_try_init(|| self.send_raw(built)).await?.clone()
            }
            (method, _, Some((prefix, _))) if *method != Method::GET => {
                let prefix = prefix.to_owned();
                self.evict(&prefix);
                let outcome = self.send_raw(built).await;
                self.evict(&prefix);
                outcome?
            }
            _ => self.send_raw(built).await?,
        };
        serde_json::from_value(result)
            .map(|result| (result, info))
            .map_err(|_| Error::msg(format!("unexpected Cloudflare response for {path}")))
    }

    fn evict(&self, prefix: &str) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .retain(|url, _| !url.contains(prefix));
    }

    pub(super) async fn send_or_refused(
        &self,
        request: RequestBuilder,
        code: u64,
    ) -> Result<std::result::Result<Value, Vec<Value>>> {
        let request = request.build()?;
        let path = request.url().path().to_owned();
        let (status, mut envelope) = self.answer(request).await?;
        if !status.is_success() && envelope["errors"][0]["code"] == code {
            return Ok(Err(serde_json::from_value(envelope["errors"].take())?));
        }
        Ok(Ok(interpret(&path, status, envelope)?.0))
    }

    pub(super) async fn found(&self, path: &str, missing: &[(u16, u64)]) -> Result<Option<Value>> {
        let (status, envelope) = self
            .answer(self.request(Method::GET, path).build()?)
            .await?;
        let code = envelope["errors"][0]["code"].as_u64().unwrap_or_default();
        if status == StatusCode::NOT_FOUND || missing.contains(&(status.as_u16(), code)) {
            return Ok(None);
        }
        Ok(Some(interpret(path, status, envelope)?.0))
    }

    pub(super) async fn listing_unless(
        &self,
        request: RequestBuilder,
        gone: &[(u16, u64)],
    ) -> Result<Option<(Value, Value)>> {
        let request = request.build()?;
        let path = request.url().path().to_owned();
        let (status, envelope) = self.answer(request).await?;
        let code = envelope["errors"][0]["code"].as_u64().unwrap_or_default();
        if gone.contains(&(status.as_u16(), code)) {
            return Ok(None);
        }
        interpret(&path, status, envelope).map(Some)
    }

    async fn answer(&self, request: reqwest::Request) -> Result<(StatusCode, Value)> {
        let response = self.http.execute(request).await?;
        Ok((response.status(), response.json().await.unwrap_or_default()))
    }

    async fn send_raw(&self, request: reqwest::Request) -> Result<(Value, Value)> {
        let path = request.url().path().to_owned();
        let (status, envelope) = self.answer(request).await?;
        interpret(&path, status, envelope)
    }
}

fn interpret(path: &str, status: StatusCode, mut envelope: Value) -> Result<(Value, Value)> {
    if status == StatusCode::NO_CONTENT || (status.is_success() && envelope.is_null()) {
        return Ok((Value::Null, Value::Null));
    }
    if status.is_success() && envelope["success"] == true {
        let result = envelope
            .get_mut("result")
            .map(Value::take)
            .unwrap_or(Value::Null);
        let info = envelope
            .get_mut("result_info")
            .map(Value::take)
            .unwrap_or(Value::Null);
        return Ok((result, info));
    }
    let code = envelope["errors"][0]["code"].as_u64().unwrap_or_default();
    let message = match code {
        10042 => "R2 is not enabled for this Cloudflare account. Enable R2 in the Cloudflare dashboard, then run this again".to_owned(),
        _ => format!("Cloudflare {path} returned {status} (code {code})"),
    };
    Err(match (status, code) {
        (StatusCode::NOT_FOUND, 10007) => Error::not_found(message),
        (StatusCode::TOO_MANY_REQUESTS, _) => Error::not_ready(message),
        (StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED, _) => Error::conflict(message),
        _ => Error::msg(message),
    })
}

fn cache_prefix(path: &str) -> Option<(&str, bool)> {
    let rest = path.find("/accounts/").map(|i| i + 10)?;
    let base = rest + path[rest..].find('/')? + 1;
    let tail = &path[base..];
    [
        "workers/subdomain",
        "storage/kv/namespaces",
        "r2/buckets",
        "queues",
        "d1/database",
        "vectorize/v2/indexes",
    ]
    .into_iter()
    .find_map(|kind| {
        let exact = tail == kind;
        let sub = tail.starts_with(kind) && tail.as_bytes().get(kind.len()) == Some(&b'/');
        (exact || sub).then(|| (&path[..base + kind.len()], exact))
    })
}

#[tokio::test]
async fn an_account_without_r2_is_told_to_enable_it() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::any())
        .respond_with(
            wiremock::ResponseTemplate::new(403)
                .set_body_json(serde_json::json!({"success": false, "errors": [{"code": 10042}]})),
        )
        .mount(&server)
        .await;
    let api = Api::new(server.uri(), "t".to_owned()).unwrap();
    let error = api.get::<Value>("/accounts/a/r2/buckets").await;
    let error = error.unwrap_err().to_string();
    assert!(error.starts_with("R2 is not enabled"), "{error}");
}

#[test]
fn a_write_to_anything_under_a_cached_list_evicts_the_list() {
    for path in [
        "/client/v4/accounts/a/r2/buckets/query",
        "/client/v4/accounts/a/vectorize/v2/indexes/query",
        "/client/v4/accounts/a/d1/database/u/query",
    ] {
        assert!(matches!(cache_prefix(path), Some((_, false))), "{path}");
    }
}
