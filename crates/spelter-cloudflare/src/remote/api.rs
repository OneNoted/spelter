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

use super::sign_in::{SignedIn, Signer};

const BASE: &str = "https://api.cloudflare.com/client/v4";

type SignIn = Arc<dyn Fn() -> Result<SignedIn> + Send + Sync>;

/// Cloudflare's REST API, or local Wrangler. It signs in with the API token in
/// `CLOUDFLARE_API_TOKEN`, else with the Wrangler login. Credentials stay on
/// the provider, never in props or state.
#[derive(Clone, Default)]
pub struct Cloudflare {
    api: Arc<std::sync::OnceLock<Api>>,
    signing: Arc<Mutex<()>>,
    found: Arc<std::sync::OnceLock<String>>,
    token_env: Option<String>,
    local: bool,
    account: Option<String>,
    pub(super) publication: Option<Arc<std::sync::OnceLock<super::Permit>>>,
    #[cfg(test)]
    stand_in: Option<(String, SignIn)>,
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

    /// Without it, the provider reads `CLOUDFLARE_ACCOUNT_ID`, and without
    /// that it takes the one account its sign-in reaches.
    pub fn account(mut self, id: impl Into<String>) -> Self {
        self.account = Some(id.into());
        self
    }

    pub(crate) fn account_id(&self) -> Result<String> {
        self.account_from(std::env::var("CLOUDFLARE_ACCOUNT_ID").ok())
    }

    pub(crate) fn chosen(&self) -> Option<String> {
        (self.account.clone()).or_else(|| std::env::var("CLOUDFLARE_ACCOUNT_ID").ok())
    }

