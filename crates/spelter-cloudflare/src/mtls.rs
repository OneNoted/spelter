//! mTLS certificates: a client certificate and its key, kept by the
//! account, which a Worker can [present to an origin](https://developers.cloudflare.com/workers/runtime-apis/bindings/mtls/).
//!
//! ```no_run
//! use spelter_cloudflare::mtls::Certificate;
//!
//! spelter::secret! {
//!     /// The client certificate's private key, in PEM.
//!     pub OriginKey = "ORIGIN_KEY";
//! }
//!
//! spelter::declare! {
//!     pub Origin: Certificate = Certificate::new("Origin", "-----BEGIN CERTIFICATE-----\n…").private_key(OriginKey);
//! }
//! ```
//!
//! Cloudflare never returns the private key, and it is never in a plan or
//! in state. Cloudflare cannot change a certificate in place: a changed
//! certificate replaces it, and a changed key alone is refused.
//!
//! A Worker presents a certificate through a [`Client`] field.

use std::marker::PhantomData;

use spelter::prelude::*;
use spelter::{Bindings, Grant, Input, Secret};

use crate::binding::{Allow, binding_name_of};
use crate::worker::{Env, Request, Response, Target, Worker};

#[spelter::attrs]
pub struct CertificateAttrs {
    /// What a binding names the certificate by.
    pub id: String,
    pub name: String,
    pub ca: bool,
    /// In PEM, as Cloudflare keeps it.
    pub certificates: String,
    pub issuer: Option<String>,
    pub expires_on: Option<String>,
    /// `None` in local development.
    pub account_id: Option<String>,
}

/// An mTLS certificate.
#[spelter::resource("Cloudflare.MtlsCertificate", attrs = CertificateAttrs, provider = crate::Cloudflare)]
pub struct Certificate {
    /// In PEM, the certificate itself first in the chain. Changing it
    /// replaces the certificate.
    #[prop(required, immutable)]
    pub certificates: String,
    /// In PEM.
    pub private_key: Option<Secret<String>>,
    /// A certificate authority, not a client certificate. Changing it
    /// replaces the certificate.
    #[prop(immutable)]
    pub ca: Option<bool>,
    /// Generated from the stack, stage and ID if omitted. Unique in the
    /// account. Changing it replaces the certificate.
    #[prop(immutable)]
    pub name: Option<String>,
}

#[cfg(not(spelter_function))]
impl crate::remote::plain::Plain for Certificate {
    const KIND: &'static str = "mtls";
    const PATH: &'static str = "mtls_certificates";
    const ID: &'static str = "id";
    const LONGEST: usize = 128;
    const WRITE_ONLY: &'static [&'static str] = &["private_key"];
    const MISSING: Option<(u16, u64)> = Some((400, 1472));
    const IN_USE: Option<(u64, &'static str)> = Some((
        1476,
        "a Worker, in this stack or another, still presents it",
    ));
    const LOOSE: &'static [&'static str] = &["certificates"];

    fn absent() -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::from_iter([("ca".to_owned(), false.into())])
    }

    fn secret_body(secrets: &CertificateSecrets) -> serde_json::Map<String, serde_json::Value> {
        let key = secrets.private_key.as_ref().map(|key| key.expose().clone());
        key.map(|key| ("private_key".to_owned(), key.into()))
            .into_iter()
            .collect()
    }
}

const CLIENT: &str = "Cloudflare.MtlsCertificate.Client";

#[cfg(not(spelter_function))]
type Grants<L> = std::collections::BTreeMap<String, spelter_core::Given<L>>;

#[cfg(not(spelter_function))]
fn presented<L>(given: &Grants<L>) -> impl Iterator<Item = (&str, &spelter_core::Tree<L>, &str)> {
    use spelter_core::Tree;
    let allowed = given.values().filter(|entry| entry.capability == CLIENT);
    let items = allowed.flat_map(|entry| match &entry.allow {
        Tree::List(items) => items.as_slice(),
        _ => &[],
    });
    items.filter_map(|item| {
        let Tree::Map(binding) = item else {
            return None;
        };
        let text = |field: &str| match binding.get(field) {
            Some(Tree::String(text)) => Some(text.as_str()),
            _ => None,
        };
        Some((
            text("name")?,
            binding.get("certificate_id")?,
            text("certificate_name")?,
        ))
    })
}

/// A certificate named by hand is replaced by deleting it first, which
/// Cloudflare refuses while a Worker presents it. The certificate a binding
/// names becomes unknown when it is replaced.
#[cfg(not(spelter_function))]
pub(crate) fn replaced_in_use(
    given: &Grants<spelter_core::Veil>,
    prior: &Grants<spelter_core::Seal>,
) -> Option<String> {
    use spelter_core::{Tree, Veil};
    presented(given).find_map(|(binding, id, named)| {
        let replaced = matches!(id, Tree::Leaf(Veil::Unknown));
        let before = presented(prior).any(|(was, _, before)| was == binding && before == named);
        (replaced && before).then(|| format!(
            "the binding {binding} presents the mTLS certificate {named}, which the changed certificate replaces under the same name, and Cloudflare keeps names unique and deletes no certificate a Worker uses, so the old one cannot go first: give the certificate another name in the same deploy, and the new one is made first and the binding moves to it"
        ))
    })
}

