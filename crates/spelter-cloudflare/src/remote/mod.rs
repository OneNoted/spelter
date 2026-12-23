mod api;
mod assets;
mod build;
mod consumer;
mod container;
mod d1;
mod domain;
#[cfg(test)]
mod identity_tests;
mod logs;
mod migrations;
pub(crate) mod plain;
mod resources;
mod sign_in;
mod website;
pub(crate) mod worker;
mod workflows;
mod zone;

use std::collections::BTreeMap;

use reqwest::{
    Method,
    multipart::{Form, Part},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spelter::{
    Apply, Artifact, Delete, Error, ErrorKind, Evidence, Forecast, Found, Identity, Mark, Marks,
    Observe, Parent, Planning, Provider, Result,
};

use crate::Binding;
pub(crate) use api::Api;
pub use api::Cloudflare;
use assets::Assets;
pub(crate) use build::check_assets;
pub use build::{BrowserWasm, WorkerBuild};
pub use d1::D1State;
pub use domain::*;

pub(crate) use resources::{Accounted, Remote, find_secret};
use website::Permit;
pub use website::{Release, Website};
pub(crate) use worker::{owner_tag, script_name, service_name, tags};
pub use zone::Zone;

/// The managed target of a domain. The version can change without moving the
/// domain.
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

fn valid_label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

fn label_or_hashed(name: String) -> String {
    if valid_label(&name) {
        return name;
    }
    let prefix: String = name
        .chars()
        .take(50)
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let digest = spelter::Artifact::content_digest(&name);
    format!("{}-{}", prefix.trim_end_matches('-'), &digest[..12])
}

impl Service {
    fn path(&self) -> String {
        format!(
            "/accounts/{}/workers/scripts/{}",
            self.account_id, self.name
        )
    }

    /// The Workers API replaces the deprecated [script settings](https://developers.cloudflare.com/api/workers/legacy/scripts/settings/methods/get/),
    /// [subdomain](https://developers.cloudflare.com/api/workers/legacy/scripts/subdomain/methods/create/) and [delete](https://developers.cloudflare.com/api/workers/legacy/scripts/methods/delete/) endpoints.
    fn worker_path(&self) -> String {
        format!(
            "/accounts/{}/workers/workers/{}",
            self.account_id, self.name
        )
    }

    async fn worker(&self, api: &Api) -> Result<Option<WorkerRecord>> {
        self.validate()?;
        worker_record(api, &self.worker_path()).await
    }

    async fn delete(&self, api: &Api) -> Result<()> {
        let _: Value = api
            .send(api.request(Method::DELETE, &self.worker_path()))
            .await?;
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        validate_id(&self.account_id)?;
        if !valid_label(&self.name) {
            return Err(Error::invalid(
                "expected a lowercase Worker name with letters, digits or interior hyphens",
            ));
        }
        Ok(())
    }

    async fn owned(&self, api: &Api) -> Result<bool> {
        let worker = self
            .worker(api)
            .await?
            .ok_or_else(|| Error::not_found(format!("there is no Worker {}", self.name)))?;
        Ok(carries(&self.owner, &owner_mark(&worker.tags)))
    }

    fn conflict(&self) -> Error {
        Error::conflict(format!(
            "refusing to change Worker {} without its Spelter ownership tag",
            self.name
        ))
    }
}

/// A Worker with optional static assets. Neither a workers.dev route nor a
/// version preview URL is enabled by default.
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
    /// Every file in this directory is public.
    pub assets: Option<Artifact>,
    /// Public text bindings. Never pass secrets here.
    pub vars: BTreeMap<String, String>,
    /// References to existing Cloudflare resources. Prefer
    /// [`WorkerScript::with_bindings`].
    pub resources: BTreeMap<String, Binding>,
    /// Persisted application logs. Omit to keep the default.
    pub logs: Option<bool>,
    /// Publish at `NAME.SUBDOMAIN.workers.dev`, given the bare subdomain
    /// already registered on the account. Versions stay private.
    pub workers_dev_subdomain: Option<String>,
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
    /// By name: public text and references to existing resources.
    pub fn with_bindings(self, bindings: BTreeMap<String, Binding>) -> Self {
        let (vars, resources) = split_bindings(bindings);
        let script = self.vars(vars);
        if resources.is_empty() {
            script
        } else {
            script.resources(resources)
        }
    }
}

