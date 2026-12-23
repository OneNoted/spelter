use percent_encoding::utf8_percent_encode;
use spelter_cloudflare::worker::{Request, Response, header};

use super::{Answered, InvokeError, refusal};
use crate::again::SEGMENT;
use crate::worker::{Client, Service, hashed, refused};

pub(super) async fn call(
    client: &Client,
    arn: &str,
    event: Vec<u8>,
) -> Result<Answered, InvokeError> {
    let response = client
        .fetch(Service::Lambda, calling(&client.region, arn, event))
        .await;
    answered(response.map_err(InvokeError::Other)?).await
}

// https://docs.aws.amazon.com/lambda/latest/api/API_Invoke.html
fn calling(region: &str, arn: &str, event: Vec<u8>) -> Request {
    let function = utf8_percent_encode(arn, SEGMENT);
    let address = format!(
        "https://lambda.{region}.amazonaws.com/2015-03-31/functions/{function}/invocations"
    );
    let request = Request::post(&address, event.clone()).into_inner();
    let mut request = Request::from(hashed(request, &event));
    let bytes = header::HeaderValue::from_static("application/octet-stream");
    request.headers_mut().insert(header::CONTENT_TYPE, bytes);
    request
}

async fn answered(response: Response) -> Result<Answered, InvokeError> {
    if !response.status().is_success() {
        let (code, error) = refused("Lambda", response).await;
        return Err(refusal(code.as_deref(), error));
    }
    let failure = response.headers().get("x-amz-function-error");
    let failure = failure.and_then(|value| Some(value.to_str().ok()?.to_owned()));
    let reply = response.into_inner().into_body().bytes().await;
    let reply = reply.map_err(InvokeError::Other)?;
    Ok((failure, Some(reply.to_vec())))
}

#[cfg(test)]
mod tests;
