//! A tiny notes service: one bucket, one function, one secret.
//!
//! `GET /name` returns a note. `PUT /name` stores the request body as a
//! note, if the request carries the write token.
//!
//! Nothing here names a role, a policy or an environment variable. [`Api`]
//! lists what the function is given, and the deploy gives it exactly that.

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

/// Everything the API is given. The function's role may do what these
/// fields say and nothing else.
#[derive(Bindings)]
pub struct Api {
    read: s3::GetObject<Notes>,
    write: s3::PutObject<Notes>,
    token: lambda::SecretValue<WriteToken>,
}

/// The HTTP API in front of the bucket.
pub fn api() -> lambda::Function<Api> {
    lambda::Function::new("Api").url(true).http(serve)
}

fn respond(status: u16, body: impl Into<Body>) -> Result<Response<Body>, lambda::Error> {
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

fn may_write(api: &Api, request: &Request) -> bool {
    let sent = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    same(sent.as_bytes(), api.token.expose().as_bytes())
}

/// Runs once per request, inside Lambda.
async fn serve(api: &Api, request: Request) -> Result<Response<Body>, lambda::Error> {
    let name = request.uri().path().trim_start_matches('/').to_string();
    if name.is_empty() {
        return respond(400, "name a note in the path, for example /shopping-list\n");
    }
    match request.method().as_str() {
        "GET" => match api.read.get(&name).await? {
            Some(note) => respond(200, note),
            None => respond(404, format!("there is no note called {name}\n")),
        },
        "PUT" if !may_write(api, &request) => respond(401, "writing needs the write token\n"),
        "PUT" => {
            api.write.put(&name, request.body().to_vec()).await?;
            respond(200, format!("saved {name}\n"))
        }
        _ => respond(405, "use GET or PUT\n"),
    }
}

/// The same declarations serve the normal deployer and local development.
pub fn stack() -> spelter::App {
    Stack::new("notes").program(|cx| async move {
        let api = cx.add(api());
        let bucket = cx.add(Notes);
        Ok(outputs! { url: api.url, bucket: bucket.name })
    })
}
