//! Run a function on your own machine.
//!
//! Lambda starts a function's program and feeds it invocations over a
//! local HTTP interface, the [runtime API]. [`LocalLambda`] is a small
//! stand-in for that interface, so a test can start the program exactly
//! as Lambda would and invoke it:
//!
//! ```ignore
//! let local = LocalLambda::start().await?;
//! let mut function = tokio::process::Command::new(env!("CARGO_BIN_EXE_my-app"))
//!     .envs(local.env("Api", "test"))
//!     .env("NOTES_BUCKET_NAME", &bucket)
//!     .kill_on_drop(true)
//!     .spawn()?;
//! let response = local.http("GET", "/hello", "").await?;
//! assert_eq!(response.status, 200);
//! ```
//!
//! It does what a test needs and no more: one invocation at a time,
//! buffered responses only, no timeouts and no permissions. A call the
//! function's role would refuse in AWS succeeds here.
//!
//! [runtime API]: https://docs.aws.amazon.com/lambda/latest/dg/runtimes-api.html

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use spelter::{Error, FUNCTION_ENV, Result, STAGE_ENV};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc, oneshot};

type Reply = std::result::Result<Vec<u8>, String>;

struct Invocation {
    id: String,
    payload: Vec<u8>,
}

struct Shared {
    queue: Mutex<mpsc::UnboundedReceiver<Invocation>>,
    waiting: Mutex<HashMap<String, oneshot::Sender<Reply>>>,
}

/// A stand-in for the Lambda runtime API on a local port.
pub struct LocalLambda {
    address: String,
    sender: mpsc::UnboundedSender<Invocation>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
}

