//! The AWS account and region a stack deploys to.

use std::sync::Arc;

use aws_config::{BehaviorVersion, SdkConfig};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
#[cfg(not(spelter_function))]
use spelter::Result;
use spelter::{Error, ErrorKind};
use tokio::sync::OnceCell;

/// Where the credentials deploy to.
#[cfg(not(spelter_function))]
#[derive(Clone, Debug)]
pub(crate) struct Identity {
    pub(crate) account_id: String,
    pub(crate) region: String,
    pub(crate) partition: String,
}

struct Inner {
    config: OnceCell<SdkConfig>,
    #[cfg(not(spelter_function))]
    identity: OnceCell<Identity>,
}

/// The AWS account and region a stack deploys to, and the provider of every
/// AWS resource in this crate.
///
/// A stack builds one from the environment the first time an AWS resource
/// is declared. Hand it one with `Stack::provide` to configure it
/// yourself.
///
/// Nothing is loaded until AWS is first called, so a program that only
/// plans an empty stack needs no credentials.
#[derive(Clone)]
pub struct Aws {
    inner: Arc<Inner>,
    #[cfg(not(spelter_function))]
    pub(crate) local_delivery: bool,
}

/// A runtime capability that can also connect to the result of a deployment.
#[cfg(not(spelter_function))]
pub trait DeploymentClient: spelter::Bindings<crate::lambda::Function> {
    type Target: spelter::Resource;
    fn wiring(attrs: <Self::Target as spelter::Resource>::Attrs) -> Self::Wiring;
}

impl Default for Aws {
    /// [`Aws::from_env`].
    fn default() -> Self {
        Aws::from_env()
    }
}

impl Aws {
    /// Use the standard AWS configuration: environment variables, the
    /// shared config and credentials files, SSO, and so on. `AWS_PROFILE`
    /// and `AWS_REGION` select a profile and a region.
    pub fn from_env() -> Self {
        Self::new(None)
    }

    /// Use an SDK configuration you built yourself, for example one that
    /// points at an emulator.
    pub fn from_config(config: SdkConfig) -> Self {
        Self::new(Some(config))
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn for_dev(config: SdkConfig) -> Self {
        Self {
            local_delivery: true,
            ..Self::from_config(config)
        }
    }

    fn new(config: Option<SdkConfig>) -> Self {
        Aws {
            #[cfg(not(spelter_function))]
            local_delivery: false,
            inner: Arc::new(Inner {
                config: OnceCell::new_with(config),
                #[cfg(not(spelter_function))]
                identity: OnceCell::new(),
            }),
        }
    }

    /// Connect to a deployed resource using this provider's credentials.
    /// This does not assume the deployed function's role.
    #[cfg(not(spelter_function))]
    pub async fn client<C: DeploymentClient>(
        &self,
        deployment: &spelter::Deployment,
        id: &str,
    ) -> Result<C> {
        let attrs = deployment.resource::<C::Target>(id)?;
        let env = crate::lambda::Env::new(self.config().await.clone());
        C::connect(C::wiring(attrs), &env).await
    }

    /// The SDK configuration, loaded on first use.
    pub async fn config(&self) -> &SdkConfig {
        self.inner
            .config
            .get_or_init(|| async {
                let loader = aws_config::defaults(BehaviorVersion::latest());
                #[cfg(not(spelter_function))]
                let loader = match spelter::profile() {
                    Some(name) => loader.profile_name(name),
                    None => loader,
                };
                loader.load().await
            })
            .await
    }

    #[cfg(not(spelter_function))]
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
    kind_of(code(error), status) == ErrorKind::NotFound
}

/// What kind of failure an AWS error code stands for. This is the one
/// place the provider tells the engine how to treat a failure: one that is
/// not ready is tried again, and a missing thing counts as deleted.
fn kind_of(code: Option<&str>, status: Option<u16>) -> ErrorKind {
    match code {
        Some(
            "NoSuchBucket"
            | "NoSuchKey"
            | "QueueDoesNotExist"
            | "AWS.SimpleQueueService.NonExistentQueue"
            | "NoSuchEntity"
            | "NoSuchEntityException"
            | "NoSuchTagSet"
            | "NotFound"
            | "ParameterNotFound"
            | "ResourceNotFoundException",
        ) => ErrorKind::NotFound,
        Some(
            "Throttling"
            | "ThrottlingException"
            | "TooManyRequestsException"
            | "RequestLimitExceeded"
            | "SlowDown"
            | "ServiceUnavailable"
            | "ServiceException"
            | "InternalError",
        ) => ErrorKind::NotReady,
        Some(
            "BucketAlreadyExists"
            | "BucketAlreadyOwnedByYou"
            | "EntityAlreadyExists"
            | "ResourceConflictException"
            | "OperationAborted",
        ) => ErrorKind::Conflict,
        Some(
            "ValidationException"
            | "ValidationError"
            | "InvalidParameterValueException"
            | "InvalidBucketName"
            | "MalformedPolicyDocument",
        ) => ErrorKind::Invalid,
        _ => match status {
            Some(404) => ErrorKind::NotFound,
            Some(429 | 500 | 502 | 503 | 504) => ErrorKind::NotReady,
            _ => ErrorKind::Other,
        },
    }
}

/// An AWS SDK error as a spelter error: the service's code and message
/// rather than the SDK's generic "service error", and the kind of failure
/// it is.
pub(crate) fn describe<E>(error: &SdkError<E, aws_sdk_s3::config::http::HttpResponse>) -> Error
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    let status = error
        .raw_response()
        .map(|response| response.status().as_u16());
    match error {
        SdkError::ServiceError(service) => {
            let service = service.err();
            let kind = kind_of(service.code(), status);
            match (service.code(), service.message()) {
                (Some(code), Some(message)) => Error::new(kind, format!("{code}: {message}")),
                (Some(code), None) => Error::new(kind, code.to_string()),
                _ => Error::new(kind, service.to_string()),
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
            // A request that never got an answer may work the next time.
            let kind = match other {
                SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) => ErrorKind::NotReady,
                _ => ErrorKind::Other,
            };
            Error::new(kind, message)
        }
    }
}

#[cfg(not(spelter_function))]
spelter::contribute!(spelter::Contribution {
    name: "aws",
    dev: Some(|app, dev| Box::pin(crate::emulator::dev(app, dev))),
    backends: &[],
    commands: &[spelter::ProviderCommand {
        name: "whoami",
        description: "Show the selected AWS account, partition and region",
        run: |args| Box::pin(async move {
            if !args.is_empty() {
                return Err(Error::invalid("aws whoami takes no arguments"));
            }
            let aws = Aws::from_env();
            let id = aws.identity().await?;
            Ok(
                serde_json::json!({"account": id.account_id, "region": id.region, "partition": id.partition}),
            )
        }),
    }],
});
