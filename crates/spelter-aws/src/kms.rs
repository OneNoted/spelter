//! Client-side stage encryption using an existing symmetric KMS key.
use crate::Aws;
#[cfg(not(spelter_function))]
use {
    aws_sdk_kms::{
        Client,
        config::retry::RetryConfig,
        error::{ProvideErrorMetadata, SdkError},
        primitives::Blob,
        types::{DataKeySpec, KeyState},
    },
    base64::{Engine as _, engine::general_purpose::STANDARD},
    serde_json::Value,
    spelter::{BoxFuture, DataKey, Error, KeySource, Result},
    std::collections::HashMap,
};

/// Use a stable key ARN. The ARN and both context fields are public.
pub struct Kms {
    #[cfg(not(spelter_function))]
    aws: Aws,
    #[cfg(not(spelter_function))]
    key: String,
    #[cfg(not(spelter_function))]
    id: String,
}

impl Aws {
    /// Use this client's credentials and region for stage encryption.
    pub fn kms(&self, key_arn: impl Into<String>) -> Kms {
        #[cfg(not(spelter_function))]
        {
            let key = key_arn.into();
            Kms {
                aws: self.clone(),
                id: format!("aws-kms:{key}"),
                key,
            }
        }
        #[cfg(spelter_function)]
        {
            let _ = key_arn;
            Kms {}
        }
    }
}

#[cfg(not(spelter_function))]
fn context(stack: &str, stage: &str) -> HashMap<String, String> {
    // Exact, case-sensitive associated data, also available to IAM.
    // https://docs.aws.amazon.com/kms/latest/developerguide/encrypt_context.html
    HashMap::from([
        ("stack".into(), stack.into()),
        ("stage".into(), stage.into()),
    ])
}

#[cfg(not(spelter_function))]
fn failed() -> Error {
    Error::invalid("invalid KMS envelope or response. Check the key record and service endpoint")
}

#[cfg(not(spelter_function))]
impl Kms {
    async fn client(&self) -> Result<Client> {
        let config = self.aws.config().await;
        // A source ID must pin a particular regional key, not a mutable alias.
        // https://docs.aws.amazon.com/kms/latest/developerguide/concepts.html#key-id-key-ARN
        let parts: Vec<_> = self.key.split(':').collect();
        let ["arn", _, "kms", region, _, resource] = parts.as_slice() else {
            return Err(Error::invalid("KMS requires a regional key ARN"));
        };
        if !resource.starts_with("key/") || resource.len() == 4 {
            return Err(Error::invalid(
                "KMS requires a key ARN. Aliases can change targets",
            ));
        }
        if config.region().map(|r| r.as_ref()) != Some(*region) {
            return Err(Error::invalid(format!(
                "wrong KMS region. Configure the client for {region}"
            )));
        }
        // SDK standard exponential backoff and jitter, including throttling.
        // https://docs.aws.amazon.com/sdk-for-rust/latest/dg/retries.html
        Ok(Client::from_conf(
            aws_sdk_kms::config::Builder::from(config)
                .retry_config(RetryConfig::standard())
                .build(),
        ))
    }

