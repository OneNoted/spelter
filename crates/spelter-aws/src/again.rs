use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Request, Response};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC};
use spelter::futures::stream::{self, BoxStream, StreamExt, TryStreamExt};
use spelter::{Error, ErrorKind, Result};

use crate::refusal::code_of;

#[cfg(test)]
mod tests;

const ATTEMPTS: u32 = 3;
const LONGEST: Duration = Duration::from_secs(20);

// https://datatracker.ietf.org/doc/html/rfc3986#section-2.3
pub(crate) const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Service {
    Bedrock,
    #[cfg(any(feature = "cloudflare", test))]
    S3,
    #[cfg(any(all(feature = "cloudflare", feature = "sqs"), test))]
    Sqs,
    #[cfg(any(all(feature = "cloudflare", feature = "invoke"), test))]
    Lambda,
}

impl Service {
    fn fails_by_itself(self) -> bool {
        match self {
            #[cfg(any(feature = "cloudflare", test))]
            Service::S3 => true,
            _ => false,
        }
    }
}

// https://docs.rs/crate/aws-smithy-runtime/1.17.1/source/src/client/retries/token_bucket.rs
struct Quota {
    left: AtomicU32,
    paid: AtomicU32,
}

impl Quota {
    const FULL: u32 = 500;

    const fn new() -> Self {
        Quota {
            left: AtomicU32::new(Self::FULL),
            paid: AtomicU32::new(0),
        }
    }

    fn of(service: Service) -> &'static Quota {
        static QUOTAS: [Quota; 4] = [const { Quota::new() }; 4];
        &QUOTAS[service as usize]
    }

    fn pay(&self, cost: u32) -> bool {
        let left = |left: u32| left.checked_sub(cost);
        let paid = self.left.try_update(Relaxed, Relaxed, left).is_ok();
        if paid {
            self.paid.store(cost, Relaxed);
        }
        paid
    }

    fn succeeded(&self) {
        let back = self.paid.swap(0, Relaxed).max(1);
        self.left
            .update(Relaxed, Relaxed, |left| (left + back).min(Self::FULL));
    }
}

pub(crate) type Unread = BoxStream<'static, Result<Bytes>>;

pub(crate) trait Line {
    fn fetch(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Result<Response<Unread>>> + Send;
    fn pause(&self, duration: Duration) -> impl Future<Output = ()> + Send;
    fn chance(&self) -> f64;
}

pub(crate) async fn read(unread: Unread) -> Result<Bytes> {
    let mut parts: Vec<Bytes> = unread.try_collect().await?;
    Ok(match parts.len() {
        1 => parts.remove(0),
        _ => parts.concat().into(),
    })
}

#[derive(Clone, Copy)]
struct Again {
    throttled: bool,
    after: Option<Duration>,
}

impl Again {
    const PASSING: Again = Again {
        throttled: false,
        after: None,
    };

    fn cost(self) -> u32 {
        if self.throttled { 5 } else { 14 }
    }

    // https://docs.rs/crate/aws-smithy-runtime/1.17.1/source/src/client/retries/strategy/standard.rs
    fn wait(self, attempt: u32, chance: f64) -> Duration {
        let first = Duration::from_millis(if self.throttled { 1000 } else { 50 });
        let wait = first.saturating_mul(1 << (attempt - 1));
        let wait = wait.min(LONGEST).mul_f64(chance);
        let longest = wait + Duration::from_secs(5);
        self.after.map_or(wait, |after| after.clamp(wait, longest))
    }
}

// https://docs.rs/crate/aws-runtime/1.12.0/source/src/retries/classifiers.rs
fn again(service: Service, status: u16, headers: &HeaderMap, body: &[u8]) -> Option<Again> {
    let after = headers.get("x-amz-retry-after");
    let after = after.and_then(|after| after.to_str().ok()?.parse().ok());
    let after = after.map(Duration::from_millis);
    let because = |throttled| Some(Again { throttled, after });
    match code_of(headers, body).as_deref() {
        Some(
            "Throttling"
            | "ThrottlingException"
            | "ThrottledException"
            | "RequestThrottledException"
            | "TooManyRequestsException"
            | "ProvisionedThroughputExceededException"
            | "TransactionInProgressException"
            | "RequestLimitExceeded"
            | "BandwidthLimitExceeded"
            | "LimitExceededException"
            | "RequestThrottled"
            | "SlowDown"
            | "PriorRequestNotComplete"
            | "EC2ThrottledException",
        ) => because(true),
        Some("RequestTimeout" | "RequestTimeoutException") => because(false),
        Some("InternalError") if service.fails_by_itself() => because(false),
        _ => match status {
            429 => because(true),
            500 | 502 | 503 | 504 => because(false),
            _ => None,
        },
    }
}

#[cfg(feature = "cloudflare")]
pub(crate) async fn send(
    line: &impl Line,
    service: Service,
    request: Request<Bytes>,
) -> Result<Response<Bytes>> {
    let answered = attempts(line, Quota::of(service), service, request, true).await?;
    let (head, body) = answered.into_parts();
    let body = match body {
        Ok(unread) => read(unread).await?,
        Err(refusal) => refusal,
    };
    Ok(Response::from_parts(head, body))
}

pub(crate) async fn open(line: &impl Line, service: Service, request: Request<Bytes>) -> Answered {
    attempts(line, Quota::of(service), service, request, false).await
}

type Answered = Result<Response<Result<Unread, Bytes>>>;

async fn attempts(
    line: &impl Line,
    quota: &Quota,
    service: Service,
    request: Request<Bytes>,
    whole: bool,
) -> Answered {
    for attempt in 1.. {
        let fetched = line.fetch(request.clone()).await;
        let (answered, again) = answer(service, fetched, whole).await;
        let Some(again) = again else {
            if answered
                .as_ref()
                .is_ok_and(|answer| answer.status().is_success())
            {
                quota.succeeded();
            }
            return answered;
        };
        if attempt == ATTEMPTS || !quota.pay(again.cost()) {
            return answered;
        }
        line.pause(again.wait(attempt, line.chance())).await;
    }
    Err(Error::invalid("a request to AWS was never sent"))
}

async fn answer(
    service: Service,
    answered: Result<Response<Unread>>,
    whole: bool,
) -> (Answered, Option<Again>) {
    let response = match answered {
        Ok(response) => response,
        Err(error) => {
            let again = (error.kind() == ErrorKind::NotReady).then_some(Again::PASSING);
            return (Err(error), again);
        }
    };
    let (head, body) = response.into_parts();
    let succeeded = head.status.is_success();
    if succeeded && !whole {
        return (Ok(Response::from_parts(head, Ok(body))), None);
    }
    let body = match read(body).await {
        Ok(body) => body,
        Err(error) => {
            let error = Error::not_ready(format!("the answer of AWS broke off: {error}"));
            return (Err(error), Some(Again::PASSING));
        }
    };
    let status = head.status.as_u16();
    if succeeded {
        let body = stream::iter([Ok(body)]).boxed();
        return (Ok(Response::from_parts(head, Ok(body))), None);
    }
    let again = again(service, status, &head.headers, &body);
    (Ok(Response::from_parts(head, Err(body))), again)
}