    fn account_from(&self, environment: Option<String>) -> Result<String> {
        if let Some(id) = self.account.clone().or(environment) {
            super::validate_id(&id)?;
            return Ok(id);
        }
        if let Some(id) = self.found.get() {
            return Ok(id.clone());
        }
        let api = self.client()?;
        let signed = SignedIn {
            token: api.token(),
            by: api.by.clone(),
        };
        let lookup = || {
            let api = Api::signed(api.base.clone(), signed)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(super::sign_in::only_account(&api))
        };
        let found = std::thread::scope(|scope| scope.spawn(lookup).join());
        let found = found.map_err(|_| Error::msg("the Cloudflare account lookup stopped"))??;
        Ok(self.found.get_or_init(|| found).clone())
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

    fn signer(&self) -> SignIn {
        #[cfg(test)]
        if let Some((_, stand_in)) = &self.stand_in {
            return stand_in.clone();
        }
        let named = self.token_env.clone();
        Arc::new(move || {
            let variable = named.as_deref().unwrap_or("CLOUDFLARE_API_TOKEN");
            let token = std::env::var(variable).ok();
            let wrangler = (!cfg!(test)).then_some(super::sign_in::wrangler);
            super::sign_in::sign_in_as(named.as_deref(), token, wrangler)
        })
    }

    async fn checked(&self, environment: Option<String>) -> Result<spelter::AuthIdentity> {
        let api = self.api().await?;
        let cloud = self.clone();
        let account =
            tokio::task::spawn_blocking(move || cloud.account_from(environment)).await??;
        let fix = match api.by {
            Signer::Wrangler => "set CLOUDFLARE_API_TOKEN to an API token for this one",
            Signer::Token(_) => "give the token access to this one",
        };
        let reached = api.get::<Value>(&format!("/accounts/{account}")).await;
        reached.map_err(|_| Error::invalid(format!(
            "{} does not reach the Cloudflare account {account}. Set CLOUDFLARE_ACCOUNT_ID to an account it reaches, or {fix}",
            api.by.who()
        )))?;
        let principal = match &api.by {
            Signer::Wrangler => "wrangler login".to_owned(),
            Signer::Token(variable) => {
                let verified = match self.verify_token(Some(&account)).await {
                    Ok(identity) => Ok(identity),
                    Err(_) => self.verify_token(None).await,
                };
                verified.map_or_else(|_| format!("token in {variable}"), |id| id.principal)
            }
        };
        let destination = Some(format!("cloudflare:{account}"));
        Ok(spelter::AuthIdentity {
            principal,
            destination,
        })
    }

    pub(super) async fn api(&self) -> Result<&Api> {
        if self.api.get().is_none() {
            let cloud = self.clone();
            tokio::task::spawn_blocking(move || cloud.client().map(drop)).await??;
        }
        self.client()
    }

    fn client(&self) -> Result<&Api> {
        if let Some(api) = self.api.get() {
            return Ok(api);
        }
        let _one = self.signing.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(api) = self.api.get() {
            return Ok(api);
        }
        #[cfg(test)]
        let base = (self.stand_in.as_ref()).map_or(BASE, |(base, _)| base.as_str());
        #[cfg(not(test))]
        let base = BASE;
        let signer = self.signer();
        let mut api = Api::signed(base.to_owned(), signer()?)?;
        api.renew = (api.by == Signer::Wrangler).then_some(signer);
        Ok(self.api.get_or_init(|| api))
    }

    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn mock(base: String) -> Self {
        Self {
            api: Arc::new(std::sync::OnceLock::from(
                Api::new(base, "test-credential".to_owned()).unwrap(),
            )),
            signing: Arc::default(),
            found: Arc::default(),
            token_env: None,
            local: false,
            account: None,
            publication: None,
            #[cfg(test)]
            stand_in: None,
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
    setup: "Run `wrangler login`, or set CLOUDFLARE_API_TOKEN to an API token. Set CLOUDFLARE_ACCOUNT_ID when the sign-in reaches several accounts.",
    profiles: None,
    login: Some(login),
    status: || Box::pin(async {
        if spelter::profile().is_some() {
            return Err(Error::invalid(
                "Cloudflare signs in with an API token or the Wrangler login, not a profile: omit --profile",
            ));
        }
        let account = std::env::var("CLOUDFLARE_ACCOUNT_ID").ok();
        Cloudflare::default().checked(account).await
    }),
});

type PassCache = Mutex<(u64, BTreeMap<String, Arc<OnceCell<(Value, Value)>>>)>;

pub(crate) struct Api {
    http: Client,
    pub(super) base: String,
    token: std::sync::RwLock<String>,
    pub(super) by: Signer,
    renew: Option<SignIn>,
    cache: PassCache,
    /// What this deploy wrote, by kind, address and instance, to the ID.
    wrote: Mutex<BTreeMap<String, String>>,
    /// The rollouts this deploy waits for, by application.
    watched: Mutex<BTreeMap<String, super::container::Watched>>,
}

pub(crate) fn written_key(kind: &str, address: &str, instance: &str) -> String {
    format!("{kind}/{address}/{instance}")
}

impl Api {
    fn signed(base: String, signed: SignedIn) -> Result<Self> {
        let by = signed.by;
        Ok(Self {
            by,
            ..Self::new(base, signed.token)?
        })
    }

    pub(super) fn new(base: String, token: String) -> Result<Self> {
        let http = Client::builder()
            .user_agent(concat!("spelter-cloudflare/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            http,
            base,
            token: std::sync::RwLock::new(token),
            by: Signer::Token("CLOUDFLARE_API_TOKEN".to_owned()),
            renew: None,
            cache: Mutex::default(),
            wrote: Mutex::default(),
            watched: Mutex::default(),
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

    pub(super) fn watched(&self, application: &str) -> Option<super::container::Watched> {
        let watched = self.watched.lock().unwrap_or_else(|e| e.into_inner());
        watched.get(application).cloned()
    }

    pub(super) fn watch(&self, application: &str, rollout: Option<super::container::Watched>) {
        let mut watched = self.watched.lock().unwrap_or_else(|e| e.into_inner());
        match rollout {
            Some(rollout) => watched.insert(application.to_owned(), rollout),
            None => watched.remove(application),
        };
    }

    fn token(&self) -> String {
        self.token.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(super) fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.bearer(method, path, &self.token())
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

    pub(super) fn registry(
        &self,
        host: &str,
        username: String,
        password: String,
    ) -> Result<spelter_image::Registry> {
        let http = Client::builder()
            .user_agent(concat!("spelter-cloudflare/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15 * 60))
            .build()?;
        let url = match self.base.as_str() {
            BASE => format!("https://{host}"),
            stand_in => stand_in.to_owned(),
        };
        spelter_image::Registry::new(http, &url, username, spelter::Secret::new(password))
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
        self.send_or_errors(request, |errors| errors[0]["code"] == code)
            .await
    }

    pub(super) async fn send_unless(
        &self,
        request: RequestBuilder,
        refused: impl Fn(u64) -> bool,
    ) -> Result<std::result::Result<Value, u64>> {
        let code = |errors: &Value| errors[0]["code"].as_u64().unwrap_or_default();
        let sent = self.send_or_errors(request, |errors| refused(code(errors)));
        Ok(sent.await?.map_err(|errors| code(&Value::Array(errors))))
    }

    pub(super) async fn send_or_errors(
        &self,
        request: RequestBuilder,
        refused: impl Fn(&Value) -> bool,
    ) -> Result<std::result::Result<Value, Vec<Value>>> {
        let request = request.build()?;
        let path = request.url().path().to_owned();
        let (status, mut envelope) = self.answer(request).await?;
        if !status.is_success() && refused(&envelope["errors"]) {
            return Ok(Err(serde_json::from_value(envelope["errors"].take())?));
        }
        Ok(Ok(interpret(&path, status, envelope, &self.by)?.0))
    }

    pub(super) async fn found(&self, path: &str, missing: &[(u16, u64)]) -> Result<Option<Value>> {
        let (status, envelope) = self
            .answer(self.request(Method::GET, path).build()?)
            .await?;
        let code = envelope["errors"][0]["code"].as_u64().unwrap_or_default();
        if status == StatusCode::NOT_FOUND || missing.contains(&(status.as_u16(), code)) {
            return Ok(None);
        }
        Ok(Some(interpret(path, status, envelope, &self.by)?.0))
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
        interpret(&path, status, envelope, &self.by).map(Some)
    }

    async fn answer(&self, request: reqwest::Request) -> Result<(StatusCode, Value)> {
        let token = self.token();
        let sent = request.headers().get(reqwest::header::AUTHORIZATION);
        let ours = sent.and_then(|sent| sent.to_str().ok()) == Some(&format!("Bearer {token}"));
        let again = (ours && self.renew.is_some()).then(|| request.try_clone());
        let (status, envelope) = self.execute(request).await?;
        let lapsed = status == StatusCode::UNAUTHORIZED
            || (status == StatusCode::FORBIDDEN && envelope["errors"][0]["code"] == 10000);
        let (Some(Some(mut again)), Some(renew), true) = (again, self.renew.clone(), lapsed) else {
            return Ok((status, envelope));
        };
        let mut fresh = self.token();
        if fresh == token {
            fresh = tokio::task::spawn_blocking(move || renew()).await??.token;
            *self.token.write().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
        }
        let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {fresh}"))?;
        bearer.set_sensitive(true);
        again
            .headers_mut()
            .insert(reqwest::header::AUTHORIZATION, bearer);
        self.execute(again).await
    }

    async fn execute(&self, request: reqwest::Request) -> Result<(StatusCode, Value)> {
        let response = self.http.execute(request).await?;
        Ok((response.status(), response.json().await.unwrap_or_default()))
    }

    async fn send_raw(&self, request: reqwest::Request) -> Result<(Value, Value)> {
        let path = request.url().path().to_owned();
        let (status, envelope) = self.answer(request).await?;
        interpret(&path, status, envelope, &self.by)
    }
}

fn interpret(
    path: &str,
    status: StatusCode,
    mut envelope: Value,
    by: &Signer,
) -> Result<(Value, Value)> {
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
    let account = (path
        .split('/')
        .skip_while(|part| *part != "accounts")
        .nth(1))
    .filter(|id| super::validate_id(id).is_ok());
    let [fix, alone] = match by {
        Signer::Wrangler => [
            "set CLOUDFLARE_API_TOKEN to an API token with the permission",
            "Set CLOUDFLARE_API_TOKEN to an API token with the permission",
        ],
        Signer::Token(_) => [
            "give the token the permission",
            "Give the token the permission",
        ],
    };
    let message = match code {
        10042 => "R2 is not enabled for this Cloudflare account. Enable R2 in the Cloudflare dashboard, then run this again".to_owned(),
        10000 | 7028 if status == StatusCode::FORBIDDEN => {
            let who = by.who();
            let refused = format!("Cloudflare refused {path} ({status}, code {code}): {who} may lack the permission");
            match account {
                Some(id) => format!("{refused}, or may not reach the account {id}. Check the account, or {fix}"),
                None => format!("{refused}. {alone}"),
            }
        }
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

#[tokio::test]
async fn a_refusal_says_the_sign_in_may_lack_the_permission_or_not_reach_the_account() {
    let server = wiremock::MockServer::start().await;
    for (code, prefix) in [(10000, "/accounts/a"), (7028, "/user")] {
        wiremock::Mock::given(wiremock::matchers::path_regex(format!("^{prefix}")))
            .respond_with(
                wiremock::ResponseTemplate::new(403).set_body_json(
                    serde_json::json!({"success": false, "errors": [{"code": code}]}),
                ),
            )
            .mount(&server)
            .await;
    }
    let refused = async |path: &str, by: Signer| {
        let signed = SignedIn {
            token: "t".to_owned(),
            by,
        };
        let api = Api::signed(server.uri(), signed).unwrap();
        api.get::<Value>(path).await.unwrap_err().to_string()
    };
    let a = "a".repeat(32);
    assert_eq!(
        refused(
            &format!("/accounts/{a}/ai-gateway/gateways"),
            Signer::Wrangler
        )
        .await,
        format!(
            "Cloudflare refused /accounts/{a}/ai-gateway/gateways (403 Forbidden, code 10000): the Wrangler login may lack the permission, or may not reach the account {a}. Check the account, or set CLOUDFLARE_API_TOKEN to an API token with the permission"
        )
    );
    let token = Signer::Token("SITE_TOKEN".into());
    assert_eq!(
        refused(&format!("/accounts/{a}/rules/lists"), token.clone()).await,
        format!(
            "Cloudflare refused /accounts/{a}/rules/lists (403 Forbidden, code 10000): the API token in SITE_TOKEN may lack the permission, or may not reach the account {a}. Check the account, or give the token the permission"
        )
    );
    assert_eq!(
        refused("/user/tokens", token).await,
        "Cloudflare refused /user/tokens (403 Forbidden, code 7028): the API token in SITE_TOKEN may lack the permission. Give the token the permission"
    );
}

#[cfg(test)]
fn listing(accounts: &[(&str, &str)], total: usize) -> wiremock::ResponseTemplate {
    let result: Vec<Value> = (accounts.iter())
        .map(|(id, name)| serde_json::json!({"id": id, "name": name, "type": "standard"}))
        .collect();
    let info =
        serde_json::json!({"count": result.len(), "page": 1, "per_page": 50, "total_count": total});
    wiremock::ResponseTemplate::new(200).set_body_json(
        serde_json::json!({"success": true, "errors": [], "messages": [], "result": result, "result_info": info}),
    )
}

#[cfg(test)]
fn signed(base: String, by: Signer) -> Cloudflare {
    let signed = SignedIn {
        token: "t".to_owned(),
        by,
    };
    Cloudflare {
        api: Arc::new(std::sync::OnceLock::from(
            Api::signed(base, signed).unwrap(),
        )),
        ..Cloudflare::default()
    }
}

#[tokio::test]
async fn the_account_is_the_programs_else_the_environments_else_the_one_the_sign_in_reaches() {
    use wiremock::matchers::path;
    let (a, b, c) = ("a".repeat(32), "b".repeat(32), "c".repeat(32));
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(path("/accounts"))
        .respond_with(listing(&[(&a, "Alpha")], 1))
        .expect(1)
        .mount(&server)
        .await;
    let cloud = signed(server.uri(), Signer::Wrangler);
    let program = cloud.clone().account(b.clone());
    assert_eq!(program.account_from(Some(c.clone())).unwrap(), b);
    assert_eq!(cloud.account_from(Some(c.clone())).unwrap(), c);
    assert_eq!(cloud.account_from(None).unwrap(), a);
    assert_eq!(cloud.account_from(None).unwrap(), a);
    assert!(cloud.account_from(Some("not-an-id".into())).is_err());
}

#[tokio::test]
async fn several_accounts_or_none_are_refused_with_how_to_choose() {
    use wiremock::matchers::path;
    let (a, b) = ("a".repeat(32), "b".repeat(32));
    let choose = "Choose one with CLOUDFLARE_ACCOUNT_ID, or name it in the program with Cloudflare::default().account(id)";
    let set = "Set CLOUDFLARE_ACCOUNT_ID, or name one in the program with Cloudflare::default().account(id)";
    let token = Signer::Token("CLOUDFLARE_API_TOKEN".into());
    let cases = [
        (
            listing(&[(&a, "Alpha"), (&b, "Beta")], 2),
            Signer::Wrangler,
            format!(
                "the Wrangler login reaches 2 Cloudflare accounts: Alpha ({a}), Beta ({b}). {choose}"
            ),
        ),
        (
            listing(&[(&a, "Alpha"), (&b, "Beta")], 52),
            token.clone(),
            format!(
                "the API token in CLOUDFLARE_API_TOKEN reaches 52 Cloudflare accounts: Alpha ({a}), Beta ({b}), and 50 more. {choose}"
            ),
        ),
        (
            listing(&[], 0),
            Signer::Wrangler,
            format!("the Wrangler login lists no Cloudflare account. {set}"),
        ),
        (
            listing(&[(&a, "Alpha")], 2),
            Signer::Wrangler,
            format!(
                "the Wrangler login reaches 2 Cloudflare accounts: Alpha ({a}), and 1 more. {choose}"
            ),
        ),
        (
            wiremock::ResponseTemplate::new(403)
                .set_body_json(serde_json::json!({"success": false, "errors": [{"code": 10000}]})),
            token,
            format!(
                "the Cloudflare account is not set, and the accounts the API token in CLOUDFLARE_API_TOKEN reaches could not be listed (Cloudflare refused /accounts (403 Forbidden, code 10000): the API token in CLOUDFLARE_API_TOKEN may lack the permission. Give the token the permission). {set}"
            ),
        ),
    ];
    for (answer, by, says) in cases {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(path("/accounts"))
            .respond_with(answer)
            .mount(&server)
            .await;
        let refused = signed(server.uri(), by).account_from(None).unwrap_err();
        assert_eq!(refused.kind(), spelter::ErrorKind::Invalid);
        assert_eq!(refused.to_string(), says);
    }
}

#[tokio::test]
async fn status_passes_exactly_when_a_sign_in_reaches_the_chosen_account() {
    use wiremock::matchers::{method, path};
    let [a, b, c, d, z] = ["a", "b", "c", "d", "f"].map(|x| x.repeat(32));
    let server = wiremock::MockServer::start().await;
    let ok = |result: Value| {
        wiremock::ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"success": true, "errors": [], "result": result}))
    };
    let mounts = [
        (
            format!("/accounts/{a}"),
            ok(serde_json::json!({"id": a, "name": "Alpha"})),
        ),
        (
            format!("/accounts/{b}"),
            ok(serde_json::json!({"id": b, "name": "Beta"})),
        ),
        (
            format!("/accounts/{c}"),
            ok(serde_json::json!({"id": c, "name": "Gamma"})),
        ),
        (
            format!("/accounts/{b}/tokens/verify"),
            ok(serde_json::json!({"id": z, "status": "active"})),
        ),
        (
            format!("/accounts/{d}/tokens/verify"),
            ok(serde_json::json!({"id": z, "status": "active"})),
        ),
    ];
    for (route, answer) in mounts {
        wiremock::Mock::given(method("GET"))
            .and(path(route))
            .respond_with(answer)
            .mount(&server)
            .await;
    }
    wiremock::Mock::given(path("/accounts"))
        .respond_with(listing(&[(&a, "Alpha")], 1))
        .mount(&server)
        .await;
    let checked = async |by: Signer, account: Option<&str>| {
        let cloud = signed(server.uri(), by);
        let checked = cloud.checked(account.map(str::to_owned)).await;
        checked.map(|identity| serde_json::to_value(identity).unwrap())
    };
    let token = || Signer::Token("CLOUDFLARE_API_TOKEN".into());
    assert_eq!(
        checked(Signer::Wrangler, None).await.unwrap(),
        serde_json::json!({"principal": "wrangler login", "destination": format!("cloudflare:{a}")})
    );
    assert_eq!(
        checked(token(), Some(&b)).await.unwrap(),
        serde_json::json!({"principal": format!("token:{z}"), "destination": format!("cloudflare:{b}")})
    );
    assert_eq!(
        checked(token(), Some(&c)).await.unwrap(),
        serde_json::json!({"principal": "token in CLOUDFLARE_API_TOKEN", "destination": format!("cloudflare:{c}")})
    );
    let unreached = checked(Signer::Wrangler, Some(&d)).await.unwrap_err();
    assert_eq!(unreached.kind(), spelter::ErrorKind::Invalid);
    assert_eq!(
        unreached.to_string(),
        format!(
            "the Wrangler login does not reach the Cloudflare account {d}. Set CLOUDFLARE_ACCOUNT_ID to an account it reaches, or set CLOUDFLARE_API_TOKEN to an API token for this one"
        )
    );
    let unreached = checked(token(), Some(&d)).await.unwrap_err();
    assert_eq!(
        unreached.to_string(),
        format!(
            "the API token in CLOUDFLARE_API_TOKEN does not reach the Cloudflare account {d}. Set CLOUDFLARE_ACCOUNT_ID to an account it reaches, or give the token access to this one"
        )
    );
}

#[cfg(test)]
fn signing(
    base: String,
    sign_in: impl Fn() -> Result<SignedIn> + Send + Sync + 'static,
) -> Cloudflare {
    Cloudflare {
        stand_in: Some((base, Arc::new(sign_in))),
        ..Cloudflare::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_sign_in_serves_every_caller_of_a_client() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::path;
    let a = "a".repeat(32);
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(path("/accounts"))
        .respond_with(listing(&[(&a, "Alpha")], 1))
        .mount(&server)
        .await;
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    let cloud = signing(server.uri(), move || {
        counted.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(500));
        let token = "t".to_owned();
        Ok(SignedIn {
            token,
            by: Signer::Wrangler,
        })
    });
    let signing_in = {
        let cloud = cloud.clone();
        tokio::spawn(async move { cloud.api().await.map(drop) })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let chosen = {
        let cloud = cloud.clone();
        tokio::task::spawn_blocking(move || cloud.account_from(None))
            .await
            .unwrap()
    };
    signing_in.await.unwrap().unwrap();
    assert_eq!(chosen.unwrap(), a);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_lapsed_login_is_asked_for_once_more_and_the_call_tried_again() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{header, path};
    let server = wiremock::MockServer::start().await;
    let refusal = |status: u16, code: u64| {
        wiremock::ResponseTemplate::new(status)
            .set_body_json(serde_json::json!({"success": false, "errors": [{"code": code}]}))
    };
    let scripts = "/accounts/a/workers/scripts";
    wiremock::Mock::given(path(scripts))
        .and(header("Authorization", "Bearer stale"))
        .respond_with(refusal(401, 10001))
        .mount(&server)
        .await;
    wiremock::Mock::given(path(scripts))
        .and(header("Authorization", "Bearer fresh"))
        .respond_with(listing(&[], 0))
        .mount(&server)
        .await;
    wiremock::Mock::given(path("/accounts/a/queues"))
        .respond_with(refusal(403, 10000))
        .mount(&server)
        .await;
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = asked.clone();
    let cloud = signing(server.uri(), move || {
        let first = counted.fetch_add(1, Ordering::SeqCst) == 0;
        let token = if first { "stale" } else { "fresh" }.to_owned();
        Ok(SignedIn {
            token,
            by: Signer::Wrangler,
        })
    });
    let api = cloud.api().await.unwrap();
    api.get::<Value>(scripts).await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    assert!(api.get::<Value>("/accounts/a/queues").await.is_err());
    assert_eq!(asked.load(Ordering::SeqCst), 3);
    let tried = server.received_requests().await.unwrap();
    let queues = tried
        .iter()
        .filter(|r| r.url.path() == "/accounts/a/queues")
        .count();
    assert_eq!(queues, 2);
    let token = Cloudflare::mock(server.uri());
    assert!(
        token
            .api()
            .await
            .unwrap()
            .get::<Value>(scripts)
            .await
            .is_err()
    );
    assert_eq!(asked.load(Ordering::SeqCst), 3);
}

#[test]
fn a_unit_test_signs_in_with_a_token_and_never_through_wrangler() {
    let signed = Cloudflare::with_token_env("CARGO_PKG_NAME").signer()().unwrap();
    assert_eq!(signed.by, Signer::Token("CARGO_PKG_NAME".into()));
    assert_eq!(signed.token, env!("CARGO_PKG_NAME"));
}
