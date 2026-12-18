//! What a pod runs: the program that declared its workload, which finds
//! the workload's handler by the ID the provider gave the pod and runs it
//! with its fields connected.
use std::{future::Future, path::PathBuf, sync::Arc, task::Poll};

use axum::{
    Router,
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use spelter::{Bindings, Result, Run, bail, futures::future::LocalBoxFuture};

use crate::{Pod, connect};

/// The provider sets this to a file on a pod volume for a process without
/// a port. The process creates the file once it is running.
pub(crate) const READY_FILE: &str = "SPELTER_READY";
/// The argument of the exec readiness probe that checks the file.
pub(crate) const READY_PROBE: &str = "--spelter-ready";

/// Resolves when Kubernetes asks the pod to stop, with SIGTERM, or on
/// Ctrl-C. A process that is not HTTP can select on it to stop cleanly. A
/// process that cannot listen for signals starts draining immediately and
/// reports why.
pub async fn shutdown() {
    if let Err(error) = spelter::shutdown_signal().await {
        eprintln!("Cannot listen for shutdown signals: {error}");
    }
}

/// An HTTP handler: what it is given, to the routes it serves.
pub(crate) type Serve<B> = Box<dyn FnOnce(B) -> LocalBoxFuture<'static, Result<Router>> + Send>;
/// A process: what it is given, to its run.
pub(crate) type Process<B> = Box<dyn FnOnce(B) -> LocalBoxFuture<'static, Result<()>> + Send>;

/// Serve the handler's routes on `port` until the pod is asked to stop,
/// then finish the requests in flight. A GET of `ready` answers 200 once
/// the server is listening, unless the routes answer it themselves.
pub(crate) fn serve<B: Bindings<Pod>>(
    name: String,
    handler: Serve<B>,
    port: u16,
    ready: String,
) -> Run {
    Box::new(move || {
        Box::pin(async move {
            eprintln!("Starting {name}");
            let routes = handler(connect::<B>().await?).await?;
            let routes =
                Router::new()
                    .fallback_service(routes)
                    .layer(axum::middleware::from_fn_with_state(
                        Arc::<str>::from(ready),
                        readiness,
                    ));
            let listener = listen(port)?;
            axum::serve(listener, routes)
                .with_graceful_shutdown(shutdown())
                .await?;
            Ok(())
        })
    })
}

/// Listen on `port` for IPv6 and IPv4 at once, so a pod is reached, and
/// its probes answered, on a cluster of either family or both. A node
/// without IPv6 listens on IPv4 alone.
fn listen(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    let open = |domain, address: SocketAddr| -> std::io::Result<std::net::TcpListener> {
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        if domain == Domain::IPV6 {
            // Whatever the node's default, take IPv4 on this socket too.
            socket.set_only_v6(false)?;
        }
        // A restarted server takes its port back at once.
        socket.set_reuse_address(true)?;
        socket.bind(&address.into())?;
        socket.listen(1024)?;
        socket.set_nonblocking(true)?;
        Ok(socket.into())
    };
    let listener = open(Domain::IPV6, (Ipv6Addr::UNSPECIFIED, port).into())
        .or_else(|_| open(Domain::IPV4, (Ipv4Addr::UNSPECIFIED, port).into()))?;
    tokio::net::TcpListener::from_std(listener)
}

/// Answer the readiness probe for routes that do not answer it.
async fn readiness(State(path): State<Arc<str>>, request: Request, next: Next) -> Response {
    let probe = request.method() == Method::GET && request.uri().path() == &*path;
    let response = next.run(request).await;
    if probe && response.status() == StatusCode::NOT_FOUND {
        return StatusCode::OK.into_response();
    }
    response
}

/// Run a process. For a Deployment without a port, kubelet runs this same
/// program with [`READY_PROBE`] to ask whether it is ready, and the process
/// is ready once its fields are connected and its own code has started.
pub(crate) fn process<B: Bindings<Pod>>(name: String, handler: Process<B>) -> Run {
    Box::new(move || {
        Box::pin(async move {
            if std::env::args().nth(1).as_deref() == Some(READY_PROBE) {
                // Checked every probe period. Keep it to one stat call.
                let ready =
                    std::env::var_os(READY_FILE).is_some_and(|path| PathBuf::from(path).exists());
                return if ready { Ok(()) } else { bail!("not ready") };
            }
            eprintln!("Starting {name}");
            let mut ready = std::env::var_os(READY_FILE).map(PathBuf::from);
            // The volume outlives a container restart. Never reuse a stale mark.
            if let Some(path) = &ready
                && let Err(error) = std::fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error.into());
            }
            let mut run = std::pin::pin!(handler(connect::<B>().await?));
            std::future::poll_fn(|cx| {
                let poll = run.as_mut().poll(cx);
                if poll.is_pending()
                    && let Some(path) = ready.take()
                    && let Err(error) = std::fs::write(path, b"")
                {
                    return Poll::Ready(Err(error.into()));
                }
                poll
            })
            .await
        })
    })
}

#[cfg(test)]
mod tests {
    use axum::{Router, body::Body, http::Request, routing::get};
    use tower::ServiceExt;

    async fn status(routes: Router, path: &str) -> u16 {
        let routes =
            Router::new()
                .fallback_service(routes)
                .layer(axum::middleware::from_fn_with_state(
                    std::sync::Arc::<str>::from("/ready"),
                    super::readiness,
                ));
        let request = Request::get(path).body(Body::empty()).unwrap();
        routes.oneshot(request).await.unwrap().status().as_u16()
    }

    /// One listener answers on IPv4 and on IPv6, where the machine has it.
    #[tokio::test]
    async fn the_server_is_reached_over_ipv4_and_ipv6() {
        use tokio::{io::AsyncReadExt, io::AsyncWriteExt, net::TcpStream};
        let listener = super::listen(0).unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                stream.write_all(b"hello").await.unwrap();
            }
        });
        let mut families = vec!["127.0.0.1"];
        // Some sandboxes have no IPv6 loopback: then only IPv4 can be asked.
        if std::net::TcpListener::bind("[::1]:0").is_ok() {
            families.push("::1");
        }
        for host in families {
            let mut stream = TcpStream::connect((host, port)).await.unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.unwrap();
            assert_eq!(answer, "hello", "{host}");
        }
    }

    #[tokio::test]
    async fn readiness_is_answered_unless_the_routes_answer_it() {
        let plain = Router::new().route("/", get(|| async { "hello" }));
        assert_eq!(status(plain.clone(), "/ready").await, 200);
        assert_eq!(status(plain.clone(), "/").await, 200);
        assert_eq!(status(plain, "/missing").await, 404);
        let own = Router::new().route(
            "/ready",
            get(|| async { (axum::http::StatusCode::SERVICE_UNAVAILABLE, "starting") }),
        );
        assert_eq!(status(own, "/ready").await, 503);
        // A route that takes any path and finds nothing: the server is up.
        let slugs = Router::new().route(
            "/{slug}",
            get(|| async { axum::http::StatusCode::NOT_FOUND }),
        );
        assert_eq!(status(slugs, "/ready").await, 200);
    }
}
