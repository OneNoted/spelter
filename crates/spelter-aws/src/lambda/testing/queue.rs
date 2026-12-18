//! Deliver standard queue batches to local handlers. SQS owns visibility
//! and retries. Only acknowledged receipts are removed.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use aws_sdk_sqs::{Client, types::MessageSystemAttributeName};

use super::LocalLambda;
use crate::sqs::{BatchResponse, QueueAttrs, Record, Records, SubscriptionAttrs};

/// What delivering a batch fails with.
type Error = Box<dyn std::error::Error + Send + Sync>;

pub(super) struct Source {
    queue: QueueAttrs,
    target: Arc<LocalLambda>,
    mapping: SubscriptionAttrs,
}

pub(super) fn sources(
    queues: Vec<QueueAttrs>,
    subscriptions: BTreeMap<String, SubscriptionAttrs>,
    functions: &BTreeMap<String, Arc<LocalLambda>>,
) -> Result<Vec<Source>, Error> {
    let queues: BTreeMap<_, _> = queues
        .into_iter()
        .map(|queue| (queue.arn.clone(), queue))
        .collect();
    let mut sources = Vec::new();
    for (id, mapping) in subscriptions {
        let queue = queues
            .get(&mapping.queue_arn)
            .ok_or_else(|| format!("{id} requires a local queue"))?
            .clone();
        let target = functions
            .get(&mapping.function_arn)
            .ok_or_else(|| format!("{id} requires a local Lambda"))?
            .clone();
        sources.push(Source {
            queue,
            target,
            mapping,
        });
    }
    Ok(sources)
}

impl Source {
    pub(super) async fn run(self, client: Client) -> Result<(), Error> {
        loop {
            let received = client
                .receive_message()
                .queue_url(&self.queue.url)
                .max_number_of_messages(self.mapping.batch_size as i32)
                .message_system_attribute_names(MessageSystemAttributeName::All)
                .wait_time_seconds(1)
                .send()
                .await?;
            let messages = received.messages();
            if messages.is_empty() {
                continue;
            }
            let mut records = Vec::with_capacity(messages.len());
            for message in messages {
                records.push(Record {
                    message_id: message
                        .message_id()
                        .ok_or("SQS omitted the message id")?
                        .to_owned(),
                    body: message
                        .body()
                        .ok_or("SQS omitted the message body")?
                        .to_owned(),
                    attributes: message
                        .attributes()
                        .into_iter()
                        .flatten()
                        .map(|(key, value)| (key.as_str().to_owned(), value.clone()))
                        .collect(),
                });
            }
            let batch = Records { records };
            let response = self.target.invoke(&serde_json::to_value(&batch)?).await;
            let failed = match response
                .map_err(Error::from)
                .and_then(|value| failures(&batch, value))
            {
                Ok(failed) => failed,
                Err(error) => {
                    eprintln!("{} will retry the whole batch: {error}", self.queue.name);
                    continue;
                }
            };
            for (record, message) in batch.records.iter().zip(messages) {
                if !failed.contains(&record.message_id) {
                    client
                        .delete_message()
                        .queue_url(&self.queue.url)
                        .receipt_handle(message.receipt_handle().ok_or("SQS omitted the receipt")?)
                        .send()
                        .await?;
                }
            }
        }
    }
}

fn failures(batch: &Records, value: serde_json::Value) -> Result<BTreeSet<String>, Error> {
    if value.is_null()
        || value.as_object().is_some_and(|object| object.is_empty())
        || value
            .get("batchItemFailures")
            .is_some_and(serde_json::Value::is_null)
    {
        return Ok(BTreeSet::new());
    }
    let response: BatchResponse = serde_json::from_value(value)?;
    let mut failed = BTreeSet::new();
    for failure in response.batch_item_failures {
        if !batch
            .records
            .iter()
            .any(|m| m.message_id == failure.item_identifier)
        {
            return Err("the handler returned an unknown message id".into());
        }
        failed.insert(failure.item_identifier);
    }
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_valid_partial_response_can_acknowledge_part_of_a_batch() {
        let batch = Records {
            records: ["one", "two"]
                .map(|id| Record {
                    message_id: id.into(),
                    body: String::new(),
                    attributes: BTreeMap::new(),
                })
                .into(),
        };
        for value in [
            json!(null),
            json!({}),
            json!({"batchItemFailures": null}),
            json!({"batchItemFailures": []}),
        ] {
            assert!(failures(&batch, value).unwrap().is_empty());
        }
        let items = json!({"batchItemFailures": [{"itemIdentifier":"two"}]});
        assert_eq!(
            failures(&batch, items).unwrap(),
            BTreeSet::from(["two".to_owned()])
        );
        for item in [
            json!({"itemIdentifier": "unknown"}),
            json!({"itemIdentifier": ""}),
            json!({"itemIdentifier": null}),
            json!({"id":"one"}),
        ] {
            let response = json!({"batchItemFailures": [{"itemIdentifier":"one"}, item]});
            assert!(failures(&batch, response).is_err());
        }
    }
}
