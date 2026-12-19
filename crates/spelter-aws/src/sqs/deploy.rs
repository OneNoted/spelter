use aws_sdk_lambda::types::FunctionResponseType::ReportBatchItemFailures;
use aws_sdk_lambda::types::ScalingConfig;
use aws_sdk_sqs::types::QueueAttributeName as Attribute;
use spelter::{
    Apply, Delete, Error, Forecast, Found, Holder, Identity, NameOptions, Observe, Planning,
    Provider, Result,
};
use std::collections::HashMap;

use super::{
    Aws, Queue, QueueAttrs, QueueProps, Subscription, SubscriptionAttrs, SubscriptionProps,
};
use crate::aws::{describe, is_missing};

fn tags(id: Identity<'_>) -> HashMap<String, String> {
    crate::ownership::tags(id).collect()
}

async fn queue_holder(
    client: &aws_sdk_sqs::Client,
    url: &str,
    id: Identity<'_>,
    recorded: bool,
) -> Result<Holder> {
    let resp = client
        .list_queue_tags()
        .queue_url(url)
        .send()
        .await
        .map_err(|e| describe(&e))?;
    Ok(crate::ownership::holder(id, recorded, |key| {
        resp.tags()?.get(key).map(String::as_str)
    }))
}

/// Whether `current` is this subscription's mapping: the one state
/// recorded, or one that carries this instance's tags. A mapping found in
/// place of a recorded one that is gone is this subscription's only by its
/// tags, never because it joins the same queue and function.
async fn owns_mapping(
    client: &aws_sdk_lambda::Client,
    current: &aws_sdk_lambda::types::EventSourceMappingConfiguration,
    id: Identity<'_>,
    known: Option<&SubscriptionAttrs>,
) -> Result<bool> {
    let recorded = known.is_some_and(|old| Some(old.uuid.as_str()) == current.uuid());
    let Some(arn) = current.event_source_mapping_arn() else {
        return Ok(recorded);
    };
    let resp = client
        .list_tags()
        .resource(arn)
        .send()
        .await
        .map_err(|e| describe(&e))?;
    Ok(crate::ownership::owns(id, recorded, |key| {
        resp.tags()?.get(key).map(String::as_str)
    }))
}

fn name(id: Identity<'_>, props: &QueueProps) -> String {
    props
        .name
        .clone()
        .unwrap_or_else(|| id.physical_name_with(&NameOptions::default().max_length(80)))
}

async fn url(client: &aws_sdk_sqs::Client, name: &str) -> Result<Option<String>> {
    match client.get_queue_url().queue_name(name).send().await {
        Ok(result) => Ok(result.queue_url),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(describe(&error)),
    }
}

async fn attributes(client: &aws_sdk_sqs::Client, name: String, url: String) -> Result<QueueAttrs> {
    let result = client
        .get_queue_attributes()
        .queue_url(&url)
        .attribute_names(Attribute::QueueArn)
        .attribute_names(Attribute::VisibilityTimeout)
        .send()
        .await
        .map_err(|e| describe(&e))?;
    let field = |key| {
        result
            .attributes()
            .and_then(|a| a.get(&key))
            .ok_or_else(|| Error::not_ready("waiting for SQS queue attributes"))
    };
    Ok(QueueAttrs {
        name,
        url,
        arn: field(Attribute::QueueArn)?.clone(),
        visibility_timeout: field(Attribute::VisibilityTimeout)?
            .parse()
            .map_err(|_| Error::invalid("invalid SQS visibility timeout"))?,
    })
}

