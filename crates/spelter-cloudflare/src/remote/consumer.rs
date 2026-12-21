use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{
    Apply, AsRecorded, Contents, Delete, Error, ErrorKind, Evidence, Forecast, Found, Identity,
    Inside, Observe, Planning, Result,
};

use super::Cloudflare;
use super::api::Api;
use crate::queues::{Consumer, ConsumerAttrs, ConsumerProps};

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
    /// Cloudflare answers `script`, though
    /// [its reference](https://developers.cloudflare.com/api/queues/consumers/methods/list/)
    /// names the field `script_name`.
    #[serde(default, alias = "script")]
    script_name: Option<String>,
}

async fn find_queue(api: &Api, account: &str, name: &str) -> Result<Option<QueueRecord>> {
    let request = api
        .request(Method::GET, &format!("/accounts/{account}/queues"))
        .query(&[("name", name)]);
    let found: Vec<QueueRecord> = api.send(request).await?;
    Ok(found.into_iter().find(|queue| queue.queue_name == name))
}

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
                .is_some_and(|tag| tag.starts_with(super::OWNER_TAG))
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

fn evidence(recorded: Option<&ConsumerAttrs>, consumer: &ConsumerRecord) -> Evidence {
    Evidence {
        recorded: match recorded.and_then(|recorded| recorded.consumer_id.as_ref()) {
            None => AsRecorded::Unknown,
            Some(id) if *id == consumer.consumer_id => AsRecorded::Same,
            Some(_) => AsRecorded::Different,
        },
        ..Evidence::default()
    }
}

fn moves(worker: &str) -> String {
    let named = if worker.contains('/') {
        format!("/{worker}")
    } else {
        worker.to_owned()
    };
    format!(
        "If this consumer's Worker is {worker} renamed, write `.renamed_from(\"{named}\")` on it; if it takes the queue over from {worker}, give its handler for the queue `.consumer_renamed_from(\"{named}\")`"
    )
}

fn held_by(queue: &str, worker: &str) -> Error {
    Error::conflict(format!(
        "the queue {queue} delivers to {worker}, a Worker of this stack, and a queue delivers to one Worker. {}",
        moves(worker)
    ))
}

/// Who holds a consumer that another Worker of this stack receives through,
/// in words that finish "it is held by ...".
fn worker_of_this_stack(worker: &str) -> String {
    format!(
        "{worker}, a Worker of this stack. {}. A queue delivers to one Worker",
        moves(worker)
    )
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

/// A setting left out takes [Cloudflare's default](https://developers.cloudflare.com/queues/configuration/configure-queues/#consumer-worker-configuration).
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
            .consumer(request.identity, request.props, request.attrs)
            .await?;
        Ok(current
            .filter(|(_, evidence)| evidence.recorded == AsRecorded::Same)
            .map(|(attrs, _)| ends_delivery(&attrs))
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
            if let Some((current, _)) = self
                .consumer(request.identity, prior.props, Some(prior.attrs))
                .await?
                && current.script != props.script
            {
                forecast = forecast.takes(ends_delivery(&current));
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
        let found = self
            .consumer(request.identity, request.props, request.attrs)
            .await?;
        Ok(found.map(|(attrs, evidence)| Found::new(attrs, evidence)))
    }

    async fn consumer(
        &self,
        identity: Identity<'_>,
        props: &ConsumerProps,
        recorded: Option<&ConsumerAttrs>,
    ) -> Result<Option<(ConsumerAttrs, Evidence)>> {
        let account = self.account_id()?;
        let api = self.api().await?;
        let Some(queue) = find_queue(api, &account, &props.queue).await? else {
            return Ok(None);
        };
        let Some(consumer) = worker_consumer(api, &account, &queue).await? else {
            return Ok(None);
        };
        let mut evidence = evidence(recorded, &consumer);
        if evidence.recorded != AsRecorded::Same
            && consumer.script_name.as_deref() != Some(props.script.as_str())
            && let Some(script) = &consumer.script_name
            && let Some(worker) = stack_worker(api, &account, script, identity).await?
        {
            if recorded.is_none() {
                return Err(held_by(&props.queue, &worker));
            }
            evidence.never_taken = Some(worker_of_this_stack(&worker));
        }
        Ok(Some((attrs(&account, &queue, &consumer), evidence)))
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
        let saved: ConsumerRecord = match worker_consumer(api, &account, &queue).await? {
            None if request.prior.is_some() => {
                return Err(Error::not_found(format!(
                    "the consumer of {} disappeared during an update. Plan again",
                    props.queue
                )));
            }
            None => {
                api.send(api.request(Method::POST, &path).json(&body(props)))
                    .await?
            }
            Some(existing) if !request.may_write(&evidence(request.attrs, &existing)) => {
                return Err(Error::conflict(format!(
                    "the queue {} already delivers to the Worker {}, and a queue has one consumer. Remove that consumer, or adopt it with --adopt",
                    props.queue,
                    existing
                        .script_name
                        .as_deref()
                        .unwrap_or("of another stack"),
                )));
            }
            Some(existing)
                if existing.script_name.as_deref() == Some(props.script.as_str())
                    && request.prior.is_some()
                    && !CONSUMER_PROPS.iter().any(|prop| request.changes.prop(prop)) =>
            {
                existing
            }
            Some(existing) => {
                // The API replaces the consumer by ID in one request.
                // https://developers.cloudflare.com/api/queues/consumers/methods/replace/
                api.send(
                    api.request(Method::PUT, &format!("{path}/{}", existing.consumer_id))
                        .json(&body(props)),
                )
                .await?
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
        if !request.may_write(&evidence(request.attrs, &consumer)) {
            return Err(Error::conflict(format!(
                "the queue {} delivers through another consumer than the one planned. Plan again",
                request.props.queue
            )));
        }
        let path = format!(
            "/accounts/{account}/queues/{}/consumers/{}",
            queue.queue_id, consumer.consumer_id
        );
        api.delete(&path).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_consumer_without_an_id_says_nothing_about_the_one_found() {
        let found = ConsumerRecord {
            consumer_id: "c2".into(),
            kind: None,
            script_name: None,
        };
        let recorded = |id: Option<&str>| -> ConsumerAttrs {
            serde_json::from_value(serde_json::json!({
                "queue": "jobs", "script": "api", "consumer_id": id
            }))
            .unwrap()
        };
        let compare = |id| evidence(Some(&recorded(id)), &found).recorded;
        assert_eq!(compare(Some("c2")), AsRecorded::Same);
        assert_eq!(compare(Some("c1")), AsRecorded::Different);
        assert_eq!(compare(None), AsRecorded::Unknown);
        assert_eq!(evidence(None, &found).recorded, AsRecorded::Unknown);
    }
}
