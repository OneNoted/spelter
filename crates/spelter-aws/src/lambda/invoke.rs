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
    E: Serialize,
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
            let failure = serde_json::from_slice::<Failure>(body).ok();
            let (error_type, message) = failure
                .map(|f| (f.error_type, f.error_message))
                .unwrap_or_default();
            return Err(Error::msg(format!(
                "{} failed ({kind}{}): {}",
                self.arn,
                error_type.map(|t| format!(", {t}")).unwrap_or_default(),
                message.as_deref().unwrap_or("Lambda gave no message"),
            )));
        }
        if response.payload().is_none() {
            return Err(Error::msg("Lambda omitted the invocation response"));
        }
        serde_json::from_slice(body).context("reading the Lambda response")
    }
}
