//! A queue's consumer on Cloudflare: which Worker the queue delivers to,
//! and how.

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{
    Apply, Contents, Delete, Error, ErrorKind, Forecast, Found, Identity, Inside, Observe,
    Planning, Result,
};

use super::Cloudflare;
use super::api::Api;
use crate::queues::{Consumer, ConsumerAttrs, ConsumerProps};

/// Every prop of a consumer.
const CONSUMER_PROPS: [&str; 8] = [
    "queue",
    "script",
    "batch_size",
    "batch_window",
    "max_retries",
    "retry_delay",
    "max_concurrency",
    "dead_letter_queue",
];

#[derive(Deserialize)]
struct QueueRecord {
    queue_id: String,
    queue_name: String,
}

#[derive(Deserialize)]
struct ConsumerRecord {
    consumer_id: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    script_name: Option<String>,
}

/// The queue called `name`, if the account has one.
async fn find_queue(api: &Api, account: &str, name: &str) -> Result<Option<QueueRecord>> {
    let request = api
        .request(Method::GET, &format!("/accounts/{account}/queues"))
        .query(&[("name", name)]);
    let found: Vec<QueueRecord> = api.send(request).await?;
    Ok(found.into_iter().find(|queue| queue.queue_name == name))
}

/// The Worker consumer of the queue, if it has one. A queue has at most
/// one.
async fn worker_consumer(
    api: &Api,
    account: &str,
    queue: &QueueRecord,
) -> Result<Option<ConsumerRecord>> {
    let path = format!("/accounts/{account}/queues/{}/consumers", queue.queue_id);
    let all: Vec<ConsumerRecord> = api.get(&path).await?;
    Ok(all
        .into_iter()
        .find(|consumer| consumer.kind.as_deref().is_none_or(|kind| kind == "worker")))
}

