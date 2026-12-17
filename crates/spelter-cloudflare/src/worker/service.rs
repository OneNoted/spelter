//! A service binding: one Worker calling another declared in the stack.

use std::marker::PhantomData;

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
pub struct Service<W> {
    fetcher: ::worker::Fetcher,
    target: PhantomData<fn() -> W>,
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
            fetcher: env.service(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?,
            target: PhantomData,
        })
    }
}

impl<W> Service<W> {
    /// Send a request to the Worker and return its response.
    pub async fn fetch(&self, request: Request) -> Result<Response> {
        let response = self.fetcher.fetch_request(request.into_inner()).await?;
        Ok(Response::from(response.map(Body::stream)))
    }
}
