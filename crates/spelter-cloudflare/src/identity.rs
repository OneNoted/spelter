//! A Worker's identity: the ID Cloudflare gives it, by which another cloud can
//! trust it before it has any code.
//!
//! Cloudflare signs requests for a Worker that has a
//! [federated credential](https://developers.cloudflare.com/workers/configuration/federated-credentials/),
//! and the other side trusts the ID the Worker has. A binding that needs the ID
//! asks for it with [`of`]. The Worker then comes with an [`Identity`], which
//! makes it without code first, so what trusts it can be there before the code.
//! What trusts it is declared with [`beside`].

use std::cell::RefCell;

use spelter::{Handle, Resource, Scope};

use crate::worker::{Request, Response};

#[spelter::attrs]
pub struct IdentityAttrs {
    /// Cloudflare's own, 32 hexadecimal digits. A Worker that is deleted and
    /// made again has another.
    pub id: String,
    pub name: String,
    /// `None` in local Wrangler.
    pub account_id: Option<String>,
    /// Who signs for the account's Workers, without `https://`. Local Wrangler
    /// signs nothing.
    pub issuer: String,
    /// What the issuer calls the Worker, made from its ID.
    pub subject: String,
}

impl IdentityAttrs {
    // https://developers.cloudflare.com/workers/configuration/federated-credentials/
    #[cfg(not(spelter_function))]
    pub(crate) fn new(id: String, name: String, account_id: Option<String>) -> Self {
        IdentityAttrs {
            issuer: issuer(account_id.as_deref().unwrap_or("local")),
            subject: format!("worker:{id}"),
            id,
            name,
            account_id,
        }
    }
}

#[cfg(not(spelter_function))]
pub(crate) fn issuer(account_id: &str) -> String {
    format!("oidc.cloudflare.com/accounts/{account_id}/federated")
}

/// The Worker itself, under its own name and with its own tags, before it has
/// code. It finds a Worker that is there already and changes nothing on it.
/// Deleting the Worker is the Worker's own.
#[spelter::resource("Cloudflare.Worker.Identity", attrs = IdentityAttrs, provider = crate::Cloudflare)]
pub struct Identity {
    /// The Worker's ID in the program.
    #[prop(required)]
    pub worker: String,
    /// The name of its script.
    #[prop(required, immutable)]
    pub name: String,
    /// The tag that marks the script as this Worker's.
    #[prop(required)]
    pub owner: String,
}

#[cfg(not(spelter_function))]
pub(crate) struct Declared {
    id: String,
    resource: Box<dyn Beside>,
}

#[cfg(not(spelter_function))]
impl Declared {
    pub(crate) fn declare(self, cx: &Scope) {
        self.resource.declare(cx);
    }
}

#[cfg(not(spelter_function))]
trait Beside: Send {
    fn as_any(&self) -> &dyn std::any::Any;
    fn declare(self: Box<Self>, cx: &Scope);
}

#[cfg(not(spelter_function))]
impl<R: Resource + PartialEq + Send> Beside for R {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn declare(self: Box<Self>, cx: &Scope) {
        cx.add(*self);
    }
}

/// Sends requests that Cloudflare signs as this Worker, through a binding of
/// the type `federated_credential`.
#[derive(Clone)]
pub struct Signer(std::sync::Arc<::worker::Fetcher>);

impl Signer {
    /// The binding `name` of the Worker.
    pub fn connect(env: &crate::worker::Env, name: &str) -> spelter::Result<Self> {
        use wasm_bindgen::JsCast;
        let fetcher = crate::binding::object(env, name, "a federated credential")?;
        let fetcher: ::worker::worker_sys::Fetcher = fetcher.unchecked_into();
        Ok(Signer(std::sync::Arc::new(fetcher.into())))
    }

    /// Send `request`, never from a cache. A redirect comes back as the
    /// response, and so does a refusal of the other cloud. It is an error when
    /// Cloudflare could not sign or send it.
    pub async fn fetch(&self, request: Request) -> spelter::Result<Response> {
        let answered = crate::worker::uncached(&self.0, request);
        ::worker::send::SendFuture::new(answered)
            .await
            .map_err(unsigned)
    }

    /// Wait for `duration` before trying again.
    pub async fn pause(&self, duration: std::time::Duration) {
        ::worker::send::SendFuture::new(::worker::Delay::from(duration)).await;
    }

    /// A random number from 0 to 1, so that Workers do not all try again at
    /// the same moment.
    pub fn chance(&self) -> f64 {
        ::worker::js_sys::Math::random()
    }
}

// https://developers.cloudflare.com/workers/configuration/federated-credentials/oidc-identity/#handle-errors
fn unsigned(error: spelter::Error) -> spelter::Error {
    let said = error.to_string();
    let said = said.strip_prefix("Error: ").unwrap_or(&said);
    let code = said.split(':').next().unwrap_or_default();
    // https://developers.cloudflare.com/workers/observability/errors/
    let lost = code.starts_with("Internal error") || code.starts_with("Network connection lost");
    if lost || code.ends_with("_unavailable") {
        return spelter::Error::not_ready(said.to_owned());
    }
    if code.ends_with("_assume_role_denied") {
        return spelter::Error::msg(format!(
            "the other cloud did not let this Worker take its role: {said}"
        ));
    }
    spelter::Error::msg(said.to_owned())
}