/// What a function answered to an HTTP request.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    /// The status code.
    pub status: u16,
    /// The response headers, names in lowercase.
    pub headers: BTreeMap<String, String>,
    /// The body. Binary bodies are decoded from the base64 Lambda uses.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// The body as text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl LocalLambda {
    /// Listen on a free local port.
    pub async fn start() -> Result<LocalLambda> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?.to_string();
        let (sender, receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            queue: Mutex::new(receiver),
            waiting: Mutex::new(HashMap::new()),
        });
        let accepting = shared.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = accepting.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, shared).await;
                });
            }
        });
        Ok(LocalLambda {
            address,
            sender,
            shared,
            next_id: AtomicU64::new(1),
        })
    }

    /// The environment Lambda would start the program with, for the
    /// function with this fully qualified name in this stage. Add the
    /// variables the function's bindings read, and credentials.
    pub fn env(&self, function: &str, stage: &str) -> Vec<(String, String)> {
        [
            ("AWS_LAMBDA_RUNTIME_API", self.address.as_str()),
            ("AWS_LAMBDA_FUNCTION_NAME", function),
            ("AWS_LAMBDA_FUNCTION_VERSION", "$LATEST"),
            ("AWS_LAMBDA_FUNCTION_MEMORY_SIZE", "256"),
            ("AWS_LAMBDA_LOG_GROUP_NAME", "/aws/lambda/local"),
            ("AWS_LAMBDA_LOG_STREAM_NAME", "local"),
            (FUNCTION_ENV, function),
            (STAGE_ENV, stage),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
    }

    /// Invoke the function with a JSON payload and wait for its result.
    pub async fn invoke(&self, payload: &Value) -> Result<Value> {
        let id = format!("local-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let (reply, answer) = oneshot::channel();
        self.shared.waiting.lock().await.insert(id.clone(), reply);
        self.sender
            .send(Invocation {
                id,
                payload: serde_json::to_vec(payload)?,
            })
            .map_err(|_| Error::msg("the local Lambda runtime has stopped"))?;
        match answer.await {
            Ok(Ok(body)) => Ok(serde_json::from_slice(&body)?),
            Ok(Err(error)) => Err(Error::msg(format!("the function failed: {error}"))),
            Err(_) => Err(Error::msg("the function went away before it answered")),
        }
    }

    /// Send the function an HTTP request, the way its URL would.
    pub async fn http(&self, method: &str, path: &str, body: &str) -> Result<HttpResponse> {
        self.http_with_headers(method, path, &[], body).await
    }

    /// [`LocalLambda::http`] with request headers.
    pub async fn http_with_headers(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<HttpResponse> {
        let (raw_path, query) = path.split_once('?').unwrap_or((path, ""));
        let mut request_headers = serde_json::Map::new();
        request_headers.insert(
            "host".to_string(),
            json!("local.lambda-url.us-east-1.on.aws"),
        );
        request_headers.insert("content-type".to_string(), json!("text/plain"));
        for (name, value) in headers {
            request_headers.insert(name.to_lowercase(), json!(value));
        }
        let event = json!({
            "version": "2.0",
            "routeKey": "$default",
            "rawPath": raw_path,
            "rawQueryString": query,
            "headers": request_headers,
            "requestContext": {
                "accountId": "anonymous",
                "apiId": "local",
                "domainName": "local.lambda-url.us-east-1.on.aws",
                "domainPrefix": "local",
                "http": {
                    "method": method,
                    "path": raw_path,
                    "protocol": "HTTP/1.1",
                    "sourceIp": "127.0.0.1",
                    "userAgent": "spelter-local-lambda",
                },
                "requestId": "local",
                "routeKey": "$default",
                "stage": "$default",
                "time": "01/Jan/2026:00:00:00 +0000",
                "timeEpoch": 1767225600000u64,
            },
            "body": body,
            "isBase64Encoded": false,
        });
        let result = self.invoke(&event).await?;
        let status = result["statusCode"].as_u64().unwrap_or(200) as u16;
        let headers = result["headers"]
            .as_object()
            .map(|headers| {
                headers
                    .iter()
                    .filter_map(|(name, value)| {
                        Some((name.to_lowercase(), value.as_str()?.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let text = result["body"].as_str().unwrap_or_default();
        let body = if result["isBase64Encoded"].as_bool().unwrap_or(false) {
            decode_base64(text)?
        } else {
            text.as_bytes().to_vec()
        };
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

fn decode_base64(text: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for character in text.bytes() {
        let value = match character {
            b'A'..=b'Z' => character - b'A',
            b'a'..=b'z' => character - b'a' + 26,
            b'0'..=b'9' => character - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' => continue,
            other => {
                return Err(Error::msg(format!(
                    "invalid base64 character {:?}",
                    other as char
                )));
            }
        };
        buffer = buffer << 6 | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
        }
    }
    Ok(bytes)
}

/// One parsed HTTP/1.1 request from the function's runtime client.
struct HttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

/// Read one request, or `None` if the client closed the connection.
async fn read_request(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Result<Option<HttpRequest>> {
    let head_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        let mut chunk = [0u8; 8192];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let method = request_line.next().unwrap_or_default().to_string();
    let path = request_line.next().unwrap_or_default().to_string();
    let mut length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("transfer-encoding") {
                return Err(Error::msg(
                    "the local Lambda runtime does not support streamed responses",
                ));
            }
        }
    }
    while buffer.len() < head_end + length {
        let mut chunk = [0u8; 8192];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body = buffer[head_end..head_end + length].to_vec();
    buffer.drain(..head_end + length);
    Ok(Some(HttpRequest { method, path, body }))
}

async fn respond(
    stream: &mut TcpStream,
    status: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

/// Serve the runtime API to one connection of the function's client.
async fn serve(mut stream: TcpStream, shared: Arc<Shared>) -> Result<()> {
    const PREFIX: &str = "/2018-06-01/runtime/";
    let mut buffer = Vec::new();
    while let Some(request) = read_request(&mut stream, &mut buffer).await? {
        let route = request.path.strip_prefix(PREFIX).unwrap_or_default();
        let segments: Vec<&str> = route.split('/').collect();
        match (request.method.as_str(), segments.as_slice()) {
            ("GET", ["invocation", "next"]) => {
                // Holds the connection open until a test invokes.
                let Some(invocation) = shared.queue.lock().await.recv().await else {
                    return Ok(());
                };
                let headers = [
                    ("Content-Type", "application/json".to_string()),
                    ("Lambda-Runtime-Aws-Request-Id", invocation.id.clone()),
                    ("Lambda-Runtime-Deadline-Ms", "9999999999999".to_string()),
                    (
                        "Lambda-Runtime-Invoked-Function-Arn",
                        "arn:aws:lambda:us-east-1:000000000000:function:local".to_string(),
                    ),
                    (
                        "Lambda-Runtime-Trace-Id",
                        "Root=1-00000000-000000000000000000000000".to_string(),
                    ),
                ];
                respond(&mut stream, "200 OK", &headers, &invocation.payload).await?;
            }
            ("POST", ["invocation", id, outcome @ ("response" | "error")]) => {
                if let Some(reply) = shared.waiting.lock().await.remove(*id) {
                    let _ = reply.send(if *outcome == "response" {
                        Ok(request.body)
                    } else {
                        Err(String::from_utf8_lossy(&request.body).into_owned())
                    });
                }
                respond(&mut stream, "202 Accepted", &[], b"").await?;
            }
            ("POST", ["init", "error"]) => {
                // The constructor failed. Fail whoever is waiting.
                let message = String::from_utf8_lossy(&request.body).into_owned();
                for (_, reply) in shared.waiting.lock().await.drain() {
                    let _ = reply.send(Err(format!("the function could not start: {message}")));
                }
                respond(&mut stream, "202 Accepted", &[], b"").await?;
            }
            _ => respond(&mut stream, "404 Not Found", &[], b"").await?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decodes_what_lambda_encodes() {
        assert_eq!(decode_base64("Zm9vYmFy").unwrap(), b"foobar");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("+/8=").unwrap(), [0xfb, 0xff]);
        assert!(decode_base64("a b").is_err());
    }
}
