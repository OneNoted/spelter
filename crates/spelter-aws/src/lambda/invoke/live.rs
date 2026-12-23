use aws_sdk_lambda::{Client, primitives::Blob};

use super::{Answered, InvokeError, cannot_start};

pub(super) async fn call(
    client: &Client,
    arn: &str,
    event: Vec<u8>,
) -> Result<Answered, InvokeError> {
    let request = client.invoke().function_name(arn).payload(Blob::new(event));
    let mut response = request.send().await.map_err(|error| refused(&error))?;
    let failure = response.function_error.take();
    Ok((failure, response.payload.map(Blob::into_inner)))
}

fn refused<E>(
    error: &aws_sdk_lambda::error::SdkError<E, aws_sdk_lambda::config::http::HttpResponse>,
) -> InvokeError
where
    E: aws_sdk_lambda::error::ProvideErrorMetadata + std::error::Error + 'static,
{
    let described = crate::aws::describe(error);
    let message = described.message().to_owned();
    match crate::aws::code(error) {
        Some("TooManyRequestsException") => InvokeError::Throttled { message },
        Some("RequestTooLargeException" | "SerializedRequestEntityTooLargeException") => {
            InvokeError::RequestTooLarge { message }
        }
        Some(code) if cannot_start(code) => InvokeError::CouldNotRun {
            kind: code.to_owned(),
            message,
        },
        _ => InvokeError::Other(described),
    }
}
