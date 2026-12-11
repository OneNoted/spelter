//! A function whose bindings name an S3 bucket, declared on a stack whose
//! only provider manages something else.

use spelter::prelude::*;
use spelter::{Delete, Provider, Reconcile};
use spelter_aws::{lambda, s3};

#[spelter::attrs]
struct NoteAttrs {
    id: String,
}

#[spelter::resource("Example.Note", attrs = NoteAttrs, provider = Elsewhere)]
struct Note {}

#[derive(Clone)]
struct Elsewhere;

spelter::provider_set!(Elsewhere: Note);

impl Provider<Note> for Elsewhere {
    async fn reconcile(&self, _: Reconcile<'_, Note>) -> Result<NoteAttrs> {
        Ok(NoteAttrs { id: String::new() })
    }

    async fn delete(&self, _: Delete<'_, Note>) -> Result<()> {
        Ok(())
    }
}

spelter::declare! {
    Photos: s3::Bucket = s3::Bucket::new("Photos");
}

#[derive(Bindings)]
struct Api {
    photos: s3::GetObject<Photos>,
}

async fn serve(api: &Api, _request: lambda::Request) -> Result<String, lambda::Error> {
    Ok(api.photos.bucket().to_string())
}

fn main() {
    let _ = Stack::new("app")
        .providers(Elsewhere)
        .program(|cx| async move {
            cx.add(Note::new("First"));
            cx.add(lambda::Function::new("Api").http(serve));
            Ok(())
        });
}
