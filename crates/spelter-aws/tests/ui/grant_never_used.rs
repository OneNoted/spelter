//! A function given write access its code never uses. The compiler's own
//! unused-field lint finds the grant; a project that denies it cannot ship
//! a wider role than its code needs.

#![deny(dead_code)]

use spelter::prelude::*;
use spelter_aws::{lambda, s3};

spelter::declare! {
    Photos: s3::Bucket = s3::Bucket::new("Photos");
}

#[derive(Bindings)]
struct Api {
    photos: s3::GetObject<Photos>,
    uploads: s3::PutObject<Photos>,
}

async fn serve(api: &Api, _request: lambda::Request) -> Result<String, lambda::Error> {
    Ok(api.photos.get_string("cat.txt").await?.unwrap_or_default())
}

fn main() {
    let _ = lambda::Function::new("Api").handler(serve);
}
