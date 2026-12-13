//! Synchronous JSON calls to the bound Lambda function.
use std::marker::PhantomData;

use aws_sdk_lambda::{Client, primitives::Blob};
use serde::{Serialize, de::DeserializeOwned};
use spelter::{Error, Grant, prelude::*};

use super::{Env, Function, FunctionAttrs};
use crate::iam::Statement;

/// Grants `lambda:InvokeFunction` on the single function declared by `F`.
/// Enable the `invoke` feature on `spelter-aws` in the calling application.
pub struct InvokeFunction<F> {
    client: Client,
    arn: String,
    marker: PhantomData<fn() -> F>,
}

impl<F> Bindings<Function> for InvokeFunction<F>
where
    F: Declare + Default + 'static,
    F::Resource: Resource<Attrs = FunctionAttrs>,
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
            marker: PhantomData,
        })
    }
}

impl<F> InvokeFunction<F> {
    /// Wait for a JSON response. A function error fails the call even when
    /// the Lambda service accepted the request.
    pub async fn invoke<T: DeserializeOwned>(&self, request: impl Serialize) -> Result<T> {
        let payload = Blob::new(serde_json::to_vec(&request)?);
        let response = self
            .client
            .invoke()
            .function_name(&self.arn)
            .payload(payload)
            .send()
            .await
            .map_err(|error| crate::aws::describe(&error))?;
        if let Some(kind) = response.function_error() {
            return Err(Error::msg(format!(
                "{} returned a function error ({kind})",
                self.arn
            )));
        }
        let body = response
            .payload()
            .ok_or_else(|| Error::msg("Lambda omitted the invocation response"))?;
        serde_json::from_slice(body.as_ref()).context("reading the Lambda response")
    }
}
