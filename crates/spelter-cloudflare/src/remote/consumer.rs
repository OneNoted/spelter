//! A queue's consumer on Cloudflare: which Worker the queue delivers to,
//! and how.
//!
//! A queue has one consumer. A consumer is this stack's when it delivers
//! to the script its Worker uploaded, which carries the Worker's owner
//! tag, or when it is the consumer this stack last recorded: then a
//! consumer whose Worker was replaced, or that a renamed resource takes
//! over, is changed in place, and the queue is never without one.

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{
    Apply, Delete, Error, ErrorKind, Forecast, Found, Identity, Observe, Planning, Result,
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

impl Cloudflare {
    pub(crate) fn consumer_plan(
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
        if let Some(prior) = request.prior
            && request
                .props
                .is_some_and(|props| props.queue == prior.props.queue)
        {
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
        let recorded = request.attrs.and_then(|a| a.consumer_id.as_ref());
        if consumer.script_name.as_deref() == Some(request.props.script.as_str())
            || recorded == Some(&consumer.consumer_id)
        {
            return Ok(Some(Found::Owned(found)));
        }
        // A consumer this resource never recorded, that delivers to another
        // Worker of this stack: adopting it would leave two resources with
        // one consumer, so say what the program means instead.
        if request.attrs.is_none()
            && let Some(script) = &consumer.script_name
            && let Some(worker) = stack_worker(api, &account, script, request.identity).await?
        {
            return Err(held_by(&request.props.queue, &worker));
        }
        Ok(Some(Found::Unowned(found)))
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
            Some(existing)
                if existing.script_name.as_deref() == Some(props.script.as_str())
                    || recorded == Some(&existing.consumer_id)
                    || request.adopting =>
            {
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

    /// Delete the consumer, if the queue still delivers to this Worker's
    /// script. A consumer another resource has since taken over is left.
    pub(crate) async fn consumer_delete(&self, request: Delete<'_, Consumer>) -> Result<()> {
        let account = self.account_id()?;
        let api = self.api().await?;
        let Some(queue) = find_queue(api, &account, &request.props.queue).await? else {
            return Ok(());
        };
        let Some(consumer) = worker_consumer(api, &account, &queue).await? else {
            return Ok(());
        };
        if consumer.script_name.as_deref() != Some(request.props.script.as_str()) {
            return Ok(());
        }
        let path = format!(
            "/accounts/{account}/queues/{}/consumers/{}",
            queue.queue_id, consumer.consumer_id
        );
        api.delete(&path).await
    }
}
