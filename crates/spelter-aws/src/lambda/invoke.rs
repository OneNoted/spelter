//! Calling a declared function with its own event and reply types.
use std::marker::PhantomData;

use aws_sdk_lambda::{Client, primitives::Blob};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use spelter::{Error, Grant, prelude::*};

use super::{Env, Function, Trigger};
use crate::iam::Statement;

/// The capability to invoke the function `F` and wait for its reply:
/// `lambda:InvokeFunction` on that function.
///
/// The types come from the declaration. For a function declared as
/// `lambda::Function<Publisher, Job, String>`, [`invoke`](Invoke::invoke)
/// takes a `&Job` and returns a `String`. Enable the `invoke` feature on
/// `spelter-aws` in the calling application.
pub struct Invoke<F> {
    client: Client,
    arn: String,
    function: PhantomData<fn() -> F>,
}

/// Only a function invoked with JSON can be called: its event serializes,
/// and its reply deserializes.
impl<F, B, E, R> Bindings<Function> for Invoke<F>
where
    F: Declare<Resource = Function<B, E, R>> + Default + 'static,
    B: Bindings<Function> + Send + Sync,
    E: Trigger<R> + Serialize,
    R: DeserializeOwned + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> Result<Grant<Function, String>> {
        let target = cx.resolve::<F>();
        Ok(Grant::new("AWS.Lambda.InvokeFunction", &target.arn)
            .may("invoke", &target)
            .allow(Statement::allow(["lambda:InvokeFunction"], [&target.arn])))
    }

    async fn connect(arn: String, env: &Env) -> Result<Self> {
        Ok(Self {
            client: Client::new(env.config()),
            arn,
            function: PhantomData,
        })
    }
}

#[cfg(not(spelter_function))]
impl<F, B, E, R> crate::DeploymentClient for Invoke<F>
where
    F: Declare<Resource = Function<B, E, R>> + Default + 'static,
    B: Bindings<Function> + Send + Sync,
    E: Trigger<R> + Serialize,
    R: DeserializeOwned + 'static,
{
    type Target = Function<B, E, R>;
    fn wiring(attrs: super::FunctionAttrs) -> String {
        attrs.arn
    }
}

/// What Lambda sends back when the function failed.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Failure {
    error_type: Option<String>,
    error_message: Option<String>,
}

impl<F, B, E, R> Invoke<F>
where
    F: Declare<Resource = Function<B, E, R>>,
    E: Trigger<R> + Serialize,
    R: DeserializeOwned,
{
    /// Invoke the function with `event` and wait for its reply. A function
    /// error fails the call with the message the function gave.
    pub async fn invoke(&self, event: &E) -> Result<R> {
        let payload = Blob::new(serde_json::to_vec(event)?);
        let response = self
            .client
            .invoke()
            .function_name(&self.arn)
            .payload(payload)
            .send()
            .await
            .map_err(|error| crate::aws::describe(&error))?;
        let body = response.payload().map(Blob::as_ref).unwrap_or_default();
        if let Some(kind) = response.function_error() {
            return Err(failed(&self.arn, kind, body));
        }
        if response.payload().is_none() {
            return Err(Error::msg("Lambda omitted the invocation response"));
        }
        serde_json::from_slice(body).context("reading the Lambda response")
    }
}

/// What a caller is told when the function failed: Lambda's kind of
/// failure, and the error type and message the function gave.
fn failed(function: &str, kind: &str, body: &[u8]) -> Error {
    let Failure {
        error_type,
        error_message,
    } = serde_json::from_slice(body).unwrap_or(Failure {
        error_type: None,
        error_message: None,
    });
    Error::msg(format!(
        "{function} failed ({kind}{}): {}",
        error_type.map(|t| format!(", {t}")).unwrap_or_default(),
        error_message.as_deref().unwrap_or("Lambda gave no message"),
    ))
}

#[cfg(test)]
mod tests {
    use super::failed;

    #[test]
    fn a_handler_error_reaches_the_caller_with_its_type_and_message() {
        let body = serde_json::to_vec(&crate::lambda::diagnose(crate::lambda::Error::from(
            "the queue is full",
        )))
        .unwrap();
        assert_eq!(
            failed("publish", "Unhandled", &body).to_string(),
            "publish failed (Unhandled, HandlerError): the queue is full"
        );
    }

    #[test]
    fn a_function_error_keeps_the_message_the_function_gave() {
        let body = br#"{"errorType":"&alloc::string::String","errorMessage":"the queue is full"}"#;
        assert_eq!(
            failed(
                "arn:aws:lambda:eu-north-1:1:function:publish",
                "Unhandled",
                body
            )
            .to_string(),
            "arn:aws:lambda:eu-north-1:1:function:publish failed (Unhandled, &alloc::string::String): the queue is full"
        );
        assert_eq!(
            failed("publish", "Unhandled", b"not json").to_string(),
            "publish failed (Unhandled): Lambda gave no message"
        );
    }
}