fn validate_bindings(bindings: &BTreeMap<String, Binding>, date: &str) -> Result<()> {
    let mut ai = false;
    for binding in bindings.values() {
        match binding {
            Binding::Ai {} if ai => {
                return Err(Error::invalid(
                    "declare a single Workers AI binding per Worker",
                ));
            }
            Binding::Ai {} => ai = true,
            Binding::AiSearch { instance_name } => {
                if instance_name.len() > 64
                    || !instance_name.split('-').all(|part| {
                        !part.is_empty()
                            && part
                                .bytes()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
                    })
                {
                    return Err(Error::invalid("invalid AI Search instance name"));
                }
                if !date
                    .parse::<jiff::civil::Date>()
                    .is_ok_and(|d| d >= jiff::civil::date(2026, 3, 27))
                {
                    return Err(Error::invalid(
                        "AI Search requires a compatibility date of 2026-03-27 or later",
                    ));
                }
            }
            Binding::Vectorize { index_name }
                if index_name.trim().is_empty() || index_name.len() > 64 =>
            {
                return Err(Error::invalid(
                    "expected a Vectorize index name of 1 to 64 bytes",
                ));
            }
            _ => {}
        }
    }
    Ok(())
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

macro_rules! disclosed {
    ($props:path { $($shown:ident),* ; $($hidden:ident),* }) => {{
        let _ = |props: &$props| {
            let $props { $($shown: _,)* $($hidden: _,)* } = props;
        };
        [$(stringify!($shown)),*]
    }};
}
pub(crate) use disclosed;

pub(crate) fn worker_description(
    r: &spelter::Inspection<'_>,
    fields: &[&str],
    code: &str,
    assets: Option<&str>,
) -> spelter::Description {
    let mut access = serde_json::Map::new();
    for &field in fields {
        if let Some(value) = r.props.get(field) {
            access.insert(field.into(), value.clone());
        }
    }
    let mut description = spelter::Description {
        access: Some(serde_json::Value::Object(access)),
        ..Default::default()
    };
    for key in std::iter::once(code).chain(assets) {
        if let Some(digest) = r.props[key]["digest"].as_str() {
            description.artifacts.insert(key.into(), digest.into());
        } else if key == code || !r.props[key].is_null() {
            description.unpinned.push(key.into());
        }
    }
    description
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
            owner: owner_tag(id),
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
        limits_and_logs(&mut metadata, self.cpu_ms, self.subrequests, self.logs);
        metadata
    }

    fn upload_parts(&self) -> Result<(Form, Option<Assets>)> {
        Ok((
            assets::modules(&self.bundle)?,
            self.assets.as_ref().map(Assets::read).transpose()?,
        ))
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

fn limits_and_logs(
    metadata: &mut Value,
    cpu_ms: Option<u32>,
    subrequests: Option<u32>,
    logs: Option<bool>,
) {
    if let Some(cpu) = cpu_ms {
        metadata["limits"]["cpu_ms"] = json!(cpu);
    }
    if let Some(requests) = subrequests {
        metadata["limits"]["subrequests"] = json!(requests);
    }
    if let Some(enabled) = logs {
        metadata["observability"] = json!({
            "enabled": enabled,
            "logs": {"enabled": enabled, "persist": enabled, "invocation_logs": false}
        });
    }
}

async fn account_subdomain(api: &Api, account: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Subdomain {
        subdomain: String,
    }
    let found: Subdomain = api
        .get(&format!("/accounts/{account}/workers/subdomain"))
        .await?;
    Ok(found.subdomain)
}

impl Service {
    /// The session token, once the Worker is seen to be the same one, still
    /// this stack's, as before the upload.
    async fn upload_assets(
        &self,
        api: &Api,
        assets: Assets,
        may_write: impl Fn(&Evidence) -> bool,
        version: Option<&String>,
    ) -> Result<(String, ScriptAttrs)> {
        let jwt = assets.upload(api, self).await?;
        let latest = self
            .managed(api, may_write)
            .await?
            .ok_or_else(|| Error::conflict("Worker disappeared during asset upload"))?;
        if latest.version.as_ref() != version {
            return Err(Error::conflict(
                "Worker changed during asset upload. Plan again",
            ));
        }
        Ok((jwt, latest))
    }

    async fn create(&self, api: &Api, tags: &[String]) -> Result<WorkerRecord> {
        // Starting an asset session creates the Worker, untagged, as seen on the
        // service on 2026-12-19. The reference does not say so:
        // https://developers.cloudflare.com/api/workers/assets/upload/methods/create-session/
        let url = format!("/accounts/{}/workers/workers", self.account_id);
        api.send(api.request(Method::POST, &url).json(&json!({
            "name": self.name,
            "tags": tags,
            "subdomain": {"enabled": false, "previews_enabled": false}
        })))
        .await
    }

    async fn check_subdomain(&self, api: &Api, expected: &str) -> Result<()> {
        if !valid_label(expected) {
            return Err(Error::invalid(
                "expected the account label before .workers.dev",
            ));
        }
        if account_subdomain(api, &self.account_id).await? != expected {
            return Err(Error::conflict(
                "the account's workers.dev subdomain differs from the declared preview target",
            ));
        }
        Ok(())
    }

    async fn set_route(&self, api: &Api, enabled: bool) -> Result<()> {
        let url = format!("{}/subdomain", self.path());
        let _: Value = api
            .send(
                api.request(Method::POST, &url)
                    .json(&json!({"enabled":enabled, "previews_enabled":false})),
            )
            .await?;
        Ok(())
    }

    /// An upload keeps every secret of the version before it, whatever its
    /// `keep_bindings` says, so each secret `bindings` does not list is
    /// [deleted by name](https://developers.cloudflare.com/api/workers/secrets/methods/delete/).
    /// A deletion makes a version without the upload's annotations.
    async fn forget_secrets(&self, api: &Api, bindings: &Value) -> Result<bool> {
        #[derive(Deserialize)]
        struct Secret {
            name: String,
        }
        let path = format!("{}/secrets", self.path());
        let bound: Vec<Secret> = api.get(&path).await?;
        let declared = |name: &str| {
            bindings.as_array().is_some_and(|all| {
                all.iter()
                    .any(|b| b["name"] == name && b["type"] == crate::values::SECRET_TEXT)
            })
        };
        let mut forgot = false;
        for secret in bound.iter().filter(|secret| !declared(&secret.name)) {
            let name: String = secret
                .name
                .bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        char::from(b).to_string()
                    }
                    other => format!("%{other:02X}"),
                })
                .collect();
            let request = api
                .request(Method::DELETE, &format!("{path}/{name}"))
                .query(&[("url_encoded", "true")]);
            let _: Value = api.send(request).await?;
            forgot = true;
        }
        Ok(forgot)
    }

    async fn managed(
        &self,
        api: &Api,
        may_write: impl Fn(&Evidence) -> bool,
    ) -> Result<Option<ScriptAttrs>> {
        Ok(self.current(api, may_write).await?.0)
    }

    async fn current(
        &self,
        api: &Api,
        may_write: impl Fn(&Evidence) -> bool,
    ) -> Result<(Option<ScriptAttrs>, WorkerRecord)> {
        match self.read(api).await? {
            Some((attrs, evidence, worker)) if may_write(&evidence) => Ok((Some(attrs), worker)),
            Some(_) => Err(self.conflict()),
            None => Ok((None, WorkerRecord::default())),
        }
    }

    fn tags(&self, carried: Vec<String>, marks: [String; 4]) -> Result<(Vec<String>, bool)> {
        let (ours, mut tags): (Vec<_>, Vec<_>) =
            (carried.into_iter()).partition(|tag| MARKS.iter().any(|mark| tag.starts_with(mark)));
        let (name, theirs) = (&self.name, tags.len());
        if let over @ 1.. = (theirs + marks.len()).saturating_sub(10) {
            return Err(Error::conflict(format!(
                "Worker {name} carries {theirs} tags that are not Spelter's, and Cloudflare allows ten with Spelter's four. Remove {over} of them"
            )));
        }
        let differ = ours.len() != marks.len() || marks.iter().any(|mark| !ours.contains(mark));
        tags.extend(marks);
        Ok((tags, differ))
    }

    async fn tag(&self, api: &Api, tags: &[String]) -> Result<()> {
        let request = api.request(Method::PATCH, &self.worker_path());
        let _: Value = api.send(request.json(&json!({"tags": tags}))).await?;
        Ok(())
    }

    async fn parent(&self, api: &Api) -> Result<Parent> {
        let tags = self.worker(api).await?.map(|worker| worker.tags);
        Ok(Parent {
            kind: <WorkerScript as spelter::Resource>::TYPE.to_owned(),
            address: self.path(),
            mark: owner_mark(tags.iter().flatten()),
        })
    }

    async fn read(&self, api: &Api) -> Result<Option<(ScriptAttrs, Evidence, WorkerRecord)>> {
        let Some(mut worker) = self.worker(api).await? else {
            return Ok(None);
        };
        let evidence = Evidence {
            mark: Mark {
                instance: owner_mark(&worker.tags).instance,
                ..Mark::default()
            },
            writes: Marks {
                instance: true,
                ..Marks::NONE
            },
            never_taken: Some(format!(
                "the owner of Worker {} (choose another name or remove the existing script first)",
                self.name
            )),
            ..Evidence::default()
        };
        let path = self.path();
        let deployments = match api.get(&format!("{path}/deployments")).await {
            Err(error) if error.kind() == ErrorKind::NotFound => Deployments::default(),
            found => found?,
        };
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
                // The deprecated script version schema omits annotations. The Workers version schema includes them.
                // https://developers.cloudflare.com/api/workers/legacy/scripts/versions/methods/get/
                // https://developers.cloudflare.com/api/workers/versions/methods/get/
                let info: Value = api
                    .get(&format!(
                        "/accounts/{}/workers/workers/{}/versions/{id}",
                        self.account_id, self.name
                    ))
                    .await?;
                let mut bindings = info["bindings"].as_array().into_iter().flatten();
                worker.schemas = bindings
                    .find(|binding| binding["name"] == crate::binding::SCHEMAS_VAR)
                    .and_then(|binding| binding["text"].as_str().map(str::to_owned));
                let digest = info["annotations"]["workers/message"]
                    .as_str()
                    .and_then(|message| message.strip_prefix("spelter:"))
                    .map(str::to_owned);
                (Some(id.clone()), digest)
            }
        };
        let attrs = ScriptAttrs {
            service: self.clone(),
            version,
            digest,
            workers_dev: worker.subdomain.enabled,
            preview_urls: worker.subdomain.previews_enabled,
        };
        Ok(Some((attrs, evidence, worker)))
    }
}

