use http::{HeaderMap, Response};
use spelter::{Error, ErrorKind};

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

// https://smithy.io/2.0/aws/protocols/aws-json-1_0-protocol.html#operation-error-serialization
pub(crate) fn code_of(headers: &HeaderMap, body: &[u8]) -> Option<String> {
    if body.trim_ascii_start().starts_with(b"<") {
        return elements(&String::from_utf8_lossy(body), "Code").next();
    }
    let header = headers.get("x-amzn-errortype");
    let header = header.and_then(|value| Some(value.to_str().ok()?.to_owned()));
    let code = header.or_else(|| {
        let body: serde_json::Value = serde_json::from_slice(body).ok()?;
        let said = body.get("__type").or_else(|| body.get("code"));
        said?.as_str().map(str::to_owned)
    })?;
    let code = code.split(':').next().unwrap_or_default();
    Some(code.rsplit('#').next().unwrap_or_default().to_owned())
}

pub(crate) fn elements(xml: &str, name: &str) -> impl Iterator<Item = String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let parts = xml.split(open.as_str()).skip(1);
    let texts = parts.filter_map(|part| part.split_once(close.as_str()));
    let texts: Vec<String> = texts.map(|(text, _)| plain(text)).collect();
    texts.into_iter()
}

// https://www.w3.org/TR/xml/#sec-predefined-ent
fn plain(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

pub(crate) type Refused = (Option<String>, Error);

pub(crate) fn refused<T>(service: &str, response: Response<T>, body: &[u8]) -> Refused {
    let status = response.status();
    let code = code_of(response.headers(), body);
    let body: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let mut said = ["message", "Message"].iter();
    let said = said.find_map(|name| body.get(name)?.as_str());
    let kind = kind_of(code.as_deref(), Some(status.as_u16()));
    let error = match (&code, said) {
        (Some(code), Some(message)) => Error::new(kind, format!("{code}: {message}")),
        (Some(code), None) => Error::new(kind, code.clone()),
        _ => Error::new(kind, format!("{service} answered {status}")),
    };
    (code, error)
}
