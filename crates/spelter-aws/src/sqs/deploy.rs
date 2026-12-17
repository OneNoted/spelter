use aws_sdk_lambda::types::FunctionResponseType::ReportBatchItemFailures;
use aws_sdk_sqs::types::QueueAttributeName as Attribute;
use spelter::{
    Apply, Delete, Error, Forecast, Found, Identity, NameOptions, Observe, Planning, Provider,
    Result,
};
use std::collections::HashMap;

use super::{
    Aws, Queue, QueueAttrs, QueueProps, Subscription, SubscriptionAttrs, SubscriptionProps,
};
use crate::aws::{describe, is_missing};

fn tags(id: Identity<'_>) -> HashMap<String, String> {
    crate::ownership::tags(id).collect()
}

async fn owns_queue(
    client: &aws_sdk_sqs::Client,
    url: &str,
    id: Identity<'_>,
    recorded: bool,
) -> Result<bool> {
    let resp = client
        .list_queue_tags()
        .queue_url(url)
        .send()
        .await
        .map_err(|e| describe(&e))?;
    Ok(crate::ownership::owns(id, recorded, |key| {
        resp.tags()?.get(key).map(String::as_str)
    }))
}

async fn owns_mapping(
    client: &aws_sdk_lambda::Client,
    current: &aws_sdk_lambda::types::EventSourceMappingConfiguration,
    id: Identity<'_>,
    known: Option<&SubscriptionAttrs>,
) -> Result<bool> {
    if known.is_some_and(|old| Some(old.uuid.as_str()) != current.uuid()) {
        return Ok(false);
    }
    let Some(arn) = current.event_source_mapping_arn() else {
        return Ok(known.is_some());
    };
    let resp = client
        .list_tags()
        .resource(arn)
        .send()
        .await
        .map_err(|e| describe(&e))?;
    Ok(crate::ownership::owns(id, known.is_some(), |key| {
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
            forecast = forecast.know(|q| &q.name, &name).know(|q| &q.arn, &arn);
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
        let ours = owns_queue(&client, &url, request.identity, request.attrs.is_some()).await?;
        let attrs = attributes(&client, name, url).await?;
        Ok(Some(if ours {
            Found::Owned(attrs)
        } else {
            Found::Unowned(attrs)
        }))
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
                if !request.adopting
                    && !owns_queue(&client, &url, request.identity, request.attrs.is_some()).await?
                {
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
        if !owns_queue(&client, &url, request.identity, false).await? {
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
            if !owns_queue(&client, &url, request.identity, request.attrs.is_some()).await? {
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

async fn mapping(
    client: &aws_sdk_lambda::Client,
    props: &SubscriptionProps,
) -> Result<Option<aws_sdk_lambda::types::EventSourceMappingConfiguration>> {
    let mut pages = client
        .list_event_source_mappings()
        .function_name(&props.function_arn)
        .event_source_arn(&props.queue_arn)
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|e| describe(&e))?;
        if let Some(m) = page.event_source_mappings().iter().find(|m| {
            m.event_source_arn() == Some(&props.queue_arn)
                && m.function_arn() == Some(&props.function_arn)
        }) {
            return Ok(Some(m.clone()));
        }
    }
    Ok(None)
}

fn subscription_attrs(
    mapping: &aws_sdk_lambda::types::EventSourceMappingConfiguration,
) -> Result<SubscriptionAttrs> {
    Ok(SubscriptionAttrs {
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
        if let Some(n) = request.props.and_then(|p| p.batch_size)
            && !(1..=10).contains(&n)
        {
            return Err(Error::invalid("SQS batch size must be between 1 and 10"));
        }
        Ok(request.forecast())
    }

    async fn observe(
        &self,
        request: Observe<'_, Subscription>,
    ) -> Result<Option<Found<SubscriptionAttrs>>> {
        let client = aws_sdk_lambda::Client::new(self.config().await);
        let Some(m) = mapping(&client, request.props).await? else {
            return Ok(None);
        };
        let attrs = subscription_attrs(&m)?;
        let ours = owns_mapping(&client, &m, request.identity, request.attrs).await?;
        Ok(Some(if ours {
            Found::Owned(attrs)
        } else {
            Found::Unowned(attrs)
        }))
    }

    async fn apply(&self, request: Apply<'_, Subscription>) -> Result<SubscriptionAttrs> {
        let client = aws_sdk_lambda::Client::new(self.config().await);
        let props = request.props;
        let batch_size = props.batch_size.unwrap_or(10);
        if !(1..=10).contains(&batch_size) {
            return Err(Error::invalid("SQS batch size must be between 1 and 10"));
        }
        let uuid = if let Some(existing) = mapping(&client, props).await? {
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
                return Err(Error::conflict("the queue subscription changed ownership"));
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
                .set_enabled(self.local_delivery.then_some(false))
                .batch_size(batch_size as i32)
                .function_response_types(ReportBatchItemFailures)
                .send()
                .await
                .map_err(|e| describe(&e))?;
            uuid
        } else {
            if request.prior.is_some() {
                return Err(Error::conflict(
                    "the queue subscription disappeared during update",
                ));
            }
            client
                .create_event_source_mapping()
                .event_source_arn(&props.queue_arn)
                .function_name(&props.function_arn)
                .set_enabled(self.local_delivery.then_some(false))
                .batch_size(batch_size as i32)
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
            partial_failures: true,
        })
    }

    async fn delete(&self, request: Delete<'_, Subscription>) -> Result<()> {
        let client = aws_sdk_lambda::Client::new(self.config().await);
        if let Some(existing) = mapping(&client, request.props).await? {
            let uuid = existing
                .uuid()
                .ok_or_else(|| Error::invalid("Lambda omitted the mapping UUID"))?;
            if !owns_mapping(&client, &existing, request.identity, request.attrs).await? {
                return Err(Error::conflict("the queue subscription changed ownership"));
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
