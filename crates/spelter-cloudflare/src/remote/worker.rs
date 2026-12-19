use std::collections::BTreeMap;
use std::path::Path;

use reqwest::{
    Method,
    multipart::{Form, Part},
};
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{Artifact, Error, Found, Identity, Result};

use super::api::Api;
use super::{Cloudflare, Service};
use crate::binding::{Allow, Binding, QUEUES_VAR, Secrets, queue_handlers};
use crate::worker::{WorkerAttrs, WorkerProps};

pub(crate) fn script_name(identity: Identity<'_>) -> String {
    crate::local::name(identity)
}

pub(crate) fn owner_tag(identity: Identity<'_>) -> String {
    format!("spelter-owner-{}", identity.instance)
}

fn service(identity: Identity<'_>, account: &str) -> Service {
    Service {
        account_id: account.to_owned(),
        name: script_name(identity),
        owner: owner_tag(identity),
    }
}

pub(crate) fn service_name(name: &str, props: &WorkerProps) -> Option<String> {
    props
        .events
        .iter()
        .any(|event| event == "fetch")
        .then(|| name.to_owned())
}

pub(crate) fn metadata(
    identity: Identity<'_>,
    props: &WorkerProps,
    allow: Vec<Allow>,
    secrets: &Secrets,
) -> Result<Value> {
    let (bindings, deliveries) = crate::local::bindings(allow)?;
    let mut all: BTreeMap<String, Value> = BTreeMap::new();
    for (name, binding) in bindings {
        let mut value = json!(binding);
        value["name"] = json!(name);
        all.insert(name, value);
    }
    for name in secrets.keys() {
        all.insert(
            name.clone(),
            json!({"name": name, "type": crate::values::SECRET_TEXT}),
        );
    }
    let queues = queue_handlers(&deliveries);
    for (name, text) in [
        ("SPELTER_FUNCTION", Some(identity.id)),
        ("SPELTER_STAGE", Some(identity.stage)),
        (QUEUES_VAR, queues.as_deref()),
    ] {
        let Some(text) = text else { continue };
        all.insert(
            name.to_owned(),
            json!(crate::Allowed {
                name: name.to_owned(),
                binding: Binding::PlainText {
                    text: text.to_owned()
                },
            }),
        );
    }
    let mut metadata = json!({
        "main_module": "index.js",
        "compatibility_date": props.compatibility_date,
        "bindings": all.into_values().collect::<Vec<_>>(),
    });
    if let Some(cpu) = props.cpu_ms {
        metadata["limits"]["cpu_ms"] = json!(cpu);
    }
    if let Some(requests) = props.subrequests {
        metadata["limits"]["subrequests"] = json!(requests);
    }
    if let Some(enabled) = props.logs {
        metadata["observability"] = json!({
            "enabled": enabled,
            "logs": {"enabled": enabled, "persist": enabled, "invocation_logs": false}
        });
    }
    Ok(metadata)
}

fn modules(module: &Artifact) -> Result<Form> {
    let mut form = Form::new();
    for (path, bytes) in module.read_dir()? {
        let name = path
            .to_str()
            .ok_or_else(|| Error::invalid("a module path is not UTF-8"))?
            .replace('\\', "/");
        let mime = match Path::new(&name).extension().and_then(|e| e.to_str()) {
            Some("js") => "application/javascript+module",
            Some("wasm") => "application/wasm",
            _ => {
                return Err(Error::invalid(format!(
                    "unexpected file {name} in the Worker module"
                )));
            }
        };
        form = form.part(
            name.clone(),
            Part::bytes(bytes).file_name(name).mime_str(mime)?,
        );
    }
    Ok(form)
}

pub(crate) fn digest(metadata: &Value, props: &WorkerProps) -> String {
    Artifact::content_digest(json!([metadata, props.module.digest, props.crons]).to_string())
}

/// A secret binding carries its text, as `wrangler deploy --secrets-file`
/// sends it and the upload reference lists it,
/// <https://developers.cloudflare.com/api/resources/workers/subresources/scripts/methods/update/>.
fn with_secrets(mut metadata: Value, secrets: &Secrets) -> Value {
    if let Some(bindings) = metadata["bindings"].as_array_mut() {
        for binding in bindings {
            if let Some(secret) = binding["name"].as_str().and_then(|name| secrets.get(name))
                && binding["type"] == crate::values::SECRET_TEXT
            {
                binding["text"] = json!(secret.expose());
            }
        }
    }
    metadata
}

