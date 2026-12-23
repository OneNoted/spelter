use std::fmt;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::{HeaderValue, StatusCode, header};
use http_body::{Body as HttpBody, Frame, SizeHint};
use serde::Serialize;
use serde::de::DeserializeOwned;
use spelter::futures::stream::BoxStream;
use spelter::futures::{StreamExt, TryStreamExt, stream};

/// Bytes in memory, or a stream. Read it with [`Body::bytes`], [`Body::text`]
/// or, piece by piece, [`Body::chunks`].
#[derive(Default)]
pub struct Body(Inner);

#[derive(Default)]
enum Inner {
    #[default]
    Empty,
    Bytes(Bytes),
    Stream(::worker::Body),
    Made(BoxStream<'static, spelter::Result<Bytes>>),
}

impl Body {
    pub fn empty() -> Self {
        Body(Inner::Empty)
    }

    pub(crate) fn stream(body: ::worker::Body) -> Self {
        Body(Inner::Stream(body))
    }

    /// Sends each piece as `stream` gives it. An error breaks the response off.
    /// For text, use [`Response::streaming`], which says that it is text.
    pub fn from_stream<T: Into<Bytes> + 'static>(
        stream: impl stream::Stream<Item = spelter::Result<T>> + Send + 'static,
    ) -> Self {
        Body(Inner::Made(stream.map_ok(Into::into).boxed()))
    }

