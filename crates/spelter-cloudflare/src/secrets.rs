//! Secrets Store: a secret kept in an account's store, which a Worker
//! reads at run time.
//!
//! Spelter does not create or hold the secret. The program looks it up,
//! and the Worker is bound to it by reference: neither the plan, the
//! upload nor state carries its value.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{secrets, worker::{self, Request, Response, Worker}};
//!
//! declare! {
//!     pub StripeKey: secrets::Secret = secrets::Secret::new("StripeKey", "0123456789abcdef0123456789abcdef", "stripe-key");
//!     pub Billing: Worker<Deps> = Worker::new("Billing").handler(charge);
//! }
//!
//! #[derive(Bindings)]
//! pub struct Deps {
//!     stripe: secrets::Value<StripeKey>,
//! }
//!
//! async fn charge(deps: &Deps, _: Request) -> worker::Result<Response> {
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
use crate::worker::{self, Env, Worker};

/// What a looked-up secret reports. Never its value.
#[spelter::attrs]
pub struct SecretAttrs {
    /// The store it is in.
    pub store_id: String,
    /// Its name in the store.
    pub name: String,
}

/// A secret in a Secrets Store, which Spelter reads the existence of and
/// never creates, changes or deletes. Declare it with `cx.lookup`.
#[spelter::resource("Cloudflare.SecretsStore.Secret", attrs = SecretAttrs, provider = crate::Cloudflare)]
pub struct Secret {
    /// The store's ID.
    #[prop(required, immutable)]
    pub store_id: String,
    /// The secret's name in the store.
    #[prop(required, immutable)]
    pub name: String,
}

/// The capability to read the secret `S` at run time. The binding names
/// the store and the secret; Cloudflare gives the Worker the value.
pub struct Value<S> {
    store: ::worker::SecretStore,
    declared: PhantomData<fn() -> S>,
}

impl<S> Bindings<Worker> for Value<S>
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
        Ok(Value {
            store: env.secret_store(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?,
            declared: PhantomData,
        })
    }
}

impl<S> Value<S> {
    /// The secret's value.
    pub async fn get(&self) -> worker::Result<spelter::Secret<String>> {
        let value = self
            .store
            .get()
            .await?
            .ok_or("the secret has no value in its store")?;
        Ok(spelter::Secret::new(value))
    }
}
