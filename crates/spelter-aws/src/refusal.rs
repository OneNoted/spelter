use spelter::ErrorKind;

pub(crate) fn kind_of(code: Option<&str>, status: Option<u16>) -> ErrorKind {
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
            // https://docs.aws.amazon.com/AWSSimpleQueueService/latest/APIReference/API_CreateQueue.html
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
