//! Rate limits: counts per key that Cloudflare keeps for a Worker.
//!
//! A limit is a type that implements [`Limit`], and a Worker reaches it
//! through a [`Limiter`] field.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::ratelimit::{self, Limit, Limiter, Period};
//! use spelter_cloudflare::worker::{Request, Response, StatusCode};
//!
//! pub struct Logins;
//!
//! impl Limit for Logins {
//!     const LIMIT: u32 = 5;
//!     const PERIOD: Period = Period::Minute;
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     logins: Limiter<Logins>,
//! }
//!
//! async fn login(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     let who = request.headers().get("cf-connecting-ip");
//!     let who = who.and_then(|ip| ip.to_str().ok()).unwrap_or_default();
//!     if !deps.logins.allows(who).await? {
//!         return Ok(Response::new(StatusCode::TOO_MANY_REQUESTS, "try again later"));
//!     }
//!     Ok(Response::ok("welcome"))
//! }
//! ```
//!
//! Cloudflare counts [in each location separately and approximately](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/):
//! a key can pass more often than the limit while counts spread. Local
//! Wrangler counts on the one machine.
//!
//! Every Worker of a stage that has a `Limiter<L>` shares its counts, and
//! no other stage does. The namespace Cloudflare counts in is a number from
//! 1 to 2^31 − 1, hashed from the stack, the stage and the full path of the
//! type `L`, which the plan shows.

use std::marker::PhantomData;

use spelter::{Bindings, Grant, Input, Scope};

use crate::binding::{Allow, binding_name, claim};
use crate::worker::{Env, Worker};

/// A limit on how often one key may pass, declared as a type.
pub trait Limit: 'static {
    /// How many calls a key may make in each period. At least 1.
    const LIMIT: u32;
    const PERIOD: Period;
}

/// The window Cloudflare counts in: [ten seconds or a minute](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/), and no other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Period {
    TenSeconds,
    Minute,
}

impl Period {
    fn seconds(self) -> u32 {
        match self {
            Period::TenSeconds => 10,
            Period::Minute => 60,
        }
    }
}

/// The capability to count calls against the limit `L`, and no other.
///
/// With the `testing` feature, [`Limiter::memory`] gives one that counts in
/// memory, in windows of the period aligned to the clock, so a handler can
/// be called in a native test.
pub struct Limiter<L> {
    backend: Backend,
    limit: PhantomData<fn() -> L>,
}

enum Backend {
    Live(::worker::RateLimiter),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, (u64, u32)>>>),
}

pub(crate) fn namespace(stack: &str, stage: &str, limit: &str) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in [stack, stage, limit].join("\0").bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    (hash % 0x7fff_ffff) as u32 + 1
}

impl<L: Limit> Bindings<Worker> for Limiter<L> {
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        const { assert!(L::LIMIT > 0, "a rate limit lets at least one call pass") };
        let path = std::any::type_name::<L>();
        let name = binding_name(crate::binding::base_name(path));
        let namespace = namespace(cx.stack(), cx.stage(), path);
        claim(
            cx,
            "rate limiters",
            &format!("the namespace {namespace}"),
            path,
        )?;
        let simple = crate::RateLimit {
            limit: L::LIMIT,
            period: L::PERIOD.seconds(),
        };
        Ok(
            Grant::new("Cloudflare.RateLimit.Limiter", name.clone()).allow(Allow::binding(
                &name,
                "ratelimit",
                [
                    ("namespace_id", Input::from(namespace.to_string()).erase()),
                    ("simple", Input::from(simple).erase()),
                ],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        use wasm_bindgen::JsCast;
        let binding = crate::binding::object(env, &name, "a rate limiter")?;
        Ok(Limiter {
            backend: Backend::Live(binding.unchecked_into()),
            limit: PhantomData,
        })
    }
}

impl<L: Limit> Limiter<L> {
    /// A limiter that counts in memory, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn memory() -> Self {
        Limiter {
            backend: Backend::Memory(Default::default()),
            limit: PhantomData,
        }
    }

    /// Whether `key` may pass now. A call that may not pass does not count.
    pub async fn allows(&self, key: &str) -> spelter::Result<bool> {
        match &self.backend {
            Backend::Live(limiter) => Ok(limiter
                .limit(key.to_owned())
                .await
                .map_err(crate::refusal::worker)?
                .success),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(counts) => {
                let seconds = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs();
                let window = seconds / u64::from(L::PERIOD.seconds());
                let mut counts = counts.lock().unwrap();
                let count = counts.entry(key.to_owned()).or_insert((window, 0));
                if count.0 != window {
                    *count = (window, 0);
                }
                if count.1 >= L::LIMIT {
                    return Ok(false);
                }
                count.1 += 1;
                Ok(true)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_namespace_is_a_positive_31_bit_number_of_the_stage_and_type() {
        let a = namespace("web", "prod", "app::Logins");
        assert!((1..=0x7fff_ffff).contains(&a));
        assert_eq!(a, namespace("web", "prod", "app::Logins"));
        assert_ne!(a, namespace("web", "dev", "app::Logins"));
        assert_ne!(a, namespace("web", "prod", "app::Signups"));
        assert_ne!(namespace("a", "bc", "x"), namespace("ab", "c", "x"));
    }
}