impl<T: 'static> Provider<Queue<T>> for Aws {
    fn describe(&self, _: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description::bindings_only()
    }

    async fn destination(&self) -> spelter::Result<Option<String>> {
        self.destination_id().await
    }

    async fn list(&self) -> Result<Vec<QueueAttrs>> {
        let client = aws_sdk_sqs::Client::new(self.config().await);
        let mut pages = client
            .list_queues()
            .max_results(1000)
            .into_paginator()
            .send();
        let mut queues = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|e| describe(&e))?;
            for url in page.queue_urls() {
                let name = url.rsplit('/').next().unwrap_or_default();
                match attributes(&client, name.to_owned(), url.clone()).await {
                    Ok(queue) => queues.push(queue),
                    Err(error) if error.kind() == spelter::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(queues)
    }

    fn physical_key(&self, identity: Identity<'_>, props: &QueueProps) -> Result<String> {
        Ok(name(identity, props))
    }

    fn holds(&self, _: &QueueProps) -> Option<String> {
        Some("every message in it not yet delivered".to_owned())
    }

    async fn plan(&self, request: Planning<'_, Queue<T>>) -> Result<Forecast<Queue<T>>> {
        let mut forecast = request.forecast();
        if let Some(props) = request.props {
            if props.visibility_timeout.is_some_and(|v| v > 43200) {
                return Err(Error::invalid(
                    "SQS visibility timeout exceeds 43200 seconds",
                ));
            }
            let name = name(request.identity, props);
            if name.is_empty()
                || name.len() > 80
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            {
                return Err(Error::invalid("invalid standard queue name"));
            }
            // IAM policies and Lambda event sources need the ARN before the
            // queue exists. The sender also needs its URL. Keep the actual
            // URL when refreshing a queue with a non-standard endpoint.
            let aws = self.identity().await?;
            let arn = format!(
                "arn:{}:sqs:{}:{}:{name}",
                aws.partition, aws.region, aws.account_id
            );
            forecast = forecast
                .know(|q| &q.name, &name)
                .know(|q| &q.arn, &arn)
                .know(
                    |q| &q.visibility_timeout,
                    &props.visibility_timeout.unwrap_or(30),
                );
            if let Some(prior) = request.prior.filter(|prior| prior.attrs.arn == arn) {
                forecast = forecast.know(|q| &q.url, &prior.attrs.url);
            } else {
                let origin = match self.config().await.endpoint_url() {
                    Some(url) => {
                        let uri = url.parse::<axum::http::Uri>()?;
                        if !matches!(uri.scheme_str(), Some("https" | "http"))
                            || uri.authority().is_none_or(|a| a.as_str().contains('@'))
                            || uri.query().is_some()
                        {
                            return Err(Error::invalid("SQS endpoint must be a public origin"));
                        }
                        url.trim_end_matches('/').to_owned()
                    }
                    None => {
                        let domain = if aws.partition == "aws-cn" {
                            "amazonaws.com.cn"
                        } else {
                            "amazonaws.com"
                        };
                        format!("https://sqs.{}.{domain}", aws.region)
                    }
                };
                let url = format!("{origin}/{}/{name}", aws.account_id);
                forecast = forecast.know(|q| &q.url, &url);
            }
        }
        Ok(forecast)
    }

    async fn observe(&self, request: Observe<'_, Queue<T>>) -> Result<Option<Found<QueueAttrs>>> {
        let client = aws_sdk_sqs::Client::new(self.config().await);
        let name = name(request.identity, request.props);
        let Some(url) = url(&client, &name).await? else {
            return Ok(None);
        };
        let holder = queue_holder(&client, &url, request.identity, request.attrs.is_some()).await?;
        let attrs = attributes(&client, name, url).await?;
        Ok(Some(Found { attrs, holder }))
    }

    async fn apply(&self, request: Apply<'_, Queue<T>>) -> Result<QueueAttrs> {
        let client = aws_sdk_sqs::Client::new(self.config().await);
        let name = name(request.identity, request.props);
        let timeout = request.props.visibility_timeout.unwrap_or(30);
        let url = match url(&client, &name).await? {
            None if request.prior.is_some() => {
                return Err(Error::conflict("the queue disappeared during update"));
            }
            None => client
                .create_queue()
                .queue_name(&name)
                .attributes(Attribute::VisibilityTimeout, timeout.to_string())
                .set_tags(Some(tags(request.identity)))
                .send()
                .await
                .map_err(|e| describe(&e))?
                .queue_url
                .ok_or_else(|| Error::not_ready("waiting for SQS queue URL"))?,
            Some(url) => {
                let holder =
                    queue_holder(&client, &url, request.identity, request.attrs.is_some()).await?;
                if !crate::ownership::may_write(holder, request.adopting) {
                    return Err(Error::conflict("the queue changed ownership"));
                }
                client
                    .tag_queue()
                    .queue_url(&url)
                    .set_tags(Some(tags(request.identity)))
                    .send()
                    .await
                    .map_err(|e| describe(&e))?;
                if attributes(&client, name.clone(), url.clone())
                    .await?
                    .visibility_timeout
                    != timeout
                {
                    client
                        .set_queue_attributes()
                        .queue_url(&url)
                        .attributes(Attribute::VisibilityTimeout, timeout.to_string())
                        .send()
                        .await
                        .map_err(|e| describe(&e))?;
                }
                url
            }
        };
        // CreateQueue may return an existing queue for matching attributes.
        if queue_holder(&client, &url, request.identity, false).await? != Holder::Ours {
            return Err(Error::conflict(
                "SQS returned a queue without the expected ownership tags",
            ));
        }
        let mut result = attributes(&client, name, url).await?;
        result.visibility_timeout = timeout;
        Ok(result)
    }

    async fn delete(&self, request: Delete<'_, Queue<T>>) -> Result<()> {
        let client = aws_sdk_sqs::Client::new(self.config().await);
        if let Some(url) = url(&client, &name(request.identity, request.props)).await? {
            if queue_holder(&client, &url, request.identity, request.attrs.is_some()).await?
                != Holder::Ours
            {
                return Err(Error::conflict("the queue changed ownership"));
            }
            client
                .delete_queue()
                .queue_url(url)
                .send()
                .await
                .map_err(|e| describe(&e))?;
        }
        Ok(())
    }
}