/// The capability to send requests that present the client certificate `C`
/// to their origin, and nothing else. The binding is named after `C`, so
/// `Client<Origin>` is `ORIGIN`. A certificate the program changes is
/// replaced under a new ID, and the same deploy moves the binding to it.
///
/// [`Client::fetch`] sends only https requests and follows no redirect, so
/// the certificate reaches no host the program did not name: a redirect
/// comes back as the response. Local Wrangler cannot present a certificate:
/// in local development a request through the binding fails and says so.
pub struct Client<C> {
    target: Target,
    name: String,
    certificate: PhantomData<fn() -> C>,
}

impl<C> Bindings<Worker> for Client<C>
where
    C: Declare<Resource = Certificate> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<C>();
        let certificate = cx.resolve::<C>();
        let binding = name.clone();
        cx.require(&certificate, "ca", move |id, ca| {
            (ca == Some(&serde_json::Value::Bool(true))).then(|| format!(
                "the binding {binding} presents the mTLS certificate {id}, which is declared a certificate authority with .ca(true), and a Worker presents only a client certificate: bind one declared without .ca(true)"
            ))
        });
        let fields = [
            ("certificate_id", Input::from(&certificate.id).erase()),
            ("certificate_name", Input::from(&certificate.name).erase()),
        ];
        Ok(Grant::new(CLIENT, name.clone())
            .may("present", &certificate)
            .allow(Allow::binding(&name, "mtls_certificate", fields)))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let fetcher = env.service(&name).map_err(|error| {
            spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
        })?;
        Ok(Client {
            target: Target::Live(fetcher),
            name,
            certificate: PhantomData,
        })
    }
}

// A redirect the fetch followed would present the certificate to the host it names.
// https://developers.cloudflare.com/workers/runtime-apis/request/
async fn unredirected(fetcher: &::worker::Fetcher, request: Request) -> spelter::Result<Response> {
    use ::worker::worker_sys::web_sys;
    let request = ::worker::request_to_wasm(request.into_inner())?;
    let init = web_sys::RequestInit::new();
    init.set_redirect(web_sys::RequestRedirect::Manual);
    let request = crate::js(web_sys::Request::new_with_request_and_init(&request, &init))?;
    let response = fetcher
        .fetch_request(::worker::Request::from(request))
        .await?;
    Ok(Response::from(response.map(crate::worker::Body::stream)))
}

impl<C: Declare> Client<C> {
    /// A client that answers each request with `answer`, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering<F, Fut>(answer: F) -> Self
    where
        F: Fn(Request) -> Fut + 'static,
        Fut: std::future::Future<Output = spelter::Result<Response>> + 'static,
    {
        Client {
            target: Target::Answering(std::sync::Arc::new(move |request| {
                Box::pin(answer(request))
            })),
            name: binding_name_of::<C>(),
            certificate: PhantomData,
        }
    }
}

impl<C> Client<C> {
    /// Send `request` to the origin its URL names, presenting the
    /// certificate.
    pub async fn fetch(&self, request: Request) -> spelter::Result<Response> {
        let name = &self.name;
        if request.uri().scheme_str() != Some("https") {
            return Err(spelter::Error::invalid(format!(
                "a request through the mTLS binding {name} needs an https URL that names its origin, such as https://origin.example.com/, since a certificate is presented only over TLS"
            )));
        }
        let fetched = match &self.target {
            Target::Live(fetcher) => unredirected(fetcher, request).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Target::Answering(_) => self.target.fetch(request).await,
        };
        fetched.map_err(|error| match error.to_string().contains("needs to be run remotely") {
            true => spelter::Error::invalid(format!(
                "local Wrangler cannot present the client certificate of the mTLS binding {name}: a request through it works once deployed"
            )),
            false => error,
        })
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;

    spelter::declare! {
        pub Origin: Certificate = Certificate::new("Origin", "PEM");
    }

    #[tokio::test]
    async fn a_request_through_a_client_names_its_origin() {
        let client = Client::<Origin>::answering(|request: Request| async move {
            Ok(Response::ok(request.uri().to_string()))
        });
        let sent = client.fetch(Request::get("https://origin.example.com/a"));
        let sent = sent.await.unwrap().text_body().await.unwrap();
        assert_eq!(sent, "https://origin.example.com/a");
        for url in ["/a", "http://origin.example.com/a"] {
            let refused = client.fetch(Request::get(url)).await.unwrap_err();
            assert_eq!(
                refused.to_string(),
                "a request through the mTLS binding ORIGIN needs an https URL that names its origin, such as https://origin.example.com/, since a certificate is presented only over TLS",
                "{url}"
            );
        }
    }
}
