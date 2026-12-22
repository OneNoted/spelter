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

use spelter::Secret;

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