/// The mapping: by the UUID recorded for it, once there is one, so that a
/// mapping whose function moved, as a function deployed before aliases
/// moves its mappings to its alias, is still found. When the recorded one
/// is gone, only a mapping of the queue to the function that carries this
/// instance's tags: any other is a different object, and the one recorded
/// is missing. Without a record, whatever joins the queue to the function,
/// by its alias or unqualified, this instance's first: that is what a new
/// mapping would meet.
async fn mapping(
    client: &aws_sdk_lambda::Client,
    id: Identity<'_>,
    props: &SubscriptionProps,
    known: Option<&SubscriptionAttrs>,
) -> Result<Option<aws_sdk_lambda::types::EventSourceMappingConfiguration>> {
    if let Some(known) = known
        && let Some(found) = recorded(client, props, known).await?
    {
        return Ok(Some(found));
    }
    // The function as a mapping made before aliases names it.
    let unqualified = props
        .function_arn
        .strip_suffix(&format!(":{}", crate::lambda::ALIAS))
        .unwrap_or(&props.function_arn);
    let mut pages = client
        .list_event_source_mappings()
        .event_source_arn(&props.queue_arn)
        .into_paginator()
        .send();
    let mut found = Vec::new();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|e| describe(&e))?;
        found.extend(
            page.event_source_mappings()
                .iter()
                .filter(|m| {
                    m.event_source_arn() == Some(&props.queue_arn)
                        && m.function_arn()
                            .is_some_and(|f| f == props.function_arn || f == unqualified)
                })
                .cloned(),
        );
    }
    for candidate in &found {
        if owns_mapping(client, candidate, id, None).await? {
            return Ok(Some(candidate.clone()));
        }
    }
    Ok(if known.is_some() {
        None
    } else {
        found.into_iter().next()
    })
}

/// The mapping state recorded, by its UUID, if it is still there and
/// still reads the queue.
async fn recorded(
    client: &aws_sdk_lambda::Client,
    props: &SubscriptionProps,
    known: &SubscriptionAttrs,
) -> Result<Option<aws_sdk_lambda::types::EventSourceMappingConfiguration>> {
    match client
        .get_event_source_mapping()
        .uuid(&known.uuid)
        .send()
        .await
    {
        Ok(found) if found.event_source_arn() == Some(&props.queue_arn) => Ok(Some(
            aws_sdk_lambda::types::EventSourceMappingConfiguration::builder()
                .set_uuid(found.uuid)
                .set_event_source_arn(found.event_source_arn)
                .set_function_arn(found.function_arn)
                .set_state(found.state)
                .set_batch_size(found.batch_size)
                .set_maximum_batching_window_in_seconds(found.maximum_batching_window_in_seconds)
                .set_scaling_config(found.scaling_config)
                .set_function_response_types(found.function_response_types)
                .set_event_source_mapping_arn(found.event_source_mapping_arn)
                .build(),
        )),
        Ok(_) => Ok(None),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(describe(&error)),
    }
}

/// The refusal to touch a mapping that is not this subscription's.
fn not_ours(found: &aws_sdk_lambda::types::EventSourceMappingConfiguration) -> Error {
    Error::conflict(format!(
        "the event source mapping {} from {} to {} is not this stack's",
        found.uuid().unwrap_or_default(),
        found.event_source_arn().unwrap_or_default(),
        found.function_arn().unwrap_or_default(),
    ))
}

/// Where the rules below come from.
const SQS_EVENT_SOURCE: &str =
    "https://docs.aws.amazon.com/lambda/latest/dg/services-sqs-configure.html";

