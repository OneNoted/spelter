//! Secrets Store: a secret someone else keeps in the account's store,
//! which a Worker [reads at run time](https://developers.cloudflare.com/secrets-store/integrations/workers/#3-access-the-secret-on-the-env-object).
//!
//! This is not how a program declares a secret of its own. That is
//! `spelter::secret!`, read through a `spelter::SecretValue<S>` field, on
//! every host. A Secrets Store secret is one Spelter does not create, hold
//! or change: the program looks it up, and the Worker is bound to it by
//! reference, so neither the plan, the upload nor state carries its value.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{secrets_store, worker::{Request, Response, Worker}};
//!
//! declare! {
//!     pub StripeKey: secrets_store::Secret = secrets_store::Secret::new("StripeKey", "0123456789abcdef0123456789abcdef", "stripe-key");
//!     pub Billing: Worker<BillingDeps> = Worker::new("Billing").handler(charge);
//! }
//!
//! #[derive(Bindings)]
//! pub struct BillingDeps {
//!     stripe: secrets_store::Read<StripeKey>,
//! }
//!
//! async fn charge(deps: &BillingDeps, _: Request) -> Result<Response> {
//!     let key = deps.stripe.get().await?;
//!     Ok(Response::ok(format!("{} characters", key.expose().len())))
//! }
//!
//! async fn stack(cx: Scope) -> Result<Outputs> {
//!     cx.lookup(StripeKey);
//!     cx.add(Billing);
//!     Ok(Outputs::default())
//! }
//! ```

use std::marker::PhantomData;

use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

use crate::binding::{Allow, binding_name_of};
use crate::worker::{Env, Worker};

#[spelter::attrs]
pub struct StoreAttrs {
    /// What a secret names its store by.
    pub id: String,
    pub name: String,
    /// `None` in local development.
    pub account_id: Option<String>,
}

/// A Secrets Store, a place in the account for [secrets several services
/// read](https://developers.cloudflare.com/secrets-store/).
///
/// ```
/// spelter::declare! {
///     pub Keys: spelter_cloudflare::secrets_store::Store = spelter_cloudflare::secrets_store::Store::new("Keys");
/// }
/// ```
#[spelter::resource("Cloudflare.SecretsStore.Store", attrs = StoreAttrs, provider = crate::Cloudflare)]
pub struct Store {
    /// Generated from the stack, stage and ID if omitted. Changing it
    /// replaces the store.
    #[prop(immutable)]
    pub name: Option<String>,
}

#[cfg(not(spelter_function))]
impl crate::remote::plain::Plain for Store {
    const KIND: &'static str = "secrets-stores";
    const PATH: &'static str = "secrets_store/stores";
    const ID: &'static str = "id";
    const LONGEST: usize = 64;
    const HOLDS: Option<&'static str> = Some("every secret in it");

    fn named(props: &StoreProps) -> Option<&str> {
        props.name.as_deref()
    }

    fn body(_: &StoreProps) -> serde_json::Value {
        serde_json::json!({})
    }
}

/// Never its value.
#[spelter::attrs]
pub struct SecretAttrs {
    pub store_id: String,
    /// Its name in the store.
    pub name: String,
}

/// A secret in a Secrets Store. Spelter checks that it exists and never
/// creates, changes or deletes it. Declare it with `cx.lookup`.
#[spelter::resource("Cloudflare.SecretsStore.Secret", attrs = SecretAttrs, provider = crate::Cloudflare)]
pub struct Secret {
    #[prop(required, immutable)]
    pub store_id: String,
    /// Its name in the store.
    #[prop(required, immutable)]
    pub name: String,
}

/// The capability to read the Secrets Store secret `S` at run time. The
/// binding names the store and the secret; Cloudflare gives the Worker the
/// value [when it asks](https://developers.cloudflare.com/secrets-store/integrations/workers/#call-get-on-the-binding-variable), with [`Read::get`].
pub struct Read<S> {
    store: ::worker::SecretStore,
    declared: PhantomData<fn() -> S>,
}

impl<S> Bindings<Worker> for Read<S>
where
    S: Declare<Resource = Secret> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<S>();
        let secret = cx.resolve::<S>();
        Ok(Grant::new("Cloudflare.SecretsStore.Value", name.clone())
            .may("read", &secret)
            .allow(Allow::binding(
                &name,
                "secrets_store_secret",
                [
                    ("store_id", Input::from(&secret.store_id).erase()),
                    ("secret_name", Input::from(&secret.name).erase()),
                ],
            )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        Ok(Read {
            store: env.secret_store(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?,
            declared: PhantomData,
        })
    }
}

impl<S> Read<S> {
    pub async fn get(&self) -> spelter::Result<spelter::Secret<String>> {
        let value = self
            .store
            .get()
            .await?
            .ok_or_else(|| spelter::Error::not_found("the secret has no value in its store"))?;
        Ok(spelter::Secret::new(value))
    }
}
