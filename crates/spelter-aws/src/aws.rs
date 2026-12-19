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
    principal: String,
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
    #[cfg(all(not(spelter_function), feature = "sqs"))]
    pub(crate) local_delivery: bool,
    /// Handlers run on this machine, against an emulator, not in Lambda.
    #[cfg(not(spelter_function))]
    pub(crate) local: bool,
    #[cfg(not(spelter_function))]
    profile: Option<(String, aws_config::Region)>,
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

    /// Use this profile and region for one named client. This selection
    /// takes precedence over CLI arguments and ambient credentials.
    #[cfg(not(spelter_function))]
    pub fn profile(name: impl Into<String>, region: impl Into<String>) -> Self {
        Self {
            profile: Some((name.into(), aws_config::Region::new(region.into()))),
            ..Self::from_env()
        }
    }

    /// Use an SDK configuration you built yourself, for example one that
    /// points at an emulator.
    pub fn from_config(config: SdkConfig) -> Self {
        Self::new(Some(config))
    }

    #[cfg(not(spelter_function))]
    pub(crate) fn for_dev(config: SdkConfig) -> Self {
        Self {
            #[cfg(feature = "sqs")]
            local_delivery: true,
            local: true,
            ..Self::from_config(config)
        }
    }

    fn new(config: Option<SdkConfig>) -> Self {
        Aws {
            #[cfg(all(not(spelter_function), feature = "sqs"))]
            local_delivery: false,
            #[cfg(not(spelter_function))]
            local: false,
            #[cfg(not(spelter_function))]
            profile: None,
            inner: Arc::new(Inner {
                config: OnceCell::new_with(config),
                #[cfg(not(spelter_function))]
                identity: OnceCell::new(),
            }),
        }
    }

    #[cfg(not(spelter_function))]
    pub(crate) async fn destination_id(&self) -> Result<Option<String>> {
        let id = self.identity().await?;
        let mut destination = format!("{}:{}:{}", id.partition, id.account_id, id.region);
        if let Some(endpoint) = self.config().await.endpoint_url() {
            use sha2::{Digest, Sha256};
            // Two private emulators can have identical account IDs. Never
            // include endpoint credentials in state or user-facing evidence.
            use std::fmt::Write;
            destination.push(':');
            for byte in Sha256::digest(endpoint.as_bytes()) {
                write!(destination, "{byte:02x}").unwrap();
            }
        }
        Ok(Some(destination))
    }

    /// Verify the caller and report the account, region and endpoint
    /// fingerprint pinned by a saved deployment.
    #[cfg(not(spelter_function))]
    pub async fn caller(&self) -> Result<spelter::AuthIdentity> {
        Ok(spelter::AuthIdentity {
            principal: self.identity().await?.principal.clone(),
            destination: self.destination_id().await?,
        })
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
        let env = crate::lambda::Env::new(self.config().await.clone(), Default::default());
        C::connect(C::wiring(attrs), &env).await
    }

    /// The SDK configuration, loaded on first use.
    pub async fn config(&self) -> &SdkConfig {
        self.inner
            .config
            .get_or_init(|| async {
                let loader = aws_config::defaults(BehaviorVersion::latest());
                #[cfg(not(spelter_function))]
                let loader = if let Some(name) = self
                    .profile
                    .as_ref()
                    .map(|(name, _)| name.clone())
                    .or_else(spelter::profile)
                {
                    // profile_name alone leaves ambient credentials ahead of
                    // the profile in the SDK's default credential chain.
                    let region = match &self.profile {
                        Some((_, region)) => Some(region.clone()),
                        None => {
                            aws_config::default_provider::region::DefaultRegionChain::builder()
                                .profile_name(&name)
                                .build()
                                .region()
                                .await
                        }
                    };
                    let config = aws_config::provider_config::ProviderConfig::default()
                        .with_region(region.clone());
                    let credentials =
                        aws_config::profile::ProfileFileCredentialsProvider::builder()
                            .configure(&config)
                            .profile_name(&name)
                            .build();
                    loader
                        .profile_name(name)
                        .region(region)
                        .credentials_provider(credentials)
                } else {
                    loader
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
                    .map_err(|error| describe(&error).context("checking AWS identity"))?;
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
                    principal: caller.arn().unwrap_or(&account_id).to_owned(),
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
            | "NoSuchVersion"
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
            // SQS reserves a deleted name for at least 60 seconds. Retry
            // through the engine so each attempt rechecks ownership.
            | "QueueDeletedRecently"
            | "AWS.SimpleQueueService.QueueDeletedRecently"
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

/// True if Lambda refused a call only because an IAM change it depends on
/// has not reached it yet: a role created moments ago that it cannot
/// assume, or a policy written moments ago that it cannot see.
///
/// This is the one place the provider reads an error's message. Lambda
/// reports both with `InvalidParameterValueException`, the code it uses for
/// every invalid parameter, and IAM has no call that says a change has
/// propagated, so the wording is all AWS leaves. The engine retries, with
/// backoff and for a bounded time, so a role that really is wrong is still
/// reported, with Lambda's message, once that time is up.
fn waits_for_iam(code: Option<&str>, message: Option<&str>) -> bool {
    code == Some("InvalidParameterValueException")
        && message.is_some_and(|message| {
            // CreateFunction and UpdateFunctionConfiguration with a new role.
            message.contains("cannot be assumed by Lambda")
                // CreateEventSourceMapping before the role's new policy
                // reached Lambda.
                || message.contains("execution role does not have permissions")
                // https://github.com/hashicorp/terraform-provider-aws/blob/main/internal/service/lambda/function.go
                || message.contains("KMS key is invalid for CreateGrant")
        })
}

const AWS_SETUP: &str = "Check the selected AWS profile and region. For SSO, run cargo spelter auth login aws --profile NAME.";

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
            let kind = if waits_for_iam(service.code(), service.message()) {
                ErrorKind::NotReady
            } else {
                kind_of(service.code(), status)
            };
            match (service.code(), service.message()) {
                (Some(code), Some(message)) => Error::new(kind, format!("{code}: {message}")),
                (Some(code), None) => Error::new(kind, code.to_string()),
                _ => Error::new(kind, service.to_string()),
            }
        }
        SdkError::DispatchFailure(failure) if !failure.is_io() && !failure.is_timeout() => {
            Error::invalid(format!("AWS could not send the request. {AWS_SETUP}"))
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

#[cfg(test)]
mod tests {
    use super::{ErrorKind, kind_of, waits_for_iam};

    #[test]
    fn only_lambda_waiting_for_iam_is_told_from_an_invalid_parameter() {
        let invalid = Some("InvalidParameterValueException");
        for message in [
            "The role defined for the function cannot be assumed by Lambda.",
            "The function execution role does not have permissions to call ReceiveMessage on SQS",
            "The provided execution role does not have permissions to call ReceiveMessage on SQS",
            "Lambda was unable to configure access to your environment variables because the KMS key is invalid for CreateGrant. Please check your KMS key settings. KMS Exception: InvalidArnException KMS Message: ARN does not refer to a valid principal",
        ] {
            assert!(waits_for_iam(invalid, Some(message)), "{message}");
        }
        assert!(!waits_for_iam(
            invalid,
            Some("Memory size must be at least 128")
        ));
        assert!(!waits_for_iam(invalid, None));
        assert!(!waits_for_iam(
            Some("AccessDeniedException"),
            Some("cannot be assumed by Lambda")
        ));
        assert_eq!(kind_of(invalid, Some(400)), ErrorKind::Invalid);
    }
}

#[cfg(not(spelter_function))]
fn selected_profile() -> Option<String> {
    spelter::profile().or_else(|| std::env::var("AWS_PROFILE").ok().filter(|s| !s.is_empty()))
}

#[cfg(not(spelter_function))]
fn local_cli() -> std::process::Command {
    let mut command = std::process::Command::new("aws");
    spelter::tool_environment(&mut command);
    for key in [
        "AWS_CONFIG_FILE",
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_CA_BUNDLE",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.env("AWS_PAGER", "");
    command
}

#[cfg(not(spelter_function))]
fn profiles() -> Result<spelter::AuthProfiles> {
    let result = local_cli().args(["configure", "list-profiles"]).output()?;
    if !result.status.success() {
        return Err(Error::invalid("check AWS CLI configuration"));
    }
    Ok(spelter::AuthProfiles {
        selected: selected_profile(),
        names: String::from_utf8(result.stdout)?
            .lines()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
    })
}

#[cfg(not(spelter_function))]
fn login(scopes: &[String]) -> Result<()> {
    if !scopes.is_empty() {
        return Err(Error::invalid(
            "select an AWS SSO profile instead of supplying scopes",
        ));
    }
    let name = selected_profile()
        .filter(|s| !s.starts_with('-') && !s.trim().is_empty())
        .ok_or_else(|| {
            Error::invalid(
                "select an SSO profile with --profile NAME or run aws configure sso first",
            )
        })?;
    let mut command = local_cli();
    spelter::login_environment(&mut command);
    let status = command
        .args(["sso", "login", "--profile", &name])
        .status()
        .map_err(|_| Error::invalid("install the AWS CLI to sign in"))?;
    if !status.success() {
        return Err(Error::msg("AWS SSO login failed"));
    }
    Ok(())
}

#[cfg(not(spelter_function))]
spelter::contribute!(spelter::AuthProvider {
    name: "aws",
    environment: &[
        "SPELTER_PROFILE",
        "AWS_PROFILE",
        "AWS_REGION",
        "AWS_CONFIG_FILE",
        "AWS_SHARED_CREDENTIALS_FILE"
    ],
    setup: AWS_SETUP,
    status: || Box::pin(async { Aws::from_env().caller().await }),
    profiles: Some(profiles),
    login: Some(login),
});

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
