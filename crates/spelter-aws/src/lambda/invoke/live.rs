use aws_sdk_lambda::{Client, primitives::Blob};

use super::{Answered, InvokeError, refusal};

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
    refusal(crate::aws::code(error), crate::aws::describe(error))
}
