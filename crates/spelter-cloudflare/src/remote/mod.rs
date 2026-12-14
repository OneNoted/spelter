mod api;
mod assets;
mod build;
mod d1;
mod domain;
mod website;
mod zone;

use std::collections::BTreeMap;

use reqwest::{Method, multipart::Part};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spelter::{
    Apply, Artifact, Delete, Error, ErrorKind, Forecast, Found, Identity, Observe, Planning,
    Provider, Result,
};

use api::Api;
pub use api::Cloudflare;
use assets::Assets;
pub use build::{BrowserWasm, WorkerBuild};
pub use d1::D1State;
pub use domain::*;
use spelter_worker::{Binding, WorkerBindings};
use website::Permit;
pub use website::{Release, Website};
pub use zone::Zone;

spelter::manages!(Cloudflare: WorkerScript, CustomDomain);

/// The managed target of a domain. The version can change without moving the domain.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Service {
    pub account_id: String,
    pub name: String,
    owner: String,
}

fn validate_id(id: &str) -> Result<()> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::invalid(
            "expected a 32-digit hexadecimal Cloudflare ID",
        ));
    }
    Ok(())
}

impl Service {
    fn path(&self) -> String {
        format!(
            "/accounts/{}/workers/scripts/{}",
            self.account_id, self.name
        )
    }

    fn validate(&self) -> Result<()> {
        validate_id(&self.account_id)?;
        if self.name.is_empty()
            || self.name.len() > 63
            || !self
                .name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || self.name.starts_with('-')
            || self.name.ends_with('-')
        {
            return Err(Error::invalid(
                "expected a lowercase Worker name with letters, digits or interior hyphens",
            ));
        }
        Ok(())
    }

