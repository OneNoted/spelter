//! A Worker on Cloudflare: the stack's module uploaded under the Worker's
//! name, with its bindings, its schedules and, if the program asked, its
//! `workers.dev` address. The consumers of the queues it handles are
//! resources of their own, declared beside it (see `consumer`).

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
use super::{Cloudflare, ScriptAttrs, Service};
use crate::binding::{Allow, Binding, QUEUES_VAR, Secrets, queue_handlers};
use crate::worker::{WorkerAttrs, WorkerProps};

/// The name of a Worker on Cloudflare, from the stack, stage and ID.
pub(crate) fn script_name(identity: Identity<'_>) -> String {
    crate::local::name(identity)
}

/// The tag that marks a Worker script as this instance's.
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

/// The name a service binding calls a Worker by, when it has an HTTP
/// handler.
pub(crate) fn service_name(name: &str, props: &WorkerProps) -> Option<String> {
    props
        .events
        .iter()
        .any(|event| event == "fetch")
        .then(|| name.to_owned())
}

/// The upload's metadata, without what names this upload or its secrets:
/// the same for the same module, settings and bindings. Which handler
/// each consumed queue's batches go to is a plain variable; the consumers
/// themselves are resources of their own. Each secret is named, as a
/// `secret_text` binding without its text; [`with_secrets`] adds the text
/// to the upload alone.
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

/// Every file of the module, as the modules of one upload.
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

/// The metadata of the upload itself: each secret binding with its text,
/// as `wrangler deploy --secrets-file` sends it and the upload reference
/// lists it, <https://developers.cloudflare.com/api/resources/workers/subresources/scripts/methods/update/>.
/// There, `keep_bindings` lists the kinds of binding kept from the previous
/// upload, and Wrangler sends it for secrets so that a deploy never removes
/// one. Spelter sends none, so a secret the program no longer declares
/// should be gone from the Worker; that is not yet checked on a live
/// account. The result holds secrets: send it, and never print or store it.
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
        let attrs = |script: ScriptAttrs| -> Result<WorkerAttrs> {
            Ok(WorkerAttrs {
                url: None,
                digest: script.digest.unwrap_or_default(),
                owner: service.owner.clone(),
                service: service_name(&service.name, props),
                version: script.version,
                account_id: Some(account.clone()),
                config: None,
                public: script.workers_dev && props.public,
                fixtures: None,
                name: service.name.clone(),
            })
        };
        let mut attrs = attrs(found.attrs)?;
        if attrs.public {
            attrs.url = self.worker_url(&attrs.name, true).await?;
        }
        Ok(Some(Found {
            attrs,
            holder: found.holder,
        }))
    }

    /// Upload the Worker when what it runs, its settings or its bindings
    /// differ from what Cloudflare reports, or when it is given a secret
    /// and what it is given changed: the digest names its secrets and not
    /// their values, so a new value of a secret is known only from the
    /// engine's fingerprints.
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
        if current
            .as_ref()
            .is_none_or(|a| a.digest.as_ref() != Some(&digest))
            || (given_changed && !secrets.is_empty())
        {
            metadata["tags"] = json!([service.owner]);
            metadata["annotations"] = json!({"workers/message": format!("spelter:{digest}")});
            let form = modules(&props.module)?.part(
                "metadata",
                Part::text(with_secrets(metadata, secrets).to_string())
                    .mime_str("application/json")?,
            );
            let _: Value = api
                .send(api.request(Method::PUT, &service.path()).multipart(form))
                .await?;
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

    /// Delete the script. The consumers of the queues it handled are
    /// resources of their own and go first; a script that still consumes
    /// a queue, or that a domain routes to, Cloudflare refuses to delete.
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