impl Cloudflare {
    async fn workers_dev(&self, api: &Api, account: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Subdomain {
            subdomain: String,
        }
        let found: Subdomain = api
            .get(&format!("/accounts/{account}/workers/subdomain"))
            .await?;
        Ok(found.subdomain)
    }

    pub(crate) async fn worker_url(&self, name: &str, public: bool) -> Result<Option<String>> {
        if !public {
            return Ok(None);
        }
        let account = self.account_id()?;
        let subdomain = self.workers_dev(self.api().await?, &account).await?;
        Ok(Some(format!("https://{name}.{subdomain}.workers.dev")))
    }

    pub(crate) async fn worker_observe(
        &self,
        identity: Identity<'_>,
        props: &WorkerProps,
    ) -> Result<Option<Found<WorkerAttrs>>> {
        let account = self.account_id()?;
        let service = service(identity, &account);
        let api = self.api().await?;
        let Some(found) = service.observe(api).await? else {
            return Ok(None);
        };
        let script = found.attrs;
        let attrs = WorkerAttrs {
            url: self
                .worker_url(&service.name, props.public && script.workers_dev)
                .await?,
            digest: script.digest.unwrap_or_default(),
            owner: service.owner,
            service: service_name(&service.name, props),
            version: script.version,
            account_id: Some(account),
            config: None,
            public: script.workers_dev,
            fixtures: None,
            name: service.name,
        };
        Ok(Some(Found {
            attrs,
            holder: found.holder,
        }))
    }

    pub(crate) async fn worker_apply(
        &self,
        identity: Identity<'_>,
        props: &WorkerProps,
        allow: Vec<Allow>,
        secrets: &Secrets,
        given_changed: bool,
    ) -> Result<WorkerAttrs> {
        self.require_general_deploy()?;
        let account = self.account_id()?;
        let api = self.api().await?;
        let service = service(identity, &account);
        let mut metadata = metadata(identity, props, allow, secrets)?;
        let digest = digest(&metadata, props);
        let current = service.managed(api).await?;
        metadata["tags"] = json!([service.owner]);
        metadata["annotations"] = json!({"workers/message": format!("spelter:{digest}")});
        let upload = async || {
            let form = modules(&props.module)?.part(
                "metadata",
                Part::text(with_secrets(metadata.clone(), secrets).to_string())
                    .mime_str("application/json")?,
            );
            api.send::<Value>(api.request(Method::PUT, &service.path()).multipart(form))
                .await
        };
        if current
            .as_ref()
            .is_none_or(|a| a.digest.as_ref() != Some(&digest))
            || (given_changed && !secrets.is_empty())
        {
            upload().await?;
        }
        if service.forget_secrets(api, &metadata["bindings"]).await? {
            upload().await?;
        }
        let deployed = service
            .managed(api)
            .await?
            .filter(|a| a.digest.as_ref() == Some(&digest))
            .ok_or_else(|| {
                Error::not_ready("waiting for Cloudflare to report the deployed Worker")
            })?;
        if deployed.workers_dev != props.public || deployed.preview_urls {
            service.set_route(api, props.public).await?;
        }
        #[derive(Deserialize)]
        struct Schedules {
            #[serde(default)]
            schedules: Vec<Schedule>,
        }
        #[derive(Deserialize)]
        struct Schedule {
            cron: String,
        }
        let schedules = format!("{}/schedules", service.path());
        let current: Schedules = api.get(&schedules).await?;
        let mut current: Vec<String> = current.schedules.into_iter().map(|s| s.cron).collect();
        let mut wanted = props.crons.clone();
        current.sort();
        wanted.sort();
        if current != wanted {
            let body: Vec<Value> = props
                .crons
                .iter()
                .map(|cron| json!({"cron": cron}))
                .collect();
            let _: Value = api
                .send(api.request(Method::PUT, &schedules).json(&body))
                .await?;
        }
        Ok(WorkerAttrs {
            url: self.worker_url(&service.name, props.public).await?,
            service: service_name(&service.name, props),
            owner: service.owner,
            name: service.name,
            digest,
            version: deployed.version,
            account_id: Some(account),
            config: None,
            public: props.public,
            fixtures: None,
        })
    }

    /// Cloudflare refuses to delete a script that still consumes a queue
    /// (code 10064, seen on the service on 2026-12-19) unless the request sets
    /// [`force`](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/methods/delete/).
    pub(crate) async fn worker_delete(&self, identity: Identity<'_>) -> Result<()> {
        self.require_general_deploy()?;
        let account = self.account_id()?;
        let api = self.api().await?;
        let service = service(identity, &account);
        if service.managed(api).await?.is_none() {
            return Ok(());
        }
        service.delete(api).await
    }
}
