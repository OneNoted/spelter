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

pub(crate) fn answer<E: Entrypoint>() -> Answer<E::Given> {
    answered::<E>
}

#[cfg(not(spelter_function))]
pub(crate) fn invalid(
    entrypoints: &[String],
    classes: &[String],
    workflows: &[String],
) -> Option<String> {
    let exports = [
        (entrypoints, "Worker entrypoint"),
        (classes, "Durable Object class"),
        (workflows, "workflow"),
    ];
    let bound = exports.iter().find_map(|(names, kind)| {
        let taken = names.iter().any(|name| name == "entrypoint");
        (taken && !entrypoints.is_empty()).then(|| format!(
            "the {kind} entrypoint needs another name, since JavaScript or the Worker's module already uses entrypoint"
        ))
    });
    if bound.is_some() {
        return bound;
    }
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

impl<E: Entrypoint, H> Calls<E, H> {
    /// Calls answered by the entrypoint's own code, given `given`, for a
    /// native test. Each call and its answer go through the same encoding as
    /// on Cloudflare, so an error reaches the caller with its kind and
    /// message.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering(given: E::Given) -> Self {
        let given = std::rc::Rc::new(given);
        let answer: crate::calls::Answer = std::sync::Arc::new(move |name, arguments| {
            let given = given.clone();
            Box::pin(async move {
                let outcome = E::__call(&given, name, &arguments).await;
                let subject = subject(E::NAME);
                Ok(crate::calls::reply(&subject, name, (None, None), outcome))
            })
        });
        Calls {
            wire: Wire::Answering(answer),
            entrypoint: PhantomData,
        }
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
        shape: &'static str,
        arguments: A,
    ) -> impl Future<Output = Result<T>> + use<'a, E, H, A, T> {
        crate::calls::send(
            &calls.wire,
            super::subject(E::NAME),
            (name, shape),
            arguments,
        )
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;

    pub struct Ledger;

    #[crate::worker::entrypoint]
    impl Entrypoint for Ledger {
        const NAME: &'static str = "Ledger";
        type Given = ();

        #[call]
        async fn balance(_: &(), account: String) -> spelter::Result<u64> {
            match account.as_str() {
                "gone" => Err(spelter::Error::not_found("there is no account gone")),
                _ => Ok(account.len() as u64),
            }
        }

        #[call]
        async fn echo(_: &(), value: Option<f64>) -> spelter::Result<Option<f64>> {
            Ok(value)
        }

        #[call]
        async fn big(_: &(), n: u128) -> spelter::Result<u128> {
            Ok(n)
        }

        #[call]
        async fn float(_: &(), value: f64) -> spelter::Result<f64> {
            Ok(value)
        }

        #[call]
        async fn nested(
            _: &(),
            value: Option<Option<u64>>,
        ) -> spelter::Result<Option<Option<u64>>> {
            Ok(value.map(|_| None))
        }
    }

    #[tokio::test]
    async fn answering_calls_run_the_entrypoints_own_code_through_the_same_encoding() {
        let ledger = Calls::<Ledger, On<()>>::answering(());
        assert_eq!(ledger.balance("ada".to_owned()).await.unwrap(), 3);
        assert_eq!(ledger.big(u128::MAX).await.unwrap(), u128::MAX);
        let gone = ledger.balance("gone".to_owned()).await.unwrap_err();
        assert_eq!(gone.kind(), spelter::ErrorKind::NotFound);
        assert_eq!(gone.to_string(), "there is no account gone");
        let sent = ledger.echo(Some(f64::NAN)).await.unwrap_err();
        assert_eq!(sent.kind(), spelter::ErrorKind::Invalid);
        assert_eq!(
            sent.to_string(),
            "the call echo of the Worker entrypoint Ledger cannot send its arguments: they hold a number that is not finite, which JSON cannot carry"
        );
        assert_eq!(ledger.echo(None).await.unwrap(), None);
        let shout: spelter::Result<()> =
            __private::call(&ledger, "shout", "shout() -> ()", ()).await;
        let shout = shout.unwrap_err();
        assert_eq!(shout.kind(), spelter::ErrorKind::Other);
        assert_eq!(
            shout.to_string(),
            "the Worker entrypoint Ledger answers no call shout, though the caller runs the same build, so this is a defect and not a rollout"
        );
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..200 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let sent = (seed >> 11) as f64 / (1u64 << 53) as f64;
            assert_eq!(ledger.float(sent).await.unwrap(), sent);
        }
        assert_eq!(
            ledger.float(0.985_690_694_632_869_5).await.unwrap(),
            0.985_690_694_632_869_5
        );
        assert_eq!(ledger.nested(None).await.unwrap(), None);
        let sent = ledger.nested(Some(None)).await.unwrap_err();
        assert_eq!(sent.kind(), spelter::ErrorKind::Invalid);
        assert_eq!(
            sent.to_string(),
            "the call nested of the Worker entrypoint Ledger cannot send its arguments: they hold Some of a value JSON writes as null, such as Some(None), which reads back as None"
        );
        let answered = ledger.nested(Some(Some(2))).await.unwrap_err();
        assert_eq!(
            answered.to_string(),
            "the call nested of the Worker entrypoint Ledger cannot send its answer: it holds Some of a value JSON writes as null, such as Some(None), which reads back as None"
        );
        let balance = "balance(account: String) -> u64";
        let unread: spelter::Result<u64> = __private::call(&ledger, "balance", balance, (3,)).await;
        let unread = unread.unwrap_err().to_string();
        let said = "the Worker entrypoint Ledger cannot read the arguments of the call balance (";
        assert!(unread.starts_with(said), "{unread}");
        let renamed = "balance(name: String) -> u64";
        let changed: spelter::Result<u64> =
            __private::call(&ledger, "balance", renamed, ("ada",)).await;
        assert_eq!(
            changed.unwrap_err().to_string(),
            "the Worker entrypoint Ledger takes the call balance as `balance(account: String) -> u64`, and the caller sends it as `balance(name: String) -> u64`, though the caller runs the same build, so this is a defect and not a rollout"
        );
    }
}
