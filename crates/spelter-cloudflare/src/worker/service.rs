use std::marker::PhantomData;

#[cfg(all(feature = "testing", not(spelter_function)))]
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};

use super::{Body, Env, Request, Response, Worker};
use crate::binding::{Allow, binding_name_of};

/// The capability to call the Worker `W` over HTTP, and no other.
///
/// `W` is a Worker declared with `declare!`, and it must have an HTTP
/// handler. The call goes [from Worker to Worker inside Cloudflare](https://developers.cloudflare.com/workers/runtime-apis/bindings/service-bindings/#about-service-bindings): `W`
/// needs no public address, and nothing else can reach it this way. The
/// binding is named after `W`, so `Service<Api>` is `API`.
///
/// ```no_run
/// use spelter::prelude::*;
/// use spelter_cloudflare::worker::{Request, Response, Service, Worker};
///
/// declare! {
///     pub Api: Worker<()> = Worker::new("Api").handler(api);
///     pub Gateway: Worker<GatewayDeps> = Worker::new("Gateway").handler(gateway);
/// }
///
/// async fn api(_deps: &(), _: Request) -> Result<Response> {
///     Ok(Response::ok("from the API"))
/// }
///
/// #[derive(Bindings)]
/// pub struct GatewayDeps {
///     api: Service<Api>,
/// }
///
/// async fn gateway(deps: &GatewayDeps, request: Request) -> Result<Response> {
///     deps.api.fetch(request).await
/// }
/// ```
///
/// A service binding has no origin of its own, so a request may name a
/// path alone: `Request::get("/count")` reaches the Worker as
/// `https://service.invalid/count`, the [`SERVICE_ORIGIN`] of every such request.
/// A request with a full URL keeps it.
///
/// With the `testing` feature, [`Service::answering`] gives one that hands
/// each request to a function, such as the target's own handler with what
/// it is given, so a handler can be called in a native test. It sees the
/// same URL the Worker would, and the caller sees what a deployed caller
/// does: an error of the function is a `500` with the body `INTERNAL
/// SERVER ERROR`, as [workers-rs answers by default](https://github.com/cloudflare/workers-rs/blob/fcc2fae203cf6d3f9f1e074713772cfafc9793e5/worker-macros/src/event.rs#L109-L113).
pub struct Service<W> {
    target: Target,
    worker: PhantomData<fn() -> W>,
}

/// The origin a request through a service binding gets when it names only
/// a path. A [service binding](https://developers.cloudflare.com/workers/runtime-apis/bindings/service-bindings/http/) needs a full URL, but the binding selects
/// the Worker. The [reserved `.invalid` domain](https://www.rfc-editor.org/rfc/rfc6761.html#section-6.4) cannot name a real host.
pub const SERVICE_ORIGIN: &str = "https://service.invalid";

fn absolute(mut request: Request) -> Request {
    if request.uri().scheme().is_none() {
        let path = request
            .uri()
            .path_and_query()
            .map_or("/", |path| path.as_str());
        if let Ok(uri) = format!("{SERVICE_ORIGIN}{path}").parse() {
            *request.uri_mut() = uri;
        }
    }
    request
}

// A redirect the fetch followed would send what the binding adds to the host it names.
// https://developers.cloudflare.com/workers/runtime-apis/request/
pub(crate) async fn unredirected(
    fetcher: &::worker::Fetcher,
    request: Request,
) -> spelter::Result<Response> {
    let init = ::worker::worker_sys::web_sys::RequestInit::new();
    with(fetcher, request, init).await
}

// Cloudflare may answer a fetch from its cache, so a read could miss the last write.
// https://developers.cloudflare.com/workers/examples/cache-using-fetch/
// The runtime adds a Cache-Control to a request that must not be cached, and S3 keeps that of a PUT.
// https://docs.aws.amazon.com/AmazonS3/latest/API/API_PutObject.html
pub(crate) async fn uncached(
    fetcher: &::worker::Fetcher,
    request: Request,
) -> spelter::Result<Response> {
    use ::worker::worker_sys::web_sys;
    let init = web_sys::RequestInit::new();
    if request.method() == http::Method::GET {
        init.set_cache(web_sys::RequestCache::NoStore);
    }
    with(fetcher, request, init).await
}

