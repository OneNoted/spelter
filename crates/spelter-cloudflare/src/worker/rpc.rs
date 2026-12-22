use std::future::Future;
use std::marker::PhantomData;

use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

use super::{Env, Worker};
use crate::binding::{Allow, binding_name, binding_name_of};
use crate::calls::{Outcome, Rpc, Wire};
use crate::durable::On;

pub use spelter_cloudflare_macros::entrypoint;

/// A named entrypoint of a Worker: calls that another Worker makes with
/// types, through a [`Calls`] binding that reaches them and nothing else.
///
/// An entrypoint is a type of its own. [`entrypoint`] on its
/// `impl worker::Entrypoint` block makes each method marked `#[call]` a
/// method of the binding, in a trait named after the entrypoint:
/// `AccountsCalls` gives `deps.accounts.balance(name).await?`. A call is an
/// `async fn` that takes what the Worker is given, then its arguments, and
/// answers a `Result`. The Worker that answers the calls says so with
/// [`Draft::answers`](super::Draft::answers).
///
/// ```no_run
/// use spelter::prelude::*;
/// use spelter_cloudflare::worker::{self, Calls, On, Request, Response, Worker};
///
/// declare! {
///     pub Api: Worker<()> = Worker::new("Api").answers::<Accounts>();
///     pub Front: Worker<FrontDeps> = Worker::new("Front").handler(front);
/// }
///
/// pub struct Accounts;
///
/// #[worker::entrypoint]
/// impl worker::Entrypoint for Accounts {
///     const NAME: &'static str = "Accounts";
///     type Given = ();
///
///     #[call]
///     pub async fn balance(_: &(), account: String) -> Result<u64> {
///         Ok(account.len() as u64)
///     }
/// }
///
/// #[derive(Bindings)]
/// pub struct FrontDeps {
///     accounts: Calls<Accounts, On<Api>>,
/// }
///
/// async fn front(deps: &FrontDeps, request: Request) -> Result<Response> {
///     let balance = deps.accounts.balance(request.path().to_owned()).await?;
///     Ok(Response::ok(balance.to_string()))
/// }
/// ```
pub trait Entrypoint: 'static {
    /// The name the Worker exports the entrypoint by: a JavaScript
    /// identifier, unique in its Worker among its entrypoints, Durable
    /// Object classes and workflows.
    const NAME: &'static str;
    /// Its Worker's capabilities.
    type Given: Bindings<Worker>;

    #[doc(hidden)]
    const CALLS: &'static [&'static str] = &[];

    #[doc(hidden)]
    fn __call<'a>(
        _given: &'a Self::Given,
        _name: &'a str,
        _arguments: &'a str,
    ) -> impl Future<Output = Outcome> + 'a {
        async { Outcome::Unknown }
    }
}

pub(crate) fn subject(entrypoint: &str) -> String {
    format!("the Worker entrypoint {entrypoint}")
}

pub(crate) type Answer<B> = for<'a> fn(&'a B, &'a str, &'a str) -> LocalBoxFuture<'a, Outcome>;

fn answered<'a, E: Entrypoint>(
    given: &'a E::Given,
    name: &'a str,
    arguments: &'a str,
) -> LocalBoxFuture<'a, Outcome> {
    Box::pin(E::__call(given, name, arguments))
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Worker is given `{B}`, and the entrypoint `{Self}` takes something else",
    label = "answered here",
    note = "an entrypoint is given what its Worker is given: write `type Given = {B};` in its `impl worker::Entrypoint`, or answer it from the Worker that gives what it takes"
)]
pub trait AnsweredBy<B> {
    #[doc(hidden)]
    fn answer() -> Answer<B>;
}

#[diagnostic::do_not_recommend]
impl<E: Entrypoint> AnsweredBy<E::Given> for E {
    fn answer() -> Answer<E::Given> {
        answered::<E>
    }
}

#[cfg(not(spelter_function))]
pub(crate) fn invalid(
    entrypoints: &[String],
    classes: &[String],
    workflows: &[String],
) -> Option<String> {
    for (index, entrypoint) in entrypoints.iter().enumerate() {
        if let Some(refusal) = crate::durable::unexportable("Worker entrypoint", entrypoint) {
            return Some(refusal);
        }
        if entrypoints[..index].contains(entrypoint) {
            return Some(format!(
                "the Worker answers two entrypoints named {entrypoint}"
            ));
        }
        for (others, what) in [
            (classes, "a Durable Object class"),
            (workflows, "a workflow"),
        ] {
            if others.contains(entrypoint) {
                return Some(format!(
                    "the Worker exports {entrypoint} both as {what} and as a Worker entrypoint; rename one of them"
                ));
            }
        }
    }
    None
}

/// The capability to make the calls of the entrypoint `E` of the Worker
/// `W`, written `Calls<E, On<W>>`, and nothing else: neither `W`'s HTTP
/// handler nor its other entrypoints. The calls of `E` are its methods, in
/// the trait [`entrypoint`] makes. The binding is named after both, so
/// `Calls<Accounts, On<Api>>` is `API_ACCOUNTS`.
pub struct Calls<E, H> {
    wire: Wire,
    entrypoint: PhantomData<fn() -> (E, H)>,
}

impl<E, W, B> Bindings<Worker> for Calls<E, On<W>>
where
    E: Entrypoint,
    W: Declare<Resource = Worker<B>> + Default + 'static,
    B: Bindings<Worker>,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = format!("{}_{}", binding_name_of::<W>(), binding_name(E::NAME));
        if !E::CALLS.is_empty() {
            crate::calls::record(&name, || subject(E::NAME));
        }
        let target = cx.resolve::<W>();
        let words = ["entrypoints", "the Worker entrypoint", "answer"];
        super::exports(cx, &target, words, &name, E::NAME);
        let grant = Grant::new("Cloudflare.Worker.Calls", name.clone());
        let verb = format!("call the entrypoint {} of", E::NAME);
        Ok(grant.may(&verb, &target).allow(Allow::binding(
            &name,
            "service",
            [
                ("service", Input::from(&target.name).erase()),
                ("entrypoint", Input::from(E::NAME.to_owned()).erase()),
            ],
        )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let service = env.service(&name).map_err(|error| {
            spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
        })?;
        let build = env.var(crate::binding::BUILD_VAR).ok();
        Ok(Calls {
            wire: Wire::Live(service.into_rpc::<Rpc>(), build.map(|b| b.to_string())),
            entrypoint: PhantomData,
        })
    }
}

#[doc(hidden)]
pub mod __private {
    pub use crate::calls::{Outcome, answer, arguments};
    pub use spelter::Result;
    pub use std::future::Future;

    use serde::Serialize;
    use serde::de::DeserializeOwned;

    use super::{Calls, Entrypoint};

    pub fn call<'a, E: Entrypoint, H, A: Serialize, T: DeserializeOwned>(
        calls: &'a Calls<E, H>,
        name: &'static str,
        arguments: A,
    ) -> impl Future<Output = Result<T>> + use<'a, E, H, A, T> {
        crate::calls::send(&calls.wire, super::subject(E::NAME), name, arguments)
    }
}
