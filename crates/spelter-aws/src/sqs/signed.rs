use spelter::{Error, Result};
use spelter_cloudflare::worker::{Request, Response, header};

use crate::worker::{Client, Service, hashed, refused};

pub(super) async fn send(client: &Client, url: &str, body: &str) -> Result<String> {
    let request = sending(&client.region, url, body)?;
    sent(client.fetch(Service::Sqs, request).await?).await
}

// https://docs.aws.amazon.com/AWSSimpleQueueService/latest/SQSDeveloperGuide/sqs-making-api-requests-json.html
fn sending(region: &str, url: &str, body: &str) -> Result<Request> {
    let body = serde_json::to_vec(&serde_json::json!({"MessageBody": body, "QueueUrl": url}))?;
    let address = format!("https://sqs.{region}.amazonaws.com/");
    let request = Request::post(&address, body.clone()).into_inner();
    let mut request = Request::from(hashed(request, &body));
    let headers = request.headers_mut();
    let json = header::HeaderValue::from_static("application/x-amz-json-1.0");
    headers.insert(header::CONTENT_TYPE, json);
    let target = header::HeaderValue::from_static("AmazonSQS.SendMessage");
    headers.insert("x-amz-target", target);
    Ok(request)
}

async fn sent(response: Response) -> Result<String> {
    if !response.status().is_success() {
        return Err(refused("SQS", response).await.1);
    }
    let answer: serde_json::Value = response.into_inner().into_body().json().await?;
    let id = answer["MessageId"].as_str().map(str::to_owned);
    id.ok_or_else(|| Error::msg("SQS omitted the message id"))
}

#[cfg(test)]
mod tests;
