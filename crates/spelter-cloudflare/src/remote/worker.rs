//! A Worker on Cloudflare: the stack's module uploaded under the Worker's
//! name, with its bindings, its queue consumers, its schedules and, if the
//! program asked, its `workers.dev` address.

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
use crate::binding::{Allow, Binding, Delivery};
use crate::worker::{WorkerAttrs, WorkerProps};

/// The name of a Worker on Cloudflare, from the stack, stage and ID.
pub(crate) fn script_name(identity: Identity<'_>) -> String {
    crate::local::name(identity)
}

fn service(identity: Identity<'_>, account: &str) -> Service {
    Service {
        account_id: account.to_owned(),
        name: script_name(identity),
        owner: format!("spelter-owner-{}", identity.instance),
    }
}

/// The upload's metadata, without what names this upload: the same for
/// the same module, settings and bindings.
pub(crate) fn metadata(
    identity: Identity<'_>,
    props: &WorkerProps,
    allow: Vec<Allow>,
) -> Result<(Value, Vec<Delivery>)> {
    let (bindings, deliveries) = crate::local::bindings(allow)?;
    let mut all: BTreeMap<String, Value> = BTreeMap::new();
    for (name, binding) in bindings {
        let mut value = json!(binding);
        value["name"] = json!(name);
        all.insert(name, value);
    }
    for (name, text) in [
        ("SPELTER_FUNCTION", identity.id),
        ("SPELTER_STAGE", identity.stage),
    ] {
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
    Ok((metadata, deliveries))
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

#[derive(Deserialize)]
struct Consumer {
    consumer_id: String,
    #[serde(default)]
    script_name: Option<String>,
}

#[derive(Deserialize)]
struct QueueRecord {
    queue_id: String,
    #[serde(default)]
    consumers: Vec<Consumer>,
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
        attrs: Option<&WorkerAttrs>,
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
                version: script.version,
                account_id: Some(account.clone()),
                config: None,
                consumes: attrs.map(|a| a.consumes.clone()).unwrap_or_default(),
                public: script.workers_dev && props.public,
                fixtures: None,
                name: service.name.clone(),
            })
        };
        let mut found = match found {
            Found::Owned(script) => Found::Owned(attrs(script)?),
            Found::Unowned(script) => Found::Unowned(attrs(script)?),
        };
        if let Found::Owned(attrs) | Found::Unowned(attrs) = &mut found
            && attrs.public
        {
            attrs.url = self.worker_url(&attrs.name, true).await?;
        }
        Ok(Some(found))
    }

    pub(crate) async fn worker_apply(
        &self,
        identity: Identity<'_>,
        props: &WorkerProps,
        allow: Vec<Allow>,
        recorded: Option<&WorkerAttrs>,
    ) -> Result<WorkerAttrs> {
        self.require_general_deploy()?;
        let account = self.account_id()?;
        let api = self.api().await?;
        let service = service(identity, &account);
        let (mut metadata, deliveries) = metadata(identity, props, allow)?;
        let digest = digest(&metadata, props);
        let current = service.managed(api).await?;
        if current
            .as_ref()
            .is_none_or(|a| a.digest.as_ref() != Some(&digest))
        {
            metadata["tags"] = json!([service.owner]);
            metadata["annotations"] = json!({"workers/message": format!("spelter:{digest}")});
            let form = modules(&props.module)?.part(
                "metadata",
                Part::text(metadata.to_string()).mime_str("application/json")?,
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
        let schedules: Vec<Value> = props
            .crons
            .iter()
            .map(|cron| json!({"cron": cron}))
            .collect();
        let _: Value = api
            .send(
                api.request(Method::PUT, &format!("{}/schedules", service.path()))
                    .json(&schedules),
            )
            .await?;
        let consumes = self
            .consumers(api, &account, &service.name, &deliveries, recorded)
            .await?;
        Ok(WorkerAttrs {
            url: self.worker_url(&service.name, props.public).await?,
            name: service.name,
            digest,
            version: deployed.version,
            account_id: Some(account),
            config: None,
            consumes,
            public: props.public,
            fixtures: None,
        })
    }

    /// Make the Worker the consumer of exactly the queues it handles, and
    /// return their IDs.
    async fn consumers(
        &self,
        api: &Api,
        account: &str,
        script: &str,
        deliveries: &[Delivery],
        recorded: Option<&WorkerAttrs>,
    ) -> Result<Vec<String>> {
        let mut wanted = Vec::new();
        for Delivery::QueueConsumer {
            queue_name,
            queue_id,
        } in deliveries
        {
            let id = queue_id
                .clone()
                .ok_or_else(|| Error::invalid(format!("the queue {queue_name} has no ID yet")))?;
            wanted.push(id);
        }
        let mut queues = recorded.map(|a| a.consumes.clone()).unwrap_or_default();
        queues.extend(wanted.iter().cloned());
        queues.sort();
        queues.dedup();
        for queue in queues {
            let path = format!("/accounts/{account}/queues/{queue}");
            let record: QueueRecord = match api.get(&path).await {
                Ok(record) => record,
                // A queue deleted since is not consumed.
                Err(_) if !wanted.contains(&queue) => continue,
                Err(error) => return Err(error),
            };
            let ours = record
                .consumers
                .iter()
                .find(|c| c.script_name.as_deref() == Some(script));
            match (wanted.contains(&record.queue_id), ours) {
                (true, None) => {
                    let _: Value = api
                        .send(
                            api.request(Method::POST, &format!("{path}/consumers"))
                                .json(&json!({"script_name": script, "type": "worker"})),
                        )
                        .await?;
                }
                (false, Some(consumer)) => {
                    let _: Value = api
                        .send(api.request(
                            Method::DELETE,
                            &format!("{path}/consumers/{}", consumer.consumer_id),
                        ))
                        .await?;
                }
                _ => {}
            }
        }
        Ok(wanted)
    }

    pub(crate) async fn worker_delete(
        &self,
        identity: Identity<'_>,
        recorded: Option<&WorkerAttrs>,
    ) -> Result<()> {
        self.require_general_deploy()?;
        let account = self.account_id()?;
        let api = self.api().await?;
        let service = service(identity, &account);
        if service.managed(api).await?.is_none() {
            return Ok(());
        }
        // Stop consuming before the script goes; a queue keeps its consumer
        // otherwise. Without a record, look at every queue.
        let queues = match recorded {
            Some(attrs) => attrs.consumes.clone(),
            None => {
                #[derive(Deserialize)]
                struct Listed {
                    queue_id: String,
                }
                let all: Vec<Listed> = api.get(&format!("/accounts/{account}/queues")).await?;
                all.into_iter().map(|q| q.queue_id).collect()
            }
        };
        let none = WorkerAttrs {
            consumes: queues,
            ..WorkerAttrs::placeholder()
        };
        self.consumers(api, &account, &service.name, &[], Some(&none))
            .await?;
        let _: Value = api
            .send(api.request(Method::DELETE, &service.path()))
            .await?;
        Ok(())
    }
}

impl WorkerAttrs {
    fn placeholder() -> Self {
        WorkerAttrs {
            name: String::new(),
            url: None,
            digest: String::new(),
            version: None,
            account_id: None,
            config: None,
            consumes: Vec::new(),
            public: false,
            fixtures: None,
        }
    }
}
