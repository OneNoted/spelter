//! A tiny notes service: one bucket, one function, one secret, one
//! variable.
//!
//! `GET /name` returns a note. `PUT /name` stores the request body as a
//! note, if the request carries the write token and the note is at most
//! [`MaxNoteBytes`] long.
//!
//! Nothing here names a role, a policy or an environment variable.
//! [`ApiDeps`] lists the handler's dependencies. The provider also sets up
//! logging.

use spelter::prelude::*;
use spelter_aws::lambda::{self, Body, Request, Response};
use spelter_aws::s3;

spelter::declare! {
    /// Where notes are stored. Demo data, so the bucket may be deleted
    /// with its contents.
    pub Notes: s3::Bucket = s3::Bucket::new("Notes").force_destroy(true);
}

spelter::secret! {
    /// Whoever sends this token may write notes. Read from the deployer's
    /// environment or `.env`; never stored in the function's configuration
    /// or in spelter's state.
    pub WriteToken = "NOTES_WRITE_TOKEN";
}

vars! {
    /// The longest note the API keeps, in bytes.
    pub MaxNoteBytes: usize = 4096;
}

/// What the API's handler is given: it reads and writes current notes,
/// and has no history binding.
#[derive(Bindings)]
pub struct ApiDeps {
    read: s3::GetObject<Notes>,
    write: s3::PutObject<Notes>,
    max_note_bytes: Var<MaxNoteBytes>,
    token: SecretValue<WriteToken>,
}

spelter::declare! {
    /// The HTTP API in front of the bucket.
    pub Api: lambda::Function<ApiDeps, Request> = api();
}

/// [`Api`] as a value, for a program that changes it or adds it more than
/// once.
pub fn api() -> lambda::Function<ApiDeps, Request> {
    lambda::Function::new("Api").handler(serve).url(true)
}

fn respond(status: u16, body: impl Into<Body>) -> Result<Response<Body>> {
    let body = body.into();
    let content_type = match &body {
        Body::Binary(bytes) if std::str::from_utf8(bytes).is_err() => "application/octet-stream",
        _ => "text/plain; charset=utf-8",
    };
    Ok(Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(body)?)
}

/// Compare without stopping at the first difference, so the time taken
/// does not reveal how much of a guess was right.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn may_write(deps: &ApiDeps, request: &Request) -> bool {
    let sent = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    same(sent.as_bytes(), deps.token.expose().as_bytes())
}

/// Runs once per request, inside Lambda.
async fn serve(deps: &ApiDeps, request: Request) -> Result<Response<Body>> {
    let name = request.uri().path().trim_start_matches('/').to_string();
    if name.is_empty() {
        return respond(400, "name a note in the path, for example /shopping-list\n");
    }
    match request.method().as_str() {
        "GET" => match deps.read.get(&name).await? {
            Some(note) => respond(200, note),
            None => respond(404, format!("there is no note called {name}\n")),
        },
        "PUT" if !may_write(deps, &request) => respond(401, "writing needs the write token\n"),
        "PUT" if request.body().len() > *deps.max_note_bytes => respond(
            413,
            format!("a note is at most {} bytes\n", *deps.max_note_bytes),
        ),
        "PUT" => {
            deps.write.put(&name, request.body().to_vec()).await?;
            respond(200, format!("saved {name}\n"))
        }
        _ => respond(405, "use GET or PUT\n"),
    }
}

/// The same declarations serve the normal deployer and local development.
pub async fn stack(cx: Scope) -> Result<spelter::Outputs> {
    let api = cx.add(Api);
    let bucket = cx.add(Notes);
    Ok(outputs! { url: api.url, bucket: bucket.name })
}

/// The handler, called natively with what it is given in memory: no
/// Lambda, no bucket, no account.
#[cfg(test)]
mod tests {
    use super::*;

    fn deps(notes: &s3::Memory) -> ApiDeps {
        ApiDeps {
            read: s3::GetObject::memory(notes),
            write: s3::PutObject::memory(notes),
            max_note_bytes: Var::new(8),
            token: SecretValue::new("test-token"),
        }
    }

    fn request(method: &str, path: &str, token: Option<&str>, body: &str) -> Request {
        let mut request = lambda::lambda_http::http::Request::builder()
            .method(method)
            .uri(path);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        request.body(Body::from(body)).unwrap()
    }

    async fn answer(deps: &ApiDeps, request: Request) -> (u16, String) {
        let response = serve(deps, request).await.unwrap();
        let body = match response.body() {
            Body::Text(text) => text.clone(),
            Body::Binary(bytes) => String::from_utf8(bytes.clone()).unwrap(),
            Body::Empty => String::new(),
            other => panic!("unexpected body {other:?}"),
        };
        (response.status().as_u16(), body)
    }

    #[tokio::test]
    async fn a_note_written_with_the_token_is_read_back() {
        let notes = s3::Memory::new();
        let deps = deps(&notes);
        let saved = answer(
            &deps,
            request("PUT", "/shopping", Some("test-token"), "milk"),
        )
        .await;
        assert_eq!(saved, (200, "saved shopping\n".into()));
        assert_eq!(notes.get("shopping").as_deref(), Some(&b"milk"[..]));
        let read = answer(&deps, request("GET", "/shopping", None, "")).await;
        assert_eq!(read, (200, "milk".into()));
        let missing = answer(&deps, request("GET", "/other", None, "")).await;
        assert_eq!(missing.0, 404);
    }

    #[tokio::test]
    async fn writing_needs_the_token_and_a_short_enough_note() {
        let notes = s3::Memory::new();
        let deps = deps(&notes);
        let guessed = answer(&deps, request("PUT", "/shopping", Some("guess"), "milk")).await;
        assert_eq!(guessed.0, 401);
        let unsigned = answer(&deps, request("PUT", "/shopping", None, "milk")).await;
        assert_eq!(unsigned.0, 401);
        let long = request("PUT", "/shopping", Some("test-token"), "milk and eggs");
        assert_eq!(answer(&deps, long).await.0, 413);
        assert_eq!(notes.get("shopping"), None, "a refused note was stored");
    }
}
