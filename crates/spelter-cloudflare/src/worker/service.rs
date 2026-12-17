//! A service binding: one Worker calling another declared in the stack.

use std::marker::PhantomData;

#[cfg(all(feature = "testing", not(spelter_function)))]
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

use super::{Body, Env, Request, Response, Result, Worker};
use crate::binding::{Allow, binding_name_of};

/// The capability to call the Worker `W` over HTTP, and no other.
///
/// `W` is a Worker declared with `declare!`, and it must have an HTTP
/// handler. The call goes from Worker to Worker inside Cloudflare: `W`
/// needs no public address, and nothing else can reach it this way. The
/// binding is named after `W`, so `Service<Api>` is `API`.
///
/// ```no_run
/// use spelter::prelude::*;
/// use spelter_cloudflare::worker::{self, Request, Response, Service, Worker};
///
/// declare! {
///     pub Api: Worker<()> = Worker::new("Api").handler(api);
/// }
///
/// async fn api(_: &(), _: Request) -> worker::Result<Response> {
///     Ok(Response::ok("from the API"))
/// }
///
/// #[derive(Bindings)]
/// pub struct Gateway {
///     api: Service<Api>,
/// }
///
/// async fn gateway(deps: &Gateway, request: Request) -> worker::Result<Response> {
///     deps.api.fetch(request).await
/// }
/// ```
///
/// With the `testing` feature, [`Service::answering`] gives one that hands
/// each request to a function, such as the target's own handler with what
/// it is given, so a handler can be called in a native test.
pub struct Service<W> {
    target: Target,
    worker: PhantomData<fn() -> W>,
}

enum Target {
    Live(::worker::Fetcher),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(std::sync::Arc<dyn Fn(Request) -> LocalBoxFuture<'static, Result<Response>>>),
}

impl<W, B> Bindings<Worker> for Service<W>
where
    W: Declare<Resource = Worker<B>> + Default + 'static,
    B: Bindings<Worker>,
{
    /// The binding's name.
    type Wiring = String;

    /// The Worker the program settles `W` on must have an HTTP handler.
    /// That is checked on the settled Worker, through what it reports, so
    /// a scope that binds `W` to another Worker is checked too.
    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<W>();
        let target = cx.resolve::<W>();
        let binding = name.clone();
        let service = target.service.try_map(move |service: Option<String>| {
            service.ok_or_else(|| {
                spelter::Error::invalid(format!(
                    "the service binding {binding} calls a Worker that has no HTTP handler; give it one, or bind a Worker that has one"
                ))
            })
        });
        Ok(Grant::new("Cloudflare.Worker.Service", name.clone())
            .may("call", &target)
            .allow(Allow::binding(
                &name,
                "service",
                [("service", Input::from(service).erase())],
            )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        Ok(Service {
            target: Target::Live(env.service(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?),
            worker: PhantomData,
        })
    }
}

impl<W> Service<W> {
    /// A service that answers each request with `answer`, for a native
    /// test: `Service::answering(move |request| api(&deps, request))`
    /// calls the target Worker's own handler.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering<F, Fut>(answer: F) -> Self
    where
        F: Fn(Request) -> Fut + 'static,
        Fut: std::future::Future<Output = Result<Response>> + 'static,
    {
        Service {
            target: Target::Answering(std::sync::Arc::new(move |request| {
                Box::pin(answer(request))
            })),
            worker: PhantomData,
        }
    }

    /// Send a request to the Worker and return its response.
    pub async fn fetch(&self, request: Request) -> Result<Response> {
        match &self.target {
            Target::Live(fetcher) => {
                let response = fetcher.fetch_request(request.into_inner()).await?;
                Ok(Response::from(response.map(Body::stream)))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Target::Answering(answer) => answer(request).await,
        }
    }
}
