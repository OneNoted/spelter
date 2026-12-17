//! A handler that writes to a bucket it was only given read access to.

use spelter::prelude::*;
use spelter_aws::{lambda, s3};

spelter::declare! {
    Photos: s3::Bucket = s3::Bucket::new("Photos");
}

#[derive(Bindings)]
struct Api {
    photos: s3::GetObject<Photos>,
}

async fn serve(api: &Api, _request: lambda::Request) -> Result<String, lambda::Error> {
    api.photos.put("cat.jpg", "not allowed").await?;
    Ok("saved".to_string())
}

fn main() {
    let _ = lambda::Function::new("Api").handler(serve);
}
