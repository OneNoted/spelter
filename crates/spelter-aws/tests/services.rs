//! A service is a contract and a type that implements it. The type owns
//! its resources and its grants, so a function written against the
//! contract gets both from whichever implementation it is given.
//!
//! This file checks the shape compiles with real Lambda and S3 types, and
//! that the handler runs against an implementation held in memory. What it
//! deploys is covered against the pretend cloud in
//! `spelter/tests/functions.rs`.

use std::collections::BTreeMap;

use spelter::prelude::*;
use spelter_aws::lambda::{self, Body, Request, Response};
use spelter_aws::s3;

/// The contract. It says nothing about where notes are kept.
trait NoteStore: Sized + 'static {
    async fn find(&self, name: &str) -> Result<Option<String>>;
}

spelter::declare! {
    Notes: s3::Bucket = s3::Bucket::new("Notes");
    Archive: s3::Bucket = s3::Bucket::new("Archive");
}

/// Notes in one bucket.
#[derive(Bindings)]
struct NotesInS3 {
    read: s3::GetObject<Notes>,
}

impl NoteStore for NotesInS3 {
    async fn find(&self, name: &str) -> Result<Option<String>> {
        self.read.get_string(name).await
    }
}

/// Notes in one bucket, with a second one to fall back on.
#[derive(Bindings)]
struct NotesWithArchive {
    read: s3::GetObject<Notes>,
    archive: s3::GetObject<Archive>,
}

impl NoteStore for NotesWithArchive {
    async fn find(&self, name: &str) -> Result<Option<String>> {
        match self.read.get_string(name).await? {
            Some(note) => Ok(Some(note)),
            None => self.archive.get_string(name).await,
        }
    }
}

/// Everything the API is given: some store of notes.
#[derive(Bindings)]
struct Api<S> {
    notes: S,
}

/// Written once, against the contract.
async fn serve<S: NoteStore>(
    api: &Api<S>,
    request: Request,
) -> Result<Response<Body>, lambda::Error> {
    let name = request.uri().path().trim_start_matches('/').to_string();
    let (status, body) = match api.notes.find(&name).await? {
        Some(note) => (200, note),
        None => (404, format!("there is no note called {name}\n")),
    };
    Ok(Response::builder().status(status).body(body.into())?)
}

#[test]
fn one_handler_serves_any_implementation_of_the_contract() {
    let _: lambda::Function<Api<NotesInS3>, Request> = lambda::Function::new("Api").handler(serve);
    let _: lambda::Function<Api<NotesWithArchive>, Request> =
        lambda::Function::new("Api").handler(serve);
}

/// Notes held in memory. It needs no cloud, so it is not a binding.
struct NotesInMemory(BTreeMap<&'static str, &'static str>);

impl NoteStore for NotesInMemory {
    async fn find(&self, name: &str) -> Result<Option<String>> {
        Ok(self.0.get(name).map(|note| note.to_string()))
    }
}

fn get(path: &str) -> Request {
    let mut request = Request::new(Body::Empty);
    *request.uri_mut() = path.parse().unwrap();
    request
}

#[tokio::test]
async fn the_same_handler_runs_against_a_store_in_memory() {
    let api = Api {
        notes: NotesInMemory(BTreeMap::from([("shopping", "milk")])),
    };
    let found = serve(&api, get("/shopping")).await.unwrap();
    assert_eq!(found.status(), 200);
    assert_eq!(found.body(), &Body::from("milk"));
    let missing = serve(&api, get("/holiday")).await.unwrap();
    assert_eq!(missing.status(), 404);
}
