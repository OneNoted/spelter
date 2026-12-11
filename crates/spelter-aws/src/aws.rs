//! The AWS account and region a stack deploys to.

use std::sync::Arc;

use aws_config::{BehaviorVersion, SdkConfig};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use spelter::{Error, Result};
use tokio::sync::OnceCell;

/// Where the credentials deploy to.
#[derive(Clone, Debug)]
pub(crate) struct Identity {
    pub(crate) account_id: String,
    pub(crate) region: String,
    pub(crate) partition: String,
}

struct Inner {
    preset: Option<SdkConfig>,
    config: OnceCell<SdkConfig>,
    identity: OnceCell<Identity>,
}

/// The AWS account and region a stack deploys to, and the provider of every
/// AWS resource in this crate.
///
/// Pass one to `Stack::providers`. Without it, declaring an AWS resource
/// does not compile.
///
/// Nothing is loaded until AWS is first called, so a program that only
/// plans an empty stack needs no credentials.
#[derive(Clone)]
pub struct Aws {
    inner: Arc<Inner>,
}

impl Aws {
    /// Use the standard AWS configuration: environment variables, the
    /// shared config and credentials files, SSO, and so on. `AWS_PROFILE`
    /// and `AWS_REGION` select a profile and a region.
    pub fn from_env() -> Self {
        Aws {
            inner: Arc::new(Inner {
                preset: None,
                config: OnceCell::new(),
                identity: OnceCell::new(),
            }),
        }
    }

    /// Use an SDK configuration you built yourself, for example one that
    /// points at an emulator.
    pub fn from_config(config: SdkConfig) -> Self {
        Aws {
            inner: Arc::new(Inner {
                preset: Some(config),
                config: OnceCell::new(),
                identity: OnceCell::new(),
            }),
        }
    }

    /// The SDK configuration, loaded on first use.
    pub async fn config(&self) -> &SdkConfig {
        self.inner
            .config
            .get_or_init(|| async {
                match &self.inner.preset {
                    Some(config) => config.clone(),
                    None => aws_config::load_defaults(BehaviorVersion::latest()).await,
                }
            })
            .await
    }

    pub(crate) async fn identity(&self) -> Result<&Identity> {
        self.inner
            .identity
            .get_or_try_init(|| async {
                let config = self.config().await;
                let region = config
                    .region()
                    .map(|region| region.to_string())
                    .ok_or_else(|| {
                        Error::msg(
                            "no AWS region is configured; set AWS_REGION or a region in your AWS profile",
                        )
                    })?;
                // Fails here, with advice, rather than deep inside the
                // first resource that happens to call AWS.
                let caller = aws_sdk_sts::Client::new(config)
                    .get_caller_identity()
                    .send()
                    .await
                    .map_err(|error| {
                        describe(&error).context(
                            "could not use your AWS credentials; sign in (for example `aws sso login`) or set AWS_PROFILE",
                        )
                    })?;
                let account_id = caller
                    .account()
                    .ok_or_else(|| {
                        Error::msg("AWS did not say which account the credentials belong to")
                    })?
                    .to_string();
                let partition = if region.starts_with("cn-") {
                    "aws-cn"
                } else if region.starts_with("us-gov-") {
                    "aws-us-gov"
                } else {
                    "aws"
                };
                Ok(Identity {
                    account_id,
                    region,
                    partition: partition.to_string(),
                })
            })
            .await
    }
}

/// The error code AWS returned, such as `NoSuchBucket`.
pub(crate) fn code<E: ProvideErrorMetadata, R>(error: &SdkError<E, R>) -> Option<&str> {
    match error {
        SdkError::ServiceError(service) => service.err().code(),
        _ => None,
    }
}

/// True if the error is AWS saying the thing does not exist.
pub(crate) fn is_missing<E: ProvideErrorMetadata>(
    error: &SdkError<E, aws_sdk_s3::config::http::HttpResponse>,
) -> bool {
    let status = error
        .raw_response()
        .map(|response| response.status().as_u16());
    matches!(
        code(error),
        Some(
            "NoSuchBucket"
                | "NoSuchKey"
                | "NoSuchEntity"
                | "NoSuchEntityException"
                | "NoSuchTagSet"
                | "NotFound"
                | "ParameterNotFound"
                | "ResourceNotFoundException"
        )
    ) || status == Some(404)
}

/// An AWS SDK error as a spelter error, with the service's code and message
/// rather than the SDK's generic "service error".
pub(crate) fn describe<E, R>(error: &SdkError<E, R>) -> Error
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match error {
        SdkError::ServiceError(service) => {
            let service = service.err();
            match (service.code(), service.message()) {
                (Some(code), Some(message)) => Error::msg(format!("{code}: {message}")),
                (Some(code), None) => Error::msg(code.to_string()),
                _ => Error::msg(service.to_string()),
            }
        }
        other => {
            let mut message = other.to_string();
            let mut source = std::error::Error::source(other);
            while let Some(cause) = source {
                message.push_str(": ");
                message.push_str(&cause.to_string());
                source = cause.source();
            }
            Error::msg(message)
        }
    }
}