/// Refuse a subscription Lambda would refuse, or one that would deliver a
/// message twice.
///
/// Lambda refuses to create or update a mapping when the function's
/// timeout exceeds the queue's visibility timeout, and does not check
/// again when the function's timeout changes later. A message can then
/// become visible while the function still processes it, and be processed
/// twice. AWS recommends a visibility timeout of at least six times the
/// function's timeout, plus the batch window. A batch size above 10 needs
/// a batch window of at least a second; the window is at most 300 seconds.
/// See <https://docs.aws.amazon.com/lambda/latest/dg/services-sqs-configure.html>,
/// and for maximum concurrency, from 2 through 1,000,
/// <https://docs.aws.amazon.com/lambda/latest/api/API_ScalingConfig.html>.
fn check(props: &SubscriptionProps) -> Result<()> {
    let batch_size = props.batch_size.unwrap_or(10);
    let window = props.batch_window.unwrap_or(0);
    if !(1..=10_000).contains(&batch_size) {
        return Err(Error::invalid(format!(
            "the batch size of a queue consumer is from 1 through 10000, not {batch_size}"
        )));
    }
    if window > 300 {
        return Err(Error::invalid(format!(
            "the batch window of a queue consumer is at most 300 seconds, not {window}"
        )));
    }
    if batch_size > 10 && window == 0 {
        return Err(Error::invalid(format!(
            "Lambda hands a consumer more than 10 messages at once only with a batch window. Set `batch_window` on the consumer to at least 1 second, or its `batch_size` to at most 10 (see {SQS_EVENT_SOURCE})"
        )));
    }
    if let Some(limit) = props.max_concurrency
        && !(2..=1000).contains(&limit)
    {
        return Err(Error::invalid(format!(
            "the maximum concurrency of a queue consumer is from 2 through 1000, not {limit}"
        )));
    }
    if let (Some(timeout), Some(visibility)) = (props.function_timeout, props.visibility_timeout)
        && timeout > visibility
    {
        let recommended = 6 * timeout + window;
        return Err(Error::invalid(format!(
            "the consumer may run for {timeout} seconds, longer than its queue hides a message it hands out ({visibility} seconds), so a message could be delivered again while it is still being processed. Raise `visibility_timeout` on the queue to at least {timeout}, and AWS recommends {recommended}: six times the timeout, plus the batch window. Or lower `timeout` on the function to at most {visibility} (see {SQS_EVENT_SOURCE})"
        )));
    }
    Ok(())
}

/// Whether a mapping in this state polls its queue, or `None` while it is
/// being created or updated and Lambda does not say which it will be.
/// The states are those of
/// <https://docs.aws.amazon.com/lambda/latest/api/API_GetEventSourceMapping.html>.
fn polls(state: Option<&str>) -> Option<bool> {
    match state? {
        "Enabled" | "Enabling" => Some(true),
        "Disabled" | "Disabling" => Some(false),
        _ => None,
    }
}

fn subscription_attrs(
    mapping: &aws_sdk_lambda::types::EventSourceMappingConfiguration,
) -> Result<SubscriptionAttrs> {
    Ok(SubscriptionAttrs {
        // A listing does not wait for a mapping that is still changing.
        enabled: polls(mapping.state()).unwrap_or(true),
        queue_arn: mapping
            .event_source_arn()
            .ok_or_else(|| Error::invalid("Lambda omitted the queue ARN"))?
            .to_owned(),
        function_arn: mapping
            .function_arn()
            .ok_or_else(|| Error::invalid("Lambda omitted the function ARN"))?
            .to_owned(),
        uuid: mapping
            .uuid()
            .ok_or_else(|| Error::invalid("Lambda omitted the mapping UUID"))?
            .to_owned(),
        batch_size: mapping.batch_size().unwrap_or(10) as u32,
        batch_window: mapping.maximum_batching_window_in_seconds().unwrap_or(0) as u32,
        max_concurrency: mapping
            .scaling_config()
            .and_then(|config| config.maximum_concurrency())
            .map(|limit| limit as u32),
        partial_failures: mapping
            .function_response_types()
            .contains(&ReportBatchItemFailures),
    })
}