/// The ID of the Worker of this stack and stage whose script is `script`,
/// if it is one: its name begins with the stack's, Spelter tagged it, and
/// the plain variables Spelter gives every Worker say this stage and
/// which Worker it is. Only a refusal's wording rests on it.
async fn stack_worker(
    api: &Api,
    account: &str,
    script: &str,
    identity: Identity<'_>,
) -> Result<Option<String>> {
    let stack: String = identity
        .stack
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if !script.starts_with(&format!("{stack}-")) {
        return Ok(None);
    }
    let path = format!("/accounts/{account}/workers/workers/{script}");
    let worker: Value = match api.get(&path).await {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let tagged = worker["tags"].as_array().is_some_and(|tags| {
        tags.iter().any(|tag| {
            tag.as_str()
                .is_some_and(|tag| tag.starts_with("spelter-owner-"))
        })
    });
    if !tagged {
        return Ok(None);
    }
    let version: Value = api.get(&format!("{path}/versions/latest")).await?;
    let text = |name: &str| {
        version["bindings"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|binding| binding["name"] == name && binding["type"] == "plain_text")
            .and_then(|binding| binding["text"].as_str())
    };
    if text("SPELTER_STAGE") != Some(identity.stage) {
        return Ok(None);
    }
    Ok(text("SPELTER_FUNCTION").map(str::to_owned))
}

/// The refusal of a new consumer whose queue already delivers to the
/// Worker `worker` of this stack.
fn held_by(queue: &str, worker: &str) -> Error {
    let named = if worker.contains('/') {
        format!("/{worker}")
    } else {
        worker.to_owned()
    };
    Error::conflict(format!(
        "the queue {queue} delivers to {worker}, a Worker of this stack, and a queue delivers to one Worker. If this consumer's Worker is {worker} renamed, write `.renamed_from(\"{named}\")` on it; if it takes the queue over from {worker}, give its handler for the queue `.consumer_renamed_from(\"{named}\")`"
    ))
}

fn attrs(account: &str, queue: &QueueRecord, consumer: &ConsumerRecord) -> ConsumerAttrs {
    ConsumerAttrs {
        queue: queue.queue_name.clone(),
        script: consumer.script_name.clone().unwrap_or_default(),
        consumer_id: Some(consumer.consumer_id.clone()),
        queue_id: Some(queue.queue_id.clone()),
        account_id: Some(account.to_owned()),
    }
}

/// What Cloudflare's API takes for a Worker consumer: the script, its
/// settings, and the dead-letter queue. A setting left out takes
/// Cloudflare's default.
fn body(props: &ConsumerProps) -> Value {
    let mut settings = json!({});
    for (key, value) in [
        ("batch_size", props.batch_size),
        ("max_retries", props.max_retries),
        ("retry_delay", props.retry_delay),
        ("max_concurrency", props.max_concurrency),
        (
            "max_wait_time_ms",
            props.batch_window.map(|seconds| seconds * 1000),
        ),
    ] {
        if let Some(value) = value {
            settings[key] = json!(value);
        }
    }
    let mut body = json!({"type": "worker", "script_name": props.script, "settings": settings});
    if let Some(queue) = &props.dead_letter_queue {
        body["dead_letter_queue"] = json!(queue);
    }
    body
}

fn delivery(account: &str, queue: &str, id: &str, script: &str) -> Inside {
    Inside::at(format!(
        "delivery from queue {queue} to Worker {script} by consumer {id} in account {account}"
    ))
}

fn ends_delivery(attrs: &ConsumerAttrs) -> Contents {
    let mut contents = Contents::default();
    if let (Some(account), Some(id)) = (&attrs.account_id, &attrs.consumer_id) {
        contents
            .objects
            .push(delivery(account, &attrs.queue, id, &attrs.script));
    }
    contents
}

impl Cloudflare {
    pub(crate) async fn worker_contents(&self, script: Option<&str>) -> Result<Contents> {
        #[derive(Deserialize)]
        struct Queue {
            queue_name: String,
            consumers: Vec<ConsumerRecord>,
        }
        let account = self.account_id()?;
        let api = self.api().await?;
        let queues: Vec<Queue> =
            super::resources::pages(api, &format!("/accounts/{account}/queues"), &[]).await?;
        let mut contents = Contents::default();
        for queue in queues {
            for consumer in queue.consumers {
                if let Some(name) = consumer.script_name.as_deref()
                    && script.is_none_or(|script| script == name)
                {
                    contents.waits.push(delivery(
                        &account,
                        &queue.queue_name,
                        &consumer.consumer_id,
                        name,
                    ));
                }
            }
        }
        contents.waits.sort_by(|a, b| a.address.cmp(&b.address));
        Ok(contents)
    }

    pub(crate) async fn consumer_contents(
        &self,
        request: Delete<'_, Consumer>,
    ) -> Result<Contents> {
        if request.attrs.is_none() {
            return Ok(Contents::default());
        }
        let current = self
            .consumer_observe(Observe {
                identity: request.identity,
                props: request.props,
                attrs: request.attrs,
            })
            .await?;
        Ok(current
            .map(|found| ends_delivery(&found.attrs))
            .unwrap_or_default())
    }

    pub(crate) async fn consumer_plan(
        &self,
        request: Planning<'_, Consumer>,
    ) -> Result<Forecast<Consumer>> {
        let mut forecast = request
            .forecast()
            .know(|c| &c.account_id, &Some(self.account_id()?));
        if let Some(props) = request.props {
            forecast = forecast
                .know(|c| &c.queue, &props.queue)
                .know(|c| &c.script, &props.script);
        }
        if let (Some(prior), Some(props)) = (request.prior, request.props)
            && props.queue == prior.props.queue
        {
            if let Some(current) = self
                .consumer_observe(Observe {
                    identity: request.identity,
                    props: prior.props,
                    attrs: Some(prior.attrs),
                })
                .await?
                && current.attrs.script != props.script
            {
                forecast = forecast.takes(ends_delivery(&current.attrs));
            }
            forecast = forecast
                .know(|c| &c.consumer_id, &prior.attrs.consumer_id)
                .know(|c| &c.queue_id, &prior.attrs.queue_id);
        }
        Ok(forecast)
    }

    pub(crate) async fn consumer_observe(
        &self,
        request: Observe<'_, Consumer>,
    ) -> Result<Option<Found<ConsumerAttrs>>> {
        let account = self.account_id()?;
        let api = self.api().await?;
        let Some(queue) = find_queue(api, &account, &request.props.queue).await? else {
            return Ok(None);
        };
        let Some(consumer) = worker_consumer(api, &account, &queue).await? else {
            return Ok(None);
        };
        let found = attrs(&account, &queue, &consumer);
        if let Some(recorded) = request.attrs {
            return Ok(
                (recorded.consumer_id.as_ref() == Some(&consumer.consumer_id))
                    .then(|| Found::ours(found)),
            );
        }
        // A consumer this resource never recorded, that delivers to another
        // Worker of this stack: adopting it would leave two resources with
        // one consumer, so say what the program means instead.
        if consumer.script_name.as_deref() != Some(request.props.script.as_str())
            && let Some(script) = &consumer.script_name
            && let Some(worker) = stack_worker(api, &account, script, request.identity).await?
        {
            return Err(held_by(&request.props.queue, &worker));
        }
        Ok(Some(Found::foreign(found)))
    }

    pub(crate) async fn consumer_apply(
        &self,
        request: Apply<'_, Consumer>,
    ) -> Result<ConsumerAttrs> {
        let account = self.account_id()?;
        let api = self.api().await?;
        let props = request.props;
        let queue = find_queue(api, &account, &props.queue)
            .await?
            .ok_or_else(|| {
                Error::not_found(format!(
                    "the queue {} does not exist. Plan again to create it",
                    props.queue
                ))
            })?;
        let path = format!("/accounts/{account}/queues/{}/consumers", queue.queue_id);
        let recorded = request.attrs.and_then(|a| a.consumer_id.as_ref());
        let saved: ConsumerRecord = match worker_consumer(api, &account, &queue).await? {
            None => {
                api.send(api.request(Method::POST, &path).json(&body(props)))
                    .await?
            }
            // Moved in state only, as when its Worker is renamed: the
            // consumer is as it was deployed.
            Some(existing)
                if existing.script_name.as_deref() == Some(props.script.as_str())
                    && recorded == Some(&existing.consumer_id)
                    && request.prior.is_some()
                    && !CONSUMER_PROPS.iter().any(|prop| request.changes.prop(prop)) =>
            {
                existing
            }
            Some(existing) if recorded == Some(&existing.consumer_id) => {
                // In place: a queue keeps delivering while its consumer
                // moves to another script or changes its settings.
                api.send(
                    api.request(Method::PUT, &format!("{path}/{}", existing.consumer_id))
                        .json(&body(props)),
                )
                .await?
            }
            Some(existing) => {
                return Err(Error::conflict(format!(
                    "the queue {} already delivers to the Worker {}, and a queue has one consumer. Remove that consumer, or adopt it with --adopt",
                    props.queue,
                    existing
                        .script_name
                        .as_deref()
                        .unwrap_or("of another stack"),
                )));
            }
        };
        Ok(ConsumerAttrs {
            script: props.script.clone(),
            ..attrs(&account, &queue, &saved)
        })
    }

    pub(crate) async fn consumer_delete(&self, request: Delete<'_, Consumer>) -> Result<()> {
        let account = self.account_id()?;
        let api = self.api().await?;
        let Some(queue) = find_queue(api, &account, &request.props.queue).await? else {
            return Ok(());
        };
        let Some(consumer) = worker_consumer(api, &account, &queue).await? else {
            return Ok(());
        };
        if request.attrs.and_then(|attrs| attrs.consumer_id.as_ref()) != Some(&consumer.consumer_id)
        {
            return Ok(());
        }
        let path = format!(
            "/accounts/{account}/queues/{}/consumers/{}",
            queue.queue_id, consumer.consumer_id
        );
        api.delete(&path).await
    }
}