    async fn owned(&self, api: &Api) -> Result<bool> {
        self.validate()?;
        let settings: Value = api.get(&format!("{}/script-settings", self.path())).await?;
        Ok(settings["tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|tag| tag == &self.owner)))
    }

    fn conflict(&self) -> Error {
        Error::conflict(format!(
            "refusing to change Worker {} without its Spelter ownership tag",
            self.name
        ))
    }
}

/// A worker-build module pair, with optional static assets. Only a separate
/// CustomDomain makes this Worker public. workers.dev and previews stay off.
#[spelter::resource("Cloudflare.WorkerScript", attrs=ScriptAttrs, provider=Cloudflare)]
pub struct WorkerScript {
    #[prop(required, immutable)]
    pub account_id: String,
    #[prop(required, immutable)]
    pub name: String,
    #[prop(required)]
    pub bundle: Artifact,
    #[prop(required)]
    pub compatibility_date: String,
    /// All files in this directory are public.
    pub assets: Option<Artifact>,
    /// Public text bindings. Never pass secrets here.
    pub vars: BTreeMap<String, String>,
    /// References to existing Cloudflare resources. Prefer WorkerScript::bindings.
    pub resources: BTreeMap<String, Binding>,
    pub cpu_ms: Option<u32>,
    pub subrequests: Option<u32>,
}

#[spelter::attrs]
pub struct ScriptAttrs {
    pub service: Service,
    /// Empty while an interrupted first upload holds only the Worker name.
    pub version: Option<String>,
    pub digest: Option<String>,
    pub workers_dev: bool,
    pub preview_urls: bool,
}

impl WorkerScript {
    /// Share a typed environment with the deployed Rust Worker.
    pub fn bindings(self, bindings: impl WorkerBindings) -> Self {
        self.with_bindings(bindings.into_bindings())
    }

    fn with_bindings(self, bindings: BTreeMap<String, Binding>) -> Self {
        let (vars, resources) = split_bindings(bindings);
        let script = self.vars(vars);
        if resources.is_empty() {
            script
        } else {
            script.resources(resources)
        }
    }
}

fn split_bindings(
    bindings: BTreeMap<String, Binding>,
) -> (BTreeMap<String, String>, BTreeMap<String, Binding>) {
    let mut vars = BTreeMap::new();
    let mut resources = BTreeMap::new();
    for (name, value) in bindings {
        match value {
            Binding::PlainText { text } => {
                vars.insert(name, text);
            }
            value => {
                resources.insert(name, value);
            }
        }
    }
    (vars, resources)
}

impl Cloudflare {
    fn require_general_deploy(&self) -> Result<()> {
        if self.publication.is_some() {
            return Err(Error::conflict(
                "the publisher cannot delete a Worker or change domains",
            ));
        }
        Ok(())
    }
}

impl WorkerScriptProps {
    fn service(&self, id: Identity<'_>) -> Service {
        Service {
            account_id: self.account_id.clone(),
            name: self.name.clone(),
            owner: format!("spelter-owner-{}", id.instance),
        }
    }

    fn metadata(&self) -> Value {
        let bindings: Vec<_> = self
            .vars
            .iter()
            .map(|(name, text)| json!({"type":"plain_text","name":name,"text":text}))
            .chain(self.resources.iter().map(|(name, binding)| {
                let mut metadata = json!(binding);
                metadata["name"] = json!(name);
                metadata
            }))
            .collect();
        let mut metadata = json!({
            "main_module":"index.js",
            "compatibility_date":self.compatibility_date,
            "bindings":bindings,
        });
        if let Some(cpu) = self.cpu_ms {
            metadata["limits"]["cpu_ms"] = json!(cpu);
        }
        if let Some(requests) = self.subrequests {
            metadata["limits"]["subrequests"] = json!(requests);
        }
        metadata
    }

    fn digest(&self) -> String {
        Artifact::content_digest(
            json!([
                self.metadata(),
                self.bundle.digest,
                self.assets.as_ref().map(|a| &a.digest)
            ])
            .to_string(),
        )
    }
}

impl Service {
    async fn managed(&self, api: &Api) -> Result<Option<ScriptAttrs>> {
        match self.observe(api).await? {
            Some(Found::Unowned(_)) => Err(self.conflict()),
            Some(Found::Owned(attrs)) => Ok(Some(attrs)),
            None => Ok(None),
        }
    }

    async fn observe(&self, api: &Api) -> Result<Option<Found<ScriptAttrs>>> {
        let owned = match self.owned(api).await {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let path = self.path();
        let deployments: Deployments = api.get(&format!("{path}/deployments")).await?;
        let (version, digest) = match deployments.deployments.first() {
            None => (None, None),
            Some(deployment) => {
                let [version] = deployment.versions.as_slice() else {
                    return Err(Error::conflict(
                        "refusing to change a Worker with split traffic",
                    ));
                };
                let id = &version.version_id;
                if version.percentage != 100.0
                    || id.is_empty()
                    || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                {
                    return Err(Error::conflict(
                        "expected one active Worker version serving all traffic",
                    ));
                }
                let info: Value = api.get(&format!("{path}/versions/{id}")).await?;
                let digest = info["annotations"]["workers/message"]
                    .as_str()
                    .and_then(|message| message.strip_prefix("spelter:"))
                    .map(str::to_owned);
                (Some(id.clone()), digest)
            }
        };
        let subdomain: Subdomain = api.get(&format!("{path}/subdomain")).await?;
        let attrs = ScriptAttrs {
            service: self.clone(),
            version,
            digest,
            workers_dev: subdomain.enabled,
            preview_urls: subdomain.previews_enabled,
        };
        Ok(Some(if owned {
            Found::Owned(attrs)
        } else {
            Found::Unowned(attrs)
        }))
    }
}

#[derive(Deserialize)]
struct Deployments {
    deployments: Vec<Deployment>,
}

#[derive(Deserialize)]
struct Deployment {
    versions: Vec<Version>,
}

#[derive(Deserialize)]
struct Version {
    version_id: String,
    percentage: f64,
}

#[derive(Deserialize)]
struct Subdomain {
    enabled: bool,
    #[serde(default)]
    previews_enabled: bool,
}

impl Provider<WorkerScript> for Cloudflare {
    fn physical_key(&self, id: Identity<'_>, props: &WorkerScriptProps) -> Result<String> {
        let service = props.service(id);
        service.validate()?;
        Ok(service.path())
    }

    async fn plan(&self, req: Planning<'_, WorkerScript>) -> Result<Forecast<WorkerScript>> {
        let mut forecast = req.forecast();
        if let Some(props) = req.props {
            if props
                .resources
                .keys()
                .any(|key| props.vars.contains_key(key))
            {
                return Err(Error::invalid("conflicting Worker bindings"));
            }
            let service = props.service(req.identity);
            service.validate()?;
            let digest = props.digest();
            // A checkout's location isn't part of a Worker deployment. The
            // engine still records the new paths for a future drift repair.
            if let Some(prior) = req.prior
                && prior.props.account_id == props.account_id
                && prior.props.name == props.name
                && prior.props.digest() == digest
                && prior.attrs.digest.as_ref() == Some(&digest)
                && !prior.attrs.workers_dev
                && !prior.attrs.preview_urls
            {
                return Ok(Forecast::none());
            }
            forecast = forecast
                .know(|w| &w.service, &service)
                .know(|w| &w.digest, &Some(digest))
                .know(|w| &w.workers_dev, &false)
                .know(|w| &w.preview_urls, &false);
        }
        Ok(forecast)
    }

    async fn observe(&self, req: Observe<'_, WorkerScript>) -> Result<Option<Found<ScriptAttrs>>> {
        req.props
            .service(req.identity)
            .observe(self.api().await?)
            .await
    }

    async fn apply(&self, req: Apply<'_, WorkerScript>) -> Result<ScriptAttrs> {
        let api = self.api().await?;
        let p = req.props;
        let service = p.service(req.identity);
        let digest = p.digest();
        let current = service.managed(api).await?;
        if let Some(slot) = &self.publication {
            let permit = slot
                .get()
                .ok_or_else(|| Error::conflict("no approved Worker update"))?;
            let active = current
                .as_ref()
                .ok_or_else(|| Error::conflict("the production Worker no longer exists"))?;
            permit.check_upload(&service, p, &digest, active).await?;
        }
        if current
            .as_ref()
            .is_none_or(|a| a.digest.as_ref() != Some(&digest))
        {
            let mut metadata = p.metadata();
            metadata["tags"] = json!([service.owner]);
            metadata["annotations"] = json!({"workers/message":format!("spelter:{digest}")});
            let form = assets::modules(&p.bundle)?;
            let assets = p.assets.as_ref().map(Assets::read).transpose()?;
            if self.publication.is_none() && current.is_none() {
                // Starting an asset session implicitly creates an untagged Worker.
                // Reserve the name first so a crash leaves a recoverable owner.
                let url = format!("/accounts/{}/workers/workers", service.account_id);
                let _: Value = api
                    .send(api.request(Method::POST, &url).json(&json!({
                        "name": service.name,
                        "tags": [service.owner],
                        "subdomain": {"enabled":false, "previews_enabled":false}
                    })))
                    .await?;
            }
            if let Some(assets) = assets {
                let jwt = assets.upload(api, &service).await?;
                metadata["assets"] = json!({"jwt":jwt,"config":{}});
                // Asset upload can take several requests. Recheck the target
                // before publishing any code to the name we observed earlier.
                let latest = service
                    .managed(api)
                    .await?
                    .ok_or_else(|| Error::conflict("Worker disappeared during asset upload"))?;
                if latest.version.as_ref() != current.as_ref().and_then(|w| w.version.as_ref())
                    || (self.publication.is_some() && (latest.workers_dev || latest.preview_urls))
                {
                    return Err(Error::conflict(
                        "Worker changed during asset upload. Plan again",
                    ));
                }
            }
            let form = form.part(
                "metadata",
                Part::text(metadata.to_string()).mime_str("application/json")?,
            );
            let _: Value = api
                .send(api.request(Method::PUT, &service.path()).multipart(form))
                .await?;
        }
        if self.publication.is_none()
            && current
                .as_ref()
                .is_none_or(|a| a.workers_dev || a.preview_urls)
        {
            let url = format!("{}/subdomain", service.path());
            let _: Value = api
                .send(
                    api.request(Method::POST, &url)
                        .json(&json!({"enabled":false, "previews_enabled":false})),
                )
                .await?;
        }
        match service.managed(api).await? {
            Some(attrs)
                if attrs.digest.as_ref() == Some(&digest)
                    && !attrs.workers_dev
                    && !attrs.preview_urls =>
            {
                Ok(attrs)
            }
            _ => Err(Error::not_ready(
                "waiting for Cloudflare to report the deployed Worker version and URL settings",
            )),
        }
    }

    async fn delete(&self, req: Delete<'_, WorkerScript>) -> Result<()> {
        self.require_general_deploy()?;
        let api = self.api().await?;
        let service = req.props.service(req.identity);
        if service.managed(api).await?.is_none() {
            return Ok(());
        }
        let domains: Vec<Value> = api
            .get(&format!(
                "/accounts/{}/workers/domains?service={}",
                service.account_id, service.name
            ))
            .await?;
        if !domains.is_empty() {
            return Err(Error::conflict(
                "detach the Worker's custom domains before deleting it",
            ));
        }
        let _: Value = api
            .send(api.request(Method::DELETE, &service.path()))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