    async fn response<T, E: ProvideErrorMetadata>(
        &self,
        client: &Client,
        response: std::result::Result<T, SdkError<E>>,
    ) -> Result<T> {
        let error = match response {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        // Whitelist the shape of the service code. Never render the error,
        // service message, request, response body or transport diagnostics.
        // https://docs.aws.amazon.com/kms/latest/APIReference/API_Decrypt.html#API_Decrypt_Errors
        let code = error
            .as_service_error()
            .and_then(|e| e.code())
            .filter(|s| {
                !s.is_empty() && s.len() <= 80 && s.bytes().all(|c| c.is_ascii_alphanumeric())
            })
            .unwrap_or("Unknown");
        let status = error.raw_response().map(|r| r.status().as_u16());
        if matches!(status, Some(429 | 500..=599))
            || matches!(
                error,
                SdkError::TimeoutError(_) | SdkError::DispatchFailure(_)
            )
            || matches!(
                code,
                "ThrottlingException"
                    | "Throttling"
                    | "TooManyRequestsException"
                    | "DependencyTimeoutException"
                    | "RequestTimeoutException"
                    | "KeyUnavailableException"
                    | "KMSInternalException"
            )
        {
            return Err(Error::not_ready(format!(
                "KMS {code} is temporary. Retry the operation"
            )));
        }
        let reason = match code {
            "DisabledException" => "key disabled",
            "IncorrectKeyException" => "wrong key. Use the original key ARN",
            "InvalidCiphertextException" => {
                "wrong key, damaged ciphertext or mismatched stack or stage"
            }
            "NotFoundException" => "key not found. Check the key ARN and region",
            "AccessDenied" | "AccessDeniedException" => {
                "access denied. Check IAM, key policy and encryption context"
            }
            "KMSInvalidStateException" => {
                // InvalidState covers several conditions. Only DescribeKey's
                // structured KeyState identifies a scheduled deletion reliably.
                // https://docs.aws.amazon.com/kms/latest/developerguide/key-state.html
                let description = client.describe_key().key_id(&self.key).send().await.ok();
                match description
                    .as_ref()
                    .and_then(|d| d.key_metadata()?.key_state())
                {
                    Some(KeyState::PendingDeletion | KeyState::PendingReplicaDeletion) => {
                        "key pending deletion"
                    }
                    Some(KeyState::Disabled) => "key disabled",
                    _ => "invalid key state. Check for pending deletion with kms:DescribeKey",
                }
            }
            _ => "stage key operation failed. Check the key ARN and service configuration",
        };
        Err(Error::invalid(format!("KMS {code}: {reason}")))
    }
}

#[cfg(not(spelter_function))]
fn plaintext(blob: Option<&Blob>) -> Result<DataKey> {
    Ok(DataKey::new(
        blob.ok_or_else(failed)?
            .as_ref()
            .try_into()
            .map_err(|_| failed())?,
    ))
}

#[cfg(not(spelter_function))]
fn ciphertext(blob: Option<&Blob>) -> Result<Value> {
    let blob = blob.filter(|b| !b.as_ref().is_empty()).ok_or_else(failed)?;
    Ok(Value::String(STANDARD.encode(blob.as_ref())))
}

#[cfg(not(spelter_function))]
impl KeySource for Kms {
    fn id(&self) -> &str {
        &self.id
    }

    fn public_error(&self, error: Error) -> Error {
        // All three operations construct only sanitized public errors.
        error
    }

    fn generate<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<(DataKey, Value)>> {
        Box::pin(async move {
            // KMS generates the random AES_256 key and returns both copies.
            // https://docs.aws.amazon.com/kms/latest/APIReference/API_GenerateDataKey.html
            let client = self.client().await?;
            let response = client
                .generate_data_key()
                .key_id(&self.key)
                .key_spec(DataKeySpec::Aes256)
                .set_encryption_context(Some(context(stack, stage)))
                .send()
                .await;
            let response = self.response(&client, response).await?;
            Ok((
                plaintext(response.plaintext())?,
                ciphertext(response.ciphertext_blob())?,
            ))
        })
    }

    fn wrap<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        key: &'a DataKey,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            // Only rewrap sends an existing data key, never a user's secret.
            // https://docs.aws.amazon.com/kms/latest/APIReference/API_Encrypt.html
            let client = self.client().await?;
            let response = client
                .encrypt()
                .key_id(&self.key)
                .plaintext(Blob::new(key.expose().to_vec()))
                .set_encryption_context(Some(context(stack, stage)))
                .send()
                .await;
            let response = self.response(&client, response).await?;
            ciphertext(response.ciphertext_blob())
        })
    }

    fn unwrap<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        payload: &'a Value,
    ) -> BoxFuture<'a, Result<DataKey>> {
        Box::pin(async move {
            // Pin KeyId even for a symmetric blob so state cannot select another key.
            // https://docs.aws.amazon.com/kms/latest/APIReference/API_Decrypt.html
            let bytes = STANDARD
                .decode(payload.as_str().ok_or_else(failed)?)
                .map_err(|_| failed())?;
            let client = self.client().await?;
            let response = client
                .decrypt()
                .key_id(&self.key)
                .ciphertext_blob(Blob::new(bytes))
                .set_encryption_context(Some(context(stack, stage)))
                .send()
                .await;
            let response = self.response(&client, response).await?;
            plaintext(response.plaintext())
        })
    }
}
