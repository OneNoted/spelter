use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::Response,
    routing::{get, post},
};
use reqwest::Client;
use spelter::{Bindings, Result};
use spelter_kubernetes::{Server, Service};

use crate::{listen, management::Management, redirect::Redirect, unavailable};

#[derive(Bindings)]
pub struct Gateway {
    redirects: Service<Redirect>,
    management: Service<Management>,
}

struct Routes {
    client: Client,
    services: Gateway,
}

impl Server for Gateway {
    const SERVICE: &'static str = "gateway";
    const PORT: u16 = 8080;
    const READINESS: Option<&'static str> = Some(crate::READY);

    async fn serve(self) -> Result<()> {
        let routes = Routes {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .no_proxy()
                .build()?,
            services: self,
        };
        let router = Router::new()
            .route(crate::READY, get(ready))
            .route("/links", post(forward))
            .route("/links/{slug}", get(forward))
            .route("/{slug}", get(forward))
            .layer(DefaultBodyLimit::max(8192))
            .with_state(Arc::new(routes));
        listen(Self::PORT, router).await
    }
}

async fn ready(State(routes): State<Arc<Routes>>) -> StatusCode {
    let check = |address: &str| {
        routes
            .client
            .get(format!("http://{address}{}", crate::READY))
            .timeout(Duration::from_millis(800))
            .send()
    };
    let (api, redirects) = tokio::join!(
        check(routes.services.management.address()),
        check(routes.services.redirects.address())
    );
    if [api, redirects]
        .iter()
        .all(|r| r.as_ref().is_ok_and(|r| r.status().is_success()))
    {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

async fn forward(
    State(routes): State<Arc<Routes>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    let manage = uri.path() == "/links" || uri.path().starts_with("/links/");
    let service = if manage {
        routes.services.management.address()
    } else {
        routes.services.redirects.address()
    };
    let mut request = routes
        .client
        .request(method, format!("http://{service}{}", uri.path()))
        .body(body);
    if manage {
        for key in [header::AUTHORIZATION, header::CONTENT_TYPE] {
            if let Some(value) = headers.get(&key) {
                request = request.header(key, value);
            }
        }
    }
    let upstream = request.send().await.map_err(unavailable)?;
    let mut response = Response::builder().status(upstream.status());
    for key in [header::CONTENT_TYPE, header::LOCATION] {
        if let Some(value) = upstream.headers().get(&key) {
            response = response.header(key, value);
        }
    }
    response
        .body(Body::from(upstream.bytes().await.map_err(unavailable)?))
        .map_err(unavailable)
}
