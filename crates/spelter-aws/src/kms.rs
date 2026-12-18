//! Client-side stage encryption using an existing symmetric KMS key.
use crate::Aws;
#[cfg(not(spelter_function))]
use {
    aws_sdk_kms::{Client, primitives::Blob, types::DataKeySpec},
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
    // Never propagate SDK diagnostics or a service response containing key bytes.
    Error::invalid(
        "KMS stage key operation failed. Check the key ARN, region, permissions and encryption context",
    )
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

    fn generate<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<(DataKey, Value)>> {
        Box::pin(async move {
            // KMS generates the random AES_256 key and returns both copies.
            // https://docs.aws.amazon.com/kms/latest/APIReference/API_GenerateDataKey.html
            let response = Client::new(self.aws.config().await)
                .generate_data_key()
                .key_id(&self.key)
                .key_spec(DataKeySpec::Aes256)
                .set_encryption_context(Some(context(stack, stage)))
                .send()
                .await
                .map_err(|_| failed())?;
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
            let response = Client::new(self.aws.config().await)
                .encrypt()
                .key_id(&self.key)
                .plaintext(Blob::new(key.expose().to_vec()))
                .set_encryption_context(Some(context(stack, stage)))
                .send()
                .await
                .map_err(|_| failed())?;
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
            let response = Client::new(self.aws.config().await)
                .decrypt()
                .key_id(&self.key)
                .ciphertext_blob(Blob::new(bytes))
                .set_encryption_context(Some(context(stack, stage)))
                .send()
                .await
                .map_err(|_| failed())?;
            plaintext(response.plaintext())
        })
    }
}
