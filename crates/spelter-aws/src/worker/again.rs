use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::Duration;

use spelter::{Error, ErrorKind, Result};
use spelter_cloudflare::identity::Signer;
use spelter_cloudflare::worker::{Body, Request, Response, header::HeaderMap};

use super::code_of;

#[cfg(test)]
mod tests;

const ATTEMPTS: u32 = 3;
const LONGEST: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Service {
    S3,
    #[cfg(any(feature = "sqs", test))]
    Sqs,
    #[cfg(any(feature = "invoke", test))]
    Lambda,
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
        static QUOTAS: [Quota; 3] = [Quota::new(), Quota::new(), Quota::new()];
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

trait Line {
    fn fetch(&self, request: Request) -> impl Future<Output = Result<Response>> + Send;
    fn pause(&self, duration: Duration) -> impl Future<Output = ()> + Send;
    fn chance(&self) -> f64;
}

impl Line for Signer {
    fn fetch(&self, request: Request) -> impl Future<Output = Result<Response>> + Send {
        Signer::fetch(self, request)
    }

    fn pause(&self, duration: Duration) -> impl Future<Output = ()> + Send {
        Signer::pause(self, duration)
    }

    fn chance(&self) -> f64 {
        Signer::chance(self)
    }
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
        Some("InternalError") if service == Service::S3 => because(false),
        _ => match status {
            429 => because(true),
            500 | 502 | 503 | 504 => because(false),
            _ => None,
        },
    }
}

pub(crate) async fn send(line: &Signer, service: Service, request: Request) -> Result<Response> {
    attempts(line, Quota::of(service), service, request).await
}

async fn attempts(
    line: &impl Line,
    quota: &Quota,
    service: Service,
    request: Request,
) -> Result<Response> {
    let (head, body) = request.into_inner().into_parts();
    let body = body.bytes().await?;
    for attempt in 1.. {
        let mut request = Request::new(head.method.clone(), "/", Body::from(body.clone()));
        *request.uri_mut() = head.uri.clone();
        *request.headers_mut() = head.headers.clone();
        let (answered, again) = answer(service, line.fetch(request).await).await;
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

async fn answer(service: Service, answered: Result<Response>) -> (Result<Response>, Option<Again>) {
    let response = match answered {
        Ok(response) => response,
        Err(error) => {
            let again = (error.kind() == ErrorKind::NotReady).then_some(Again::PASSING);
            return (Err(error), again);
        }
    };
    let (head, body) = response.into_inner().into_parts();
    let body = match body.bytes().await {
        Ok(body) => body,
        Err(error) => {
            let error = Error::not_ready(format!("the answer of AWS broke off: {error}"));
            return (Err(error), Some(Again::PASSING));
        }
    };
    let status = head.status;
    let again = match status.is_success() {
        true => None,
        false => again(service, status.as_u16(), &head.headers, &body),
    };
    let mut response = Response::new(status, Body::from(body));
    *response.headers_mut() = head.headers;
    (Ok(response), again)
}