    /// The bytes as they arrive.
    pub fn chunks(self) -> BoxStream<'static, spelter::Result<Bytes>> {
        match self.0 {
            Inner::Empty => stream::empty().boxed(),
            Inner::Bytes(bytes) => stream::iter([Ok(bytes)]).boxed(),
            Inner::Made(stream) => stream,
            Inner::Stream(body) => body.map_err(spelter::Error::from).boxed(),
        }
    }

    /// The stream Cloudflare delivered, or the bytes in memory.
    pub(crate) fn into_stream(self) -> Result<Option<::worker::web_sys::ReadableStream>, Bytes> {
        match self.0 {
            Inner::Empty => Ok(None),
            Inner::Bytes(bytes) => Err(bytes),
            Inner::Stream(body) => Ok(body.into_inner()),
            Inner::Made(stream) => {
                let stream = stream.map_err(|error| error.to_string());
                Ok(::worker::Body::from_stream(stream)
                    .ok()
                    .and_then(::worker::Body::into_inner))
            }
        }
    }

    /// A streamed body is read to its end.
    pub async fn bytes(self) -> spelter::Result<Bytes> {
        match self.0 {
            Inner::Empty => Ok(Bytes::new()),
            Inner::Bytes(bytes) => Ok(bytes),
            Inner::Stream(mut body) => {
                let mut collected = Vec::new();
                while let Some(data) = body.next().await {
                    collected.extend_from_slice(&data?);
                }
                Ok(Bytes::from(collected))
            }
            Inner::Made(mut stream) => {
                let mut collected = Vec::new();
                while let Some(data) = stream.next().await {
                    collected.extend_from_slice(&data?);
                }
                Ok(Bytes::from(collected))
            }
        }
    }

    /// As UTF-8 text.
    pub async fn text(self) -> spelter::Result<String> {
        Ok(String::from_utf8(self.bytes().await?.to_vec())?)
    }

    /// As JSON of type `T`.
    pub async fn json<T: DeserializeOwned>(self) -> spelter::Result<T> {
        Ok(serde_json::from_slice(&self.bytes().await?)?)
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Inner::Empty => f.write_str("Body::empty()"),
            Inner::Bytes(bytes) => write!(f, "Body({} bytes)", bytes.len()),
            Inner::Stream(_) | Inner::Made(_) => f.write_str("Body(stream)"),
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
            Inner::Made(stream) => stream.as_mut().poll_next(cx).map(|data| {
                data.map(|data| match data {
                    Ok(data) => Ok(Frame::data(data)),
                    Err(error) => Err(::worker::Error::RustError(error.to_string())),
                })
            }),
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.0 {
            Inner::Empty => true,
            Inner::Bytes(bytes) => bytes.is_empty(),
            Inner::Stream(body) => body.is_end_stream(),
            Inner::Made(_) => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.0 {
            Inner::Empty => SizeHint::with_exact(0),
            Inner::Bytes(bytes) => SizeHint::with_exact(bytes.len() as u64),
            Inner::Stream(body) => HttpBody::size_hint(body),
            Inner::Made(_) => SizeHint::default(),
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
    /// No headers.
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

    /// `GET uri` from a client that [asks for a WebSocket](Request::wants_websocket).
    pub fn websocket(uri: &str) -> Self {
        let mut request = Self::get(uri);
        let headers = request.0.headers_mut();
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        request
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

    /// Such as `/notes/shopping`.
    pub fn path(&self) -> &str {
        self.0.uri().path()
    }

    /// The client asks to open a WebSocket, which
    /// [`State::accept`](crate::durable::State::accept) does. Cloudflare
    /// refuses to answer any other request with one.
    pub fn wants_websocket(&self) -> bool {
        let upgrade = self.0.headers().get(header::UPGRADE);
        upgrade.is_some_and(|to| to.as_bytes().eq_ignore_ascii_case(b"websocket"))
    }

    /// Read to its end.
    pub async fn text(self) -> spelter::Result<String> {
        self.0.into_body().text().await
    }

    /// Read to its end.
    pub async fn bytes(self) -> spelter::Result<Bytes> {
        self.0.into_body().bytes().await
    }

    /// As JSON of type `T`.
    pub async fn json<T: DeserializeOwned>(self) -> spelter::Result<T> {
        self.0.into_body().json().await
    }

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
    pub fn new(status: StatusCode, body: impl Into<Body>) -> Self {
        let mut response = http::Response::new(body.into());
        *response.status_mut() = status;
        Response(response)
    }

    /// The client's end of the WebSocket that this response opens, in a native test
    /// with [`Objects::running`](crate::durable::Objects::running). An error when it
    /// opens none.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn client(mut self) -> spelter::Result<crate::durable::Client> {
        type Opened = std::sync::Arc<::worker::send::SendWrapper<crate::durable::Opened>>;
        match self.0.extensions_mut().remove::<Opened>() {
            Some(opened) => Ok(crate::durable::Client::new(opened.0.clone())),
            None => Err(spelter::Error::invalid(format!(
                "the response {} opens no WebSocket",
                self.0.status()
            ))),
        }
    }

    /// `200 OK` with this text.
    pub fn ok(text: impl Into<String>) -> Self {
        Self::text(StatusCode::OK, text)
    }

    /// `200 OK` with this text, sent on while `stream` still makes it, such as
    /// the answer of a model. As `text/plain; charset=utf-8`, so that no browser
    /// runs what is in it.
    pub fn streaming<T: Into<String> + 'static>(
        stream: impl stream::Stream<Item = spelter::Result<T>> + Send + 'static,
    ) -> Self {
        let mut response = Self::ok("");
        *response.0.body_mut() = Body::from_stream(stream.map_ok(Into::into));
        response
    }

    /// A non-2xx status with an explanation. An invalid status becomes 500.
    pub fn error(text: impl Into<String>, status: u16) -> Self {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self::text(status, text)
    }

    /// As `text/plain; charset=utf-8`.
    pub fn text(status: StatusCode, text: impl Into<String>) -> Self {
        let mut response = Self::new(status, text.into());
        response.0.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        response
    }

    /// Status 200, as `application/json`.
    pub fn json(value: &impl Serialize) -> spelter::Result<Self> {
        let mut response = Self::new(StatusCode::OK, serde_json::to_vec(value)?);
        response.0.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        Ok(response)
    }

    /// Read to its end, for tests and responses from another Worker.
    pub async fn text_body(self) -> spelter::Result<String> {
        self.0.into_body().text().await
    }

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
    fn a_body_made_from_a_stream_gives_each_piece_and_then_its_error() {
        let pieces = |end: Option<spelter::Error>| {
            let texts = ["a", "b"].map(|text| Ok(text.to_owned()));
            Body::from_stream(stream::iter(texts.into_iter().chain(end.map(Err))))
        };
        assert_eq!(block_on(pieces(None).text()).unwrap(), "ab");
        let lost = || Some(spelter::Error::not_ready("lost"));
        let error = block_on(pieces(lost()).bytes()).unwrap_err();
        assert_eq!(error.kind(), spelter::ErrorKind::NotReady);
        let mut chunks = pieces(lost()).chunks();
        assert_eq!(block_on(chunks.next()).unwrap().unwrap(), "a");
        let frames = block_on(async {
            let mut body = pieces(lost());
            let mut frames = Vec::new();
            let next = |body: &mut Body, cx: &mut Context<'_>| Pin::new(body).poll_frame(cx);
            while let Some(frame) = std::future::poll_fn(|cx| next(&mut body, cx)).await {
                frames.push(frame.is_ok());
            }
            frames
        });
        assert_eq!(frames, [true, true, false]);
        let response = Response::streaming(stream::iter([Ok("<b>")]));
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(block_on(response.text_body()).unwrap(), "<b>");
        let chunks = Body::from("milk").chunks().try_collect::<Vec<_>>();
        assert_eq!(block_on(chunks).unwrap(), ["milk"]);
        let chunks = Body::empty().chunks().try_collect::<Vec<_>>();
        assert_eq!(block_on(chunks).unwrap(), Vec::<Bytes>::new());
    }

    #[test]
    fn a_request_built_natively_reads_like_one_from_cloudflare() {
        let request = Request::put("https://example.org/notes/a?x=1", "milk");
        assert_eq!(request.path(), "/notes/a");
        assert_eq!(block_on(request.text()).unwrap(), "milk");
        assert_eq!(block_on(Request::get("/").bytes()).unwrap(), Bytes::new());
        assert!(!Request::get("/").wants_websocket());
        let mut upgrade = Request::get("/");
        let to = HeaderValue::from_static("WebSocket");
        upgrade.headers_mut().insert(header::UPGRADE, to);
        assert!(upgrade.wants_websocket());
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
