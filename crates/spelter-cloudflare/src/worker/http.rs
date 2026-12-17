//! The request a Worker's HTTP handler takes and the response it gives:
//! the `http` crate's types, with a body that a test can build from bytes.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::{HeaderValue, StatusCode, header};
use http_body::{Body as HttpBody, Frame, SizeHint};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::Error;

/// A request or response body: bytes held in memory, or the stream
/// Cloudflare delivered. Read it with [`Body::bytes`] or [`Body::text`].
#[derive(Default)]
pub struct Body(Inner);

#[derive(Default)]
enum Inner {
    #[default]
    Empty,
    Bytes(Bytes),
    Stream(::worker::Body),
}

impl Body {
    /// No body.
    pub fn empty() -> Self {
        Body(Inner::Empty)
    }

    /// The body Cloudflare streams in. Reading it waits for the data.
    pub(crate) fn stream(body: ::worker::Body) -> Self {
        Body(Inner::Stream(body))
    }

    /// The whole body. A streamed body is read to its end.
    pub async fn bytes(self) -> Result<Bytes, Error> {
        match self.0 {
            Inner::Empty => Ok(Bytes::new()),
            Inner::Bytes(bytes) => Ok(bytes),
            Inner::Stream(mut body) => {
                let mut collected = Vec::new();
                while let Some(frame) =
                    std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
                {
                    if let Ok(data) = frame?.into_data() {
                        collected.extend_from_slice(&data);
                    }
                }
                Ok(Bytes::from(collected))
            }
        }
    }

    /// The whole body as UTF-8 text.
    pub async fn text(self) -> Result<String, Error> {
        Ok(String::from_utf8(self.bytes().await?.to_vec())?)
    }

    /// The whole body as JSON of the type `T`.
    pub async fn json<T: DeserializeOwned>(self) -> Result<T, Error> {
        Ok(serde_json::from_slice(&self.bytes().await?)?)
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Inner::Empty => f.write_str("Body::empty()"),
            Inner::Bytes(bytes) => write!(f, "Body({} bytes)", bytes.len()),
            Inner::Stream(_) => f.write_str("Body(stream)"),
        }
    }
}

impl From<Bytes> for Body {
    fn from(bytes: Bytes) -> Self {
        Body(Inner::Bytes(bytes))
    }
}

impl From<Vec<u8>> for Body {
    fn from(bytes: Vec<u8>) -> Self {
        Body(Inner::Bytes(bytes.into()))
    }
}

impl From<String> for Body {
    fn from(text: String) -> Self {
        Body(Inner::Bytes(text.into()))
    }
}

impl From<&'static str> for Body {
    fn from(text: &'static str) -> Self {
        Body(Inner::Bytes(Bytes::from_static(text.as_bytes())))
    }
}

impl From<&'static [u8]> for Body {
    fn from(bytes: &'static [u8]) -> Self {
        Body(Inner::Bytes(Bytes::from_static(bytes)))
    }
}

impl HttpBody for Body {
    type Data = Bytes;
    type Error = ::worker::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        match &mut this.0 {
            Inner::Empty => Poll::Ready(None),
            Inner::Bytes(bytes) => {
                let bytes = std::mem::take(bytes);
                this.0 = Inner::Empty;
                Poll::Ready((!bytes.is_empty()).then(|| Ok(Frame::data(bytes))))
            }
            Inner::Stream(body) => Pin::new(body).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.0 {
            Inner::Empty => true,
            Inner::Bytes(bytes) => bytes.is_empty(),
            Inner::Stream(body) => body.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.0 {
            Inner::Empty => SizeHint::with_exact(0),
            Inner::Bytes(bytes) => SizeHint::with_exact(bytes.len() as u64),
            Inner::Stream(body) => body.size_hint(),
        }
    }
}

/// An HTTP request to a Worker: an [`http::Request`] whose body is a
/// [`Body`]. It dereferences to the `http` type for its method, URI and
/// headers, and a test builds one with [`Request::get`] and its siblings.
///
/// ```
/// use spelter_cloudflare::worker::{Method, Request};
///
/// let request = Request::put("/notes/shopping", "milk");
/// assert_eq!(request.method(), Method::PUT);
/// assert_eq!(request.path(), "/notes/shopping");
/// ```
#[derive(Debug)]
pub struct Request(http::Request<Body>);

impl Request {
    /// A request with this method and URI and no headers.
    pub fn new(method: http::Method, uri: &str, body: impl Into<Body>) -> Self {
        let mut request = http::Request::new(body.into());
        *request.method_mut() = method;
        *request.uri_mut() = uri.parse().unwrap_or_else(|_| http::Uri::from_static("/"));
        Request(request)
    }

