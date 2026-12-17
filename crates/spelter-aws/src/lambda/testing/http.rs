//! Serve an application through the local Lambda runtime.
use std::sync::Arc;

use super::LocalLambda;
use tokio::sync::watch::Receiver;

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};

pub(super) fn router(runtime: Receiver<Arc<LocalLambda>>) -> Router {
    Router::new()
        .fallback(forward)
        // Lambda's limit is on the whole event, and `LocalLambda` applies
        // it; the router's own default would refuse bodies over 2 MB.
        .layer(DefaultBodyLimit::disable())
        .with_state(runtime)
}

async fn forward(
    State(runtime): State<Receiver<Arc<LocalLambda>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    let path = uri.path_and_query().map_or("/", |p| p.as_str());
    // Every value of a repeated header, in order.
    let headers: Vec<_> = headers
        .iter()
        .filter_map(|(k, v)| Some((k.as_str(), v.to_str().ok()?)))
        .collect();
    let runtime = runtime.borrow().clone();
    let result = runtime
        .http_with_headers(method.as_str(), path, &headers, &body)
        .await
        .map_err(|error| {
            eprintln!("HTTP invocation failed: {error}");
            if error.kind() == spelter::ErrorKind::NotReady {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            }
        })?;
    let mut response = Response::builder().status(result.status);
    for (name, value) in result.headers {
        if !matches!(
            name.as_str(),
            "connection" | "content-length" | "transfer-encoding"
        ) {
            response = response.header(name, value);
        }
    }
    // Each cookie is a header of its own.
    for cookie in result.cookies {
        response = response.header("set-cookie", cookie);
    }
    response
        .body(Body::from(result.body))
        .map_err(|_| StatusCode::BAD_GATEWAY)
}