// https://developers.cloudflare.com/workers/configuration/compatibility-flags/#enable-cache-no-store-http-standard-api
#[cfg(not(spelter_function))]
pub(crate) fn too_early(date: &str, flags: &[String]) -> Option<String> {
    let set = |name: &str| flags.iter().any(|flag| flag == name);
    let on = set("cache_option_enabled") || date >= "2024-11-11" && !set("cache_option_disabled");
    (!on).then(|| {
        "a Worker that reaches another cloud reads past Cloudflare's cache, which needs the compatibility date 2024-11-11 or later, or the flag cache_option_enabled".to_owned()
    })
}

struct Asking {
    worker: String,
    #[cfg(not(spelter_function))]
    beside: Vec<Declared>,
}

thread_local! {
    static ASKING: RefCell<Option<Asking>> = const { RefCell::new(None) };
}

/// The identity of the Worker whose binding this is called from, in
/// [`Bindings::grant`](spelter::Bindings::grant).
pub fn of(cx: &Scope) -> spelter::Result<Handle<Identity>> {
    let worker = asking(|asking| asking.worker.clone())?;
    let worker = cx.reference::<crate::worker::Worker<()>>(&worker);
    beside(cx, "Identity", |id| {
        Identity::new(id, worker.id(), &worker.name, &worker.owner)
    })
}

/// Declares a resource beside the Worker whose binding this is called from, in
/// [`Bindings::grant`](spelter::Bindings::grant), such as the role it takes in
/// another cloud.
///
/// `declare` is given the ID, which is the Worker's followed by `name`. It
/// follows the Worker's removal policy, protection and renames. Bindings that
/// declare the same thing under one name share it, and a different thing under
/// that name gets a number after it. Two are the same when every prop and
/// choice is, and a value is the same when it refers to the same thing. Values
/// made with a closure, as by `map`, are the same only as clones of one.
pub fn beside<R: Resource + PartialEq + Send>(
    cx: &Scope,
    name: &str,
    #[cfg_attr(spelter_function, allow(unused_variables))] declare: impl Fn(&str) -> R,
) -> spelter::Result<Handle<R>> {
    #[cfg(not(spelter_function))]
    let id = asking(|asking| asking.declare(name, declare))?;
    #[cfg(spelter_function)]
    let id = asking(|asking| format!("{}{name}", asking.worker))?;
    Ok(cx.reference(&id))
}

#[cfg(not(spelter_function))]
impl Asking {
    fn declare<R: Resource + PartialEq + Send>(
        &mut self,
        name: &str,
        declare: impl Fn(&str) -> R,
    ) -> String {
        let mut id = format!("{}{name}", self.worker);
        let mut number = 1;
        loop {
            let resource = declare(&id);
            let Some(there) = self.beside.iter().find(|there| there.id == id) else {
                self.beside.push(Declared {
                    id: id.clone(),
                    resource: Box::new(resource),
                });
                return id;
            };
            if (*there.resource).as_any().downcast_ref() == Some(&resource) {
                return id;
            }
            number += 1;
            id = format!("{}{name}{number}", self.worker);
        }
    }
}

fn asking<T>(ask: impl FnOnce(&mut Asking) -> T) -> spelter::Result<T> {
    ASKING.with_borrow_mut(|asking| {
        asking.as_mut().map(ask).ok_or_else(|| {
            spelter::Error::invalid(
                "a Worker's identity is asked for by one of its bindings, while the Worker is declared",
            )
        })
    })
}

#[cfg(not(spelter_function))]
pub(crate) fn asked_by<T>(worker: &str, given: impl FnOnce() -> T) -> (T, Vec<Declared>) {
    let before = ASKING.replace(Some(Asking {
        worker: worker.to_owned(),
        beside: Vec::new(),
    }));
    let given = given();
    let asked = ASKING.replace(before);
    (given, asked.map(|asked| asked.beside).unwrap_or_default())
}

#[cfg(spelter_function)]
pub(crate) fn asked_by<T>(worker: &str, given: impl FnOnce() -> T) -> T {
    let worker = worker.to_owned();
    let before = ASKING.replace(Some(Asking { worker }));
    let given = given();
    ASKING.replace(before);
    given
}

#[cfg(all(test, not(spelter_function)))]
mod tests {
    use super::*;
    use spelter::ErrorKind;

    #[test]
    fn a_signed_read_needs_a_runtime_that_can_pass_the_cache_by() {
        let flag = |name: &str| vec![name.to_owned()];
        assert!(too_early("2024-11-10", &[]).is_some());
        assert!(too_early("2024-11-10", &flag("cache_option_enabled")).is_none());
        assert!(too_early("2024-11-11", &[]).is_none());
        assert!(too_early("2026-10-01", &flag("cache_option_disabled")).is_some());
    }

    #[test]
    fn a_request_that_was_not_signed_says_whether_to_try_again() {
        let kind = |said: &str| unsigned(spelter::Error::msg(said.to_owned()));
        for busy in [
            "aws_unavailable: 503",
            "Error: aws_unavailable: 503",
            "Internal error (reference: a1)",
            "Network connection lost.",
        ] {
            assert_eq!(kind(busy).kind(), ErrorKind::NotReady, "{busy}");
        }
        let denied = kind("aws_assume_role_denied: AccessDenied");
        assert_eq!(denied.kind(), ErrorKind::Other);
        assert_eq!(
            denied.to_string(),
            "the other cloud did not let this Worker take its role: aws_assume_role_denied: AccessDenied"
        );
        assert_eq!(
            kind("aws_host_not_allowed: x").to_string(),
            "aws_host_not_allowed: x"
        );
    }
}