async fn with(
    fetcher: &::worker::Fetcher,
    request: Request,
    init: ::worker::worker_sys::web_sys::RequestInit,
) -> spelter::Result<Response> {
    use ::worker::worker_sys::web_sys;
    let request = ::worker::request_to_wasm(request.into_inner())?;
    init.set_redirect(web_sys::RequestRedirect::Manual);
    let request = crate::js(web_sys::Request::new_with_request_and_init(&request, &init))?;
    let response = fetcher
        .fetch_request(::worker::Request::from(request))
        .await
        .map_err(crate::refusal::worker)?;
    Ok(Response::from(response.map(Body::stream)))
}

pub(crate) enum Target {
    Live(::worker::Fetcher),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(
        std::sync::Arc<dyn Fn(Request) -> LocalBoxFuture<'static, spelter::Result<Response>>>,
    ),
}

impl<W, B> Bindings<Worker> for Service<W>
where
    W: Declare<Resource = Worker<B>> + Default + 'static,
    B: Bindings<Worker>,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<W>();
        let target = cx.resolve::<W>();
        let binding = name.clone();
        cx.require(&target, "events", move |id, events| {
            let serves = events
                .and_then(|events| events.as_array())
                .is_some_and(|events| events.iter().any(|event| event == "fetch"));
            (!serves).then(|| {
                format!(
                    "the service binding {binding} calls the Worker {id}, which has no HTTP handler; give it one, or bind a Worker that has one"
                )
            })
        });
        Ok(Grant::new("Cloudflare.Worker.Service", name.clone())
            .may("call", &target)
            .allow(Allow::binding(
                &name,
                "service",
                [("service", Input::from(&target.name).erase())],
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
    /// calls the target Worker's own handler. An error `answer` returns
    /// reaches the caller as a `500`, as in [workers-rs](https://github.com/cloudflare/workers-rs/blob/fcc2fae203cf6d3f9f1e074713772cfafc9793e5/worker-macros/src/event.rs#L109-L113).
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering<F, Fut>(answer: F) -> Self
    where
        F: Fn(Request) -> Fut + 'static,
        Fut: std::future::Future<Output = spelter::Result<Response>> + 'static,
    {
        // workers-rs hides the handler error behind a generic 500 with no content type.
        // https://github.com/cloudflare/workers-rs/blob/fcc2fae203cf6d3f9f1e074713772cfafc9793e5/worker-macros/src/event.rs#L109-L113
        // https://github.com/cloudflare/workers-rs/blob/fcc2fae203cf6d3f9f1e074713772cfafc9793e5/worker/src/response.rs#L119-L129
        Service {
            target: Target::Answering(std::sync::Arc::new(move |request| {
                let answered = answer(request);
                Box::pin(async move {
                    Ok(answered.await.unwrap_or_else(|_| {
                        Response::new(
                            http::StatusCode::INTERNAL_SERVER_ERROR,
                            "INTERNAL SERVER ERROR",
                        )
                    }))
                })
            })),
            worker: PhantomData,
        }
    }

    /// A request naming only a path goes to that path at [`SERVICE_ORIGIN`].
    pub async fn fetch(&self, request: Request) -> spelter::Result<Response> {
        self.target.fetch(request).await
    }
}

impl Target {
    pub(crate) async fn fetch(&self, request: Request) -> spelter::Result<Response> {
        let request = absolute(request);
        match self {
            Target::Live(fetcher) => {
                let response = fetcher
                    .fetch_request(request.into_inner())
                    .await
                    .map_err(crate::refusal::worker)?;
                Ok(Response::from(response.map(Body::stream)))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Target::Answering(answer) => {
                use http_body::Body as _;
                let head = request.method() == http::Method::HEAD;
                if (head || request.method() == http::Method::GET)
                    && !request.body().is_end_stream()
                {
                    return Err(spelter::Error::msg(
                        "Request with a GET or HEAD method cannot have a body.",
                    ));
                }
                let mut response = answer(request).await?;
                if head {
                    *response.body_mut() = Body::empty();
                }
                Ok(response)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_alone_is_resolved_against_the_placeholder_origin() {
        let uri = |request: Request| absolute(request).uri().to_string();
        assert_eq!(
            uri(Request::get("/count?n=2")),
            "https://service.invalid/count?n=2"
        );
        assert_eq!(uri(Request::get("")), "https://service.invalid/");
        assert_eq!(
            uri(Request::get("https://api.example.com/x")),
            "https://api.example.com/x"
        );
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn an_answering_service_sees_the_url_a_worker_would() {
        let service = Service::<()>::answering(|request: Request| async move {
            Ok(Response::ok(request.uri().to_string()))
        });
        let response = service.fetch(Request::get("/count")).await.unwrap();
        assert_eq!(
            response.text_body().await.unwrap(),
            "https://service.invalid/count"
        );
    }
}
