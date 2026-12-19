use std::collections::BTreeMap;

use spelter::prelude::*;
use spelter_aws::lambda::{self, Body, Request, Response};
use spelter_aws::s3;

trait NoteStore: Sized + 'static {
    async fn find(&self, name: &str) -> Result<Option<String>>;
}

spelter::declare! {
    Notes: s3::Bucket = s3::Bucket::new("Notes");
    Archive: s3::Bucket = s3::Bucket::new("Archive");
}

#[derive(Bindings)]
struct NotesInS3 {
    read: s3::GetObject<Notes>,
}

impl NoteStore for NotesInS3 {
    async fn find(&self, name: &str) -> Result<Option<String>> {
        self.read.get_string(name).await
    }
}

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

#[derive(Bindings)]
struct Api<S> {
    notes: S,
}

async fn serve<S: NoteStore>(api: &Api<S>, request: Request) -> spelter::Result<Response<Body>> {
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