impl Provider<Subscription> for Aws {
    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description {
            access: Some(serde_json::json!({
                "source":r.props["queue_arn"],"function":r.props["function_arn"],
            })),
            ..Default::default()
        }
    }
    async fn destination(&self) -> spelter::Result<Option<String>> {
        self.destination_id().await
    }

    async fn list(&self) -> Result<Vec<SubscriptionAttrs>> {
        let client = aws_sdk_lambda::Client::new(self.config().await);
        let mut pages = client.list_event_source_mappings().into_paginator().send();
        let mut mappings = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|e| describe(&e))?;
            for item in page.event_source_mappings() {
                if item
                    .event_source_arn()
                    .and_then(|arn| arn.split(':').nth(2))
                    == Some("sqs")
                {
                    mappings.push(subscription_attrs(item)?);
                }
            }
        }
        Ok(mappings)
    }

    fn physical_key(&self, _: Identity<'_>, props: &SubscriptionProps) -> Result<String> {
        Ok(format!("{}|{}", props.queue_arn, props.function_arn))
    }

    async fn plan(&self, request: Planning<'_, Subscription>) -> Result<Forecast<Subscription>> {
        let mut forecast = request.forecast();
        if let Some(props) = request.props {
            check(props)?;
            if let Some(prior) = request.prior
                && prior.props.queue_arn == props.queue_arn
            {
                let client = aws_sdk_lambda::Client::new(self.config().await);
                if let Some(live) =
                    mapping(&client, request.identity, props, Some(prior.attrs)).await?
                {
                    let current = subscription_attrs(&live)?;
                    if current.function_arn != props.function_arn {
                        forecast = forecast.note(format!(
                            "the event source mapping {} starts {}, so this deploy points it at {}",
                            current.uuid, current.function_arn, props.function_arn
                        ));
                    }
                }
            }
        }
        Ok(forecast)
    }

    async fn observe(
        &self,
        request: Observe<'_, Subscription>,
    ) -> Result<Option<Found<SubscriptionAttrs>>> {
        let client = aws_sdk_lambda::Client::new(self.config().await);
        let Some(m) = mapping(&client, request.identity, request.props, request.attrs).await?
        else {
            return Ok(None);
        };
        if polls(m.state()).is_none() {
            return Err(Error::not_ready(
                "the event source mapping is changing state",
            ));
        }
        let attrs = subscription_attrs(&m)?;
        let ours = owns_mapping(&client, &m, request.identity, request.attrs).await?;
        Ok(Some(if ours {
            Found::ours(attrs)
        } else {
            Found::foreign(attrs)
        }))
    }

    async fn apply(&self, request: Apply<'_, Subscription>) -> Result<SubscriptionAttrs> {
        let client = aws_sdk_lambda::Client::new(self.config().await);
        let props = request.props;
        check(props)?;
        let batch_size = props.batch_size.unwrap_or(10);
        let batch_window = props.batch_window.unwrap_or(0);
        let scaling = ScalingConfig::builder()
            .set_maximum_concurrency(props.max_concurrency.map(|limit| limit as i32))
            .build();
        let uuid = if let Some(existing) =
            mapping(&client, request.identity, props, request.attrs).await?
        {
            let uuid = existing
                .uuid()
                .ok_or_else(|| Error::invalid("Lambda omitted the mapping UUID"))?
                .to_owned();
            if request.adopting {
                if request.attrs.is_none_or(|old| old.uuid != uuid) {
                    return Err(Error::conflict(
                        "the queue subscription changed before adoption",
                    ));
                }
            } else if !owns_mapping(&client, &existing, request.identity, request.attrs).await? {
                return Err(not_ours(&existing));
            }
            if let Some(arn) = existing.event_source_mapping_arn() {
                client
                    .tag_resource()
                    .resource(arn)
                    .set_tags(Some(tags(request.identity)))
                    .send()
                    .await
                    .map_err(|e| describe(&e))?;
            }
            client
                .update_event_source_mapping()
                .uuid(&uuid)
                // A mapping made before aliases named the function
                // unqualified; it names the alias from here.
                .function_name(&props.function_arn)
                // Always say it: a mapping that an earlier local deploy
                // turned off is turned on again by a live one.
                .enabled(!self.local_delivery)
                .batch_size(batch_size as i32)
                .maximum_batching_window_in_seconds(batch_window as i32)
                // An empty configuration removes a limit set before.
                .scaling_config(scaling)
                .function_response_types(ReportBatchItemFailures)
                .send()
                .await
                .map_err(|e| match crate::aws::code(&e) {
                    // A mapping that is still being created or enabled
                    // cannot be updated yet.
                    Some("ResourceInUseException") => {
                        Error::not_ready("the event source mapping is changing state")
                    }
                    _ => describe(&e),
                })?;
            uuid
        } else {
            // Nothing of the queue's reaches the function: make it, also
            // when the recorded mapping is gone, as a missing object is
            // made again.
            client
                .create_event_source_mapping()
                .event_source_arn(&props.queue_arn)
                .function_name(&props.function_arn)
                .enabled(!self.local_delivery)
                .batch_size(batch_size as i32)
                .maximum_batching_window_in_seconds(batch_window as i32)
                .set_scaling_config(props.max_concurrency.is_some().then_some(scaling))
                .function_response_types(ReportBatchItemFailures)
                .set_tags(Some(tags(request.identity)))
                .send()
                .await
                .map_err(|e| describe(&e))?
                .uuid
                .ok_or_else(|| Error::not_ready("waiting for event source mapping"))?
        };
        Ok(SubscriptionAttrs {
            queue_arn: props.queue_arn.clone(),
            function_arn: props.function_arn.clone(),
            uuid,
            batch_size,
            batch_window,
            max_concurrency: props.max_concurrency,
            partial_failures: true,
            enabled: !self.local_delivery,
        })
    }

    async fn delete(&self, request: Delete<'_, Subscription>) -> Result<()> {
        let client = aws_sdk_lambda::Client::new(self.config().await);
        // The mapping state recorded and no other: a delete asks again
        // until it is gone, and must not then find one that looks alike.
        let existing = match request.attrs {
            Some(known) => recorded(&client, request.props, known).await?,
            None => mapping(&client, request.identity, request.props, None).await?,
        };
        if let Some(existing) = existing {
            let uuid = existing
                .uuid()
                .ok_or_else(|| Error::invalid("Lambda omitted the mapping UUID"))?;
            if !owns_mapping(&client, &existing, request.identity, request.attrs).await? {
                return Err(not_ours(&existing));
            }
            if existing.state() == Some("Deleting") {
                return Err(Error::not_ready("waiting for Lambda to detach the queue"));
            }
            client
                .delete_event_source_mapping()
                .uuid(uuid)
                .send()
                .await
                .map_err(|e| match crate::aws::code(&e) {
                    Some("ResourceInUseException" | "ResourceConflictException") => {
                        Error::not_ready("the event source mapping is changing state")
                    }
                    _ => describe(&e),
                })?;
            return Err(Error::not_ready("waiting for Lambda to detach the queue"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{SubscriptionProps, check};

    fn props(timeout: u32, visibility: u32) -> SubscriptionProps {
        serde_json::from_value(serde_json::json!({
            "queue_arn": "arn:aws:sqs:eu-north-1:1:jobs",
            "function_arn": "arn:aws:lambda:eu-north-1:1:function:consume",
            "function_timeout": timeout,
            "visibility_timeout": visibility,
        }))
        .unwrap()
    }

    #[test]
    fn a_consumer_may_run_as_long_as_its_queue_hides_a_message_and_no_longer() {
        check(&props(30, 30)).unwrap();
        check(&props(10, 180)).unwrap();
        let mut slow = props(60, 30);
        slow.batch_window = Some(20);
        let error = check(&slow).unwrap_err().to_string();
        assert!(
            error.starts_with(
                "the consumer may run for 60 seconds, longer than its queue hides a message it hands out (30 seconds), so a message could be delivered again while it is still being processed. Raise `visibility_timeout` on the queue to at least 60, and AWS recommends 380: six times the timeout, plus the batch window. Or lower `timeout` on the function to at most 30"
            ),
            "{error}"
        );
    }

    #[test]
    fn batches_follow_lambdas_limits() {
        let with = |size, window, concurrency| {
            let mut props = props(10, 60);
            props.batch_size = size;
            props.batch_window = window;
            props.max_concurrency = concurrency;
            check(&props).map_err(|e| e.to_string())
        };
        assert!(with(Some(10), None, None).is_ok());
        assert!(with(Some(10_000), Some(1), Some(2)).is_ok());
        assert!(with(Some(0), None, None).is_err());
        assert!(with(Some(10_001), Some(1), None).is_err());
        assert!(
            with(Some(11), None, None)
                .unwrap_err()
                .contains("Set `batch_window` on the consumer to at least 1 second")
        );
        assert!(with(None, Some(301), None).is_err());
        assert!(with(None, None, Some(1)).is_err());
        assert!(with(None, None, Some(1001)).is_err());
    }
}
