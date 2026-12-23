use aws_sdk_sqs::Client;
use spelter::{Error, Result};

pub(super) async fn send(client: &Client, url: &str, body: &str) -> Result<String> {
    let request = client.send_message().queue_url(url).message_body(body);
    let sent = request.send().await;
    let sent = sent.map_err(|error| crate::aws::describe(&error))?;
    let id = sent.message_id().map(str::to_owned);
    id.ok_or_else(|| Error::msg("SQS omitted the message id"))
}
