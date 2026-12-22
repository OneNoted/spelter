//! Secrets Store: secrets the account keeps for several services, which a
//! Worker [reads at run time](https://developers.cloudflare.com/secrets-store/integrations/workers/#3-access-the-secret-on-the-env-object).
//! A Worker is bound to a secret by reference, so neither the plan, the
//! upload nor state carries its value.
//!
//! An account has one store, which every stack and stage shares: a program
//! looks it up by name. A program puts its own secrets in it as
//! [`ManagedSecret`]s, named per stage unless named by hand, and reads one
//! that someone else keeps as a [`Secret`] it looks up.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{secrets_store, worker::{Request, Response, Worker}};
//!
//! spelter::secret! {
//!     /// The Stripe API key.
//!     pub StripeToken = "STRIPE_KEY";
//! }
//!
//! declare! {
//!     pub Keys: secrets_store::Store = secrets_store::Store::new("Keys").name("default_secrets_store");
//!     pub StripeKey: secrets_store::ManagedSecret = |cx: &Scope| {
//!         secrets_store::ManagedSecret::new("StripeKey", cx.resolve::<Keys>().id.clone(), StripeToken)
//!     };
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
//!     cx.lookup(Keys);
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

/// The account's Secrets Store. Cloudflare keeps one per account, so most
/// programs look it up by its name with `cx.lookup`; one stack may declare
/// and own it. Declaring one while the account has another is refused,
/// naming the one it has. Replacing it deletes the old store first.
///
/// ```
/// spelter::declare! {
///     pub Keys: spelter_cloudflare::secrets_store::Store = spelter_cloudflare::secrets_store::Store::new("Keys").name("default_secrets_store");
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
    const INSIDE: Option<(&'static str, &'static str, &'static str)> =
        Some(("secrets", "Secrets Store secret", "secrets-store-secrets"));
    const MISSING: Option<(u16, u64)> = Some((404, 1001));
    const ONE_PER_ACCOUNT: bool = true;
}

/// Which Cloudflare services may [read a secret](https://developers.cloudflare.com/secrets-store/manage-secrets/how-to/).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretScope {
    Workers,
    AiGateway,
    Dex,
    Access,
    Containers,
    Websearch,
    Agents,
}

/// Never its value.
#[spelter::attrs]
pub struct ManagedSecretAttrs {
    /// Cloudflare's ID for it.
    pub id: String,
    /// Its name in the store.
    pub name: String,
    pub store_id: String,
    pub scopes: Option<Vec<SecretScope>>,
    pub comment: Option<String>,
    /// `None` in local development.
    pub account_id: Option<String>,
}

/// A secret the program keeps in a Secrets Store. Its value comes from a
/// secret the program declares and is never in a plan or in state;
/// changing it updates the secret in place.
#[spelter::resource("Cloudflare.SecretsStore.ManagedSecret", attrs = ManagedSecretAttrs, provider = crate::Cloudflare)]
pub struct ManagedSecret {
    /// The store's ID, such as a looked-up [`Store`]'s. Changing it
    /// replaces the secret.
    #[prop(required, immutable)]
    pub store_id: String,
    #[prop(required)]
    pub value: spelter::Secret<String>,
    /// Generated from the stack, stage and ID if omitted, so each stage has
    /// its own in the store they share. Unique in its store. Changing it
    /// replaces the secret.
    #[prop(immutable)]
    pub name: Option<String>,
    /// `[Workers]` if omitted. Their order does not matter.
    pub scopes: Option<Vec<SecretScope>>,
    /// Cleared if omitted.
    pub comment: Option<String>,
}

#[cfg(not(spelter_function))]
impl crate::remote::plain::Plain for ManagedSecret {
    const KIND: &'static str = "secrets-store-secrets";
    const PATH: &'static str = "secrets_store/stores/{store_id}/secrets";
    const ID: &'static str = "id";
    const LONGEST: usize = 128;
    const UPDATE: crate::remote::plain::Update = crate::remote::plain::Update::Patch;
    const MANY: bool = true;
    const READY: Option<(&'static str, &'static str)> = Some(("status", "active"));
    const WRITE_ONLY: &'static [&'static str] = &["value"];
    const SETS: &'static [&'static str] = &["scopes"];
    const PARENT_GONE: Option<(u16, u64)> = Some((404, 1001));
    const LOOSE: &'static [&'static str] = &["comment"];

    fn absent() -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::from_iter([
            ("scopes".to_owned(), serde_json::json!(["workers"])),
            ("comment".to_owned(), "".into()),
        ])
    }

    fn kept_locally(request: &spelter::Apply<'_, Self>, attrs: &ManagedSecretAttrs) -> Result<()> {
        let value = request.secrets.value.expose();
        crate::local::keep_secret(&attrs.store_id, &attrs.name, value)
    }

    fn forgotten_locally(attrs: &ManagedSecretAttrs) -> Result<()> {
        crate::local::forget_secret(&attrs.store_id, &attrs.name)
    }

    fn secret_body(secrets: &ManagedSecretSecrets) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::from_iter([("value".to_owned(), secrets.value.expose().clone().into())])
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

/// A Secrets Store secret a Worker can read: one looked up or one the
/// program manages.
pub trait Held: Resource {
    #[doc(hidden)]
    fn held(outputs: &<Self::Attrs as spelter::Attrs>::Outputs) -> [&Output<String>; 2];
}

impl Held for Secret {
    fn held(outputs: &SecretAttrsOutputs) -> [&Output<String>; 2] {
        [&outputs.store_id, &outputs.name]
    }
}

impl Held for ManagedSecret {
    fn held(outputs: &ManagedSecretAttrsOutputs) -> [&Output<String>; 2] {
        [&outputs.store_id, &outputs.name]
    }
}

impl<S> Bindings<Worker> for Read<S>
where
    S: Declare<Resource: Held> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<S>();
        let secret = cx.resolve::<S>();
        let [store, held] = S::Resource::held(&secret);
        Ok(Grant::new("Cloudflare.SecretsStore.Value", name.clone())
            .may("read", &secret)
            .allow(Allow::binding(
                &name,
                "secrets_store_secret",
                [
                    ("store_id", Input::from(store).erase()),
                    ("secret_name", Input::from(held).erase()),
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