pub(crate) const OWNER_TAG: &str = "spelter-owner-";
const MARKS: [&str; 4] = [OWNER_TAG, "spelter-stack-", "spelter-stage-", "spelter-id-"];

fn carries(owner: &str, mark: &Mark) -> bool {
    mark.instance.is_some() && mark.instance.as_deref() == owner.strip_prefix(OWNER_TAG)
}

pub(crate) fn owner_mark(tags: impl IntoIterator<Item = impl AsRef<str>> + Clone) -> Mark {
    let [instance, stack, stage, id] = MARKS.map(|prefix| {
        let mut values = (tags.clone().into_iter())
            .filter_map(|tag| tag.as_ref().strip_prefix(prefix).map(str::to_owned));
        values.next().filter(|_| values.next().is_none())
    });
    Mark {
        stack,
        stage,
        id,
        instance,
        written_by_spelter: false,
    }
}

async fn worker_record(api: &Api, path: &str) -> Result<Option<WorkerRecord>> {
    match api.get(path).await {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

pub(crate) async fn tags_of(api: &Api, account: &str, script: &str) -> Result<Vec<String>> {
    let path = format!("/accounts/{account}/workers/workers/{script}");
    Ok(worker_record(api, &path)
        .await?
        .map(|w| w.tags)
        .unwrap_or_default())
}

#[derive(Default, Deserialize)]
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

#[derive(Debug, Default, Deserialize)]
struct WorkerRecord {
    #[serde(default)]
    id: String,
    #[serde(default, deserialize_with = "nullable")]
    tags: Vec<String>,
    #[serde(default, deserialize_with = "nullable")]
    subdomain: Subdomain,
    #[serde(default, deserialize_with = "nullable")]
    tail_consumers: Vec<TailConsumer>,
    /// Of its live version.
    #[serde(skip)]
    schemas: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TailConsumer {
    name: String,
}

impl WorkerRecord {
    fn tailed_by(&self) -> Vec<String> {
        let mut names: Vec<String> = (self.tail_consumers.iter())
            .map(|consumer| consumer.name.clone())
            .collect();
        names.sort_unstable();
        names
    }
}

fn nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de> + Default>(
    found: D,
) -> std::result::Result<T, D::Error> {
    Ok(Option::deserialize(found)?.unwrap_or_default())
}

#[derive(Debug, Default, Deserialize)]
struct Subdomain {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    previews_enabled: bool,
}

impl Provider<WorkerScript> for Cloudflare {
    fn logs(
        &self,
        target: Observe<'_, WorkerScript>,
        query: spelter::LogQuery,
    ) -> Result<Option<spelter::LogStream>> {
        logs::source(self, target, query).map(Some)
    }

    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        worker_description(
            r,
            &disclosed!(WorkerScriptProps {
                resources, logs, workers_dev_subdomain;
                account_id, name, bundle, compatibility_date, assets, vars, cpu_ms, subrequests
            }),
            "bundle",
            Some("assets"),
        )
    }
    fn physical_key(&self, id: Identity<'_>, props: &WorkerScriptProps) -> Result<String> {
        let service = props.service(id);
        service.validate()?;
        Ok(service.path())
    }

    async fn plan(&self, req: Planning<'_, WorkerScript>) -> Result<Forecast<WorkerScript>> {
        let mut forecast = req.forecast();
        if let Some(props) = req.props {
            validate_bindings(&props.resources, &props.compatibility_date)?;
            if props
                .resources
                .keys()
                .any(|key| props.vars.contains_key(key))
            {
                return Err(Error::invalid("conflicting Worker bindings"));
            }
            let service = props.service(req.identity);
            service.validate()?;
            if let Some(subdomain) = &props.workers_dev_subdomain {
                self.require_general_deploy()?;
                service
                    .check_subdomain(self.api().await?, subdomain)
                    .await?;
            }
            let public = props.workers_dev_subdomain.is_some();
            let digest = props.digest();
            tags(req.identity)?;
            if let Some(prior) = req.prior
                && prior.props.account_id == props.account_id
                && prior.props.name == props.name
                && prior.props.digest() == digest
                && prior.attrs.digest.as_ref() == Some(&digest)
                && prior.props.workers_dev_subdomain == props.workers_dev_subdomain
                && prior.attrs.workers_dev == public
                && !prior.attrs.preview_urls
            {
                return Ok(Forecast::none());
            }
            props.upload_parts()?;
            forecast = forecast
                .know(|w| &w.service, &service)
                .know(|w| &w.digest, &Some(digest))
                .know(|w| &w.workers_dev, &public)
                .know(|w| &w.preview_urls, &false);
        }
        Ok(forecast)
    }

    async fn observe(&self, req: Observe<'_, WorkerScript>) -> Result<Option<Found<ScriptAttrs>>> {
        let service = req.props.service(req.identity);
        let found = service.read(self.api().await?).await?;
        Ok(found.map(|(attrs, evidence, _)| Found::new(attrs, evidence)))
    }

    async fn apply(&self, req: Apply<'_, WorkerScript>) -> Result<ScriptAttrs> {
        let api = self.api().await?;
        let p = req.props;
        let service = p.service(req.identity);
        let digest = p.digest();
        if let Some(subdomain) = &p.workers_dev_subdomain {
            self.require_general_deploy()?;
            service.check_subdomain(api, subdomain).await?;
        }
        let public = p.workers_dev_subdomain.is_some();
        let may_write = |evidence: &Evidence| req.may_write(evidence);
        let (mut current, carried) = service.current(api, may_write).await?;
        let (marked, _) = service.tags(carried.tags, tags(req.identity)?)?;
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
            .is_some_and(|a| a.preview_urls || (a.workers_dev && !public))
        {
            self.require_general_deploy()?;
            service.set_route(api, false).await?;
            current = service.managed(api, may_write).await?;
            if current
                .as_ref()
                .is_none_or(|a| a.workers_dev || a.preview_urls)
            {
                return Err(Error::not_ready(
                    "waiting for Cloudflare to disable public URLs",
                ));
            }
        }
        if current
            .as_ref()
            .is_none_or(|a| a.digest.as_ref() != Some(&digest))
        {
            let mut metadata = p.metadata();
            metadata["tags"] = json!(marked);
            metadata["annotations"] = json!({"workers/message":format!("spelter:{digest}")});
            let (form, assets) = p.upload_parts()?;
            if self.publication.is_none() && current.is_none() {
                service.create(api, &tags(req.identity)?).await?;
            }
            if let Some(assets) = assets {
                let version = current.as_ref().and_then(|w| w.version.as_ref());
                let (jwt, latest) = service
                    .upload_assets(api, assets, may_write, version)
                    .await?;
                metadata["assets"] = json!({"jwt":jwt,"config":{}});
                if (latest.workers_dev && !public) || latest.preview_urls {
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
        let deployed = async || {
            service
                .managed(api, may_write)
                .await?
                .filter(|a| a.digest.as_ref() == Some(&digest))
                .ok_or_else(|| {
                    Error::not_ready("waiting for Cloudflare to report the deployed Worker version")
                })
        };
        let mut attrs = deployed().await?;
        if attrs.workers_dev != public || attrs.preview_urls {
            self.require_general_deploy()?;
            if let Some(subdomain) = &p.workers_dev_subdomain {
                service.check_subdomain(api, subdomain).await?;
            }
            service.set_route(api, public).await?;
            attrs = deployed().await?;
            if attrs.workers_dev != public || attrs.preview_urls {
                return Err(Error::not_ready(
                    "waiting for Cloudflare to report Worker URL settings",
                ));
            }
        }
        Ok(attrs)
    }

    async fn delete(&self, req: Delete<'_, WorkerScript>) -> Result<()> {
        self.require_general_deploy()?;
        let api = self.api().await?;
        let service = req.props.service(req.identity);
        if service
            .managed(api, |evidence| req.may_write(evidence))
            .await?
            .is_none()
        {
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
        service.delete(api).await
    }
}

#[cfg(test)]
mod binding_tests;
#[cfg(test)]
mod conformance;
#[cfg(test)]
mod container_tests;
#[cfg(test)]
mod deploy_tests;
#[cfg(test)]
pub(crate) mod plain_tests;
#[cfg(test)]
mod proof_tests;
#[cfg(test)]
mod refused;
#[cfg(test)]
mod search_tests;
#[cfg(any(test, feature = "testing"))]
pub mod simulator;
#[cfg(test)]
mod tests;