    /// `GET uri`.
    pub fn get(uri: &str) -> Self {
        Self::new(http::Method::GET, uri, Body::empty())
    }

    /// `POST uri` with a body.
    pub fn post(uri: &str, body: impl Into<Body>) -> Self {
        Self::new(http::Method::POST, uri, body)
    }

    /// `PUT uri` with a body.
    pub fn put(uri: &str, body: impl Into<Body>) -> Self {
        Self::new(http::Method::PUT, uri, body)
    }

    /// `DELETE uri`.
    pub fn delete(uri: &str) -> Self {
        Self::new(http::Method::DELETE, uri, Body::empty())
    }

    /// The path of the URI, such as `/notes/shopping`.
    pub fn path(&self) -> &str {
        self.0.uri().path()
    }

    /// The body as text, read to its end.
    pub async fn text(self) -> Result<String, Error> {
        self.0.into_body().text().await
    }

    /// The body as bytes, read to its end.
    pub async fn bytes(self) -> Result<Bytes, Error> {
        self.0.into_body().bytes().await
    }

    /// The body as JSON of the type `T`.
    pub async fn json<T: DeserializeOwned>(self) -> Result<T, Error> {
        self.0.into_body().json().await
    }

    /// The `http` request.
    pub fn into_inner(self) -> http::Request<Body> {
        self.0
    }
}

impl From<http::Request<Body>> for Request {
    fn from(request: http::Request<Body>) -> Self {
        Request(request)
    }
}

impl Deref for Request {
    type Target = http::Request<Body>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Request {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// An HTTP response from a Worker: an [`http::Response`] whose body is a
/// [`Body`], with the constructors a handler usually needs.
///
/// ```
/// use spelter_cloudflare::worker::{Response, StatusCode};
///
/// let missing = Response::error("there is no such note", 404);
/// assert_eq!(missing.status(), StatusCode::NOT_FOUND);
/// ```
#[derive(Debug)]
pub struct Response(http::Response<Body>);

impl Response {
    /// A response with this status and body.
    pub fn new(status: StatusCode, body: impl Into<Body>) -> Self {
        let mut response = http::Response::new(body.into());
        *response.status_mut() = status;
        Response(response)
    }

    /// `200 OK` with this text.
    pub fn ok(text: impl Into<String>) -> Self {
        Self::text(StatusCode::OK, text)
    }

    /// A status other than 2xx, with a text explaining it. A status that
    /// is not a valid HTTP status becomes 500.
    pub fn error(text: impl Into<String>, status: u16) -> Self {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self::text(status, text)
    }

    /// Text with this status, as `text/plain; charset=utf-8`.
    pub fn text(status: StatusCode, text: impl Into<String>) -> Self {
        let mut response = Self::new(status, text.into());
        response.0.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        response
    }

    /// JSON with status 200, as `application/json`.
    pub fn json(value: &impl Serialize) -> Result<Self, Error> {
        let mut response = Self::new(StatusCode::OK, serde_json::to_vec(value)?);
        response.0.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        Ok(response)
    }

    /// The body as text, read to its end. For tests and for a response
    /// from another Worker.
    pub async fn text_body(self) -> Result<String, Error> {
        self.0.into_body().text().await
    }

    /// The `http` response.
    pub fn into_inner(self) -> http::Response<Body> {
        self.0
    }
}

impl From<http::Response<Body>> for Response {
    fn from(response: http::Response<Body>) -> Self {
        Response(response)
    }
}

impl From<String> for Response {
    fn from(text: String) -> Self {
        Response::ok(text)
    }
}

impl From<&'static str> for Response {
    fn from(text: &'static str) -> Self {
        Response::ok(text)
    }
}

impl Deref for Response {
    type Target = http::Response<Body>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Response {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn a_request_built_natively_reads_like_one_from_cloudflare() {
        let request = Request::put("https://example.org/notes/a?x=1", "milk");
        assert_eq!(request.path(), "/notes/a");
        assert_eq!(block_on(request.text()).unwrap(), "milk");
        assert_eq!(block_on(Request::get("/").bytes()).unwrap(), Bytes::new());
        let response = Response::error("gone", 410);
        assert_eq!(response.status(), StatusCode::GONE);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(block_on(response.text_body()).unwrap(), "gone");
        assert_eq!(
            Response::error("x", 1000).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
