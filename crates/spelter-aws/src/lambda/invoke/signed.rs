use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use spelter_cloudflare::worker::{Request, Response, header};

use super::{Answered, InvokeError, refusal};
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

// https://datatracker.ietf.org/doc/html/rfc3986#section-2.3
const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

// https://docs.aws.amazon.com/lambda/latest/api/API_Invoke.html
fn calling(region: &str, arn: &str, event: Vec<u8>) -> Request {
    let function = utf8_percent_encode(arn, PATH);
    let address = format!(
        "https://lambda.{region}.amazonaws.com/2015-03-31/functions/{function}/invocations"
    );
    let mut request = hashed(Request::post(&address, event.clone()), &event);
    let bytes = header::HeaderValue::from_static("application/octet-stream");
    request.headers_mut().insert(header::CONTENT_TYPE, bytes);
    request
}

async fn answered(response: Response) -> Result<Answered, InvokeError> {
    if !response.status().is_success() {
        let refused = refused("Lambda", response).await;
        return Err(refusal(refused.code.as_deref(), refused.error));
    }
    let failure = response.headers().get("x-amz-function-error");
    let failure = failure.and_then(|value| Some(value.to_str().ok()?.to_owned()));
    let reply = response.into_inner().into_body().bytes().await;
    let reply = reply.map_err(InvokeError::Other)?;
    Ok((failure, Some(reply.to_vec())))
}

#[cfg(test)]
mod tests;
