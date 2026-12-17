//! A read granted on one bucket, pointed at another. The capability hands
//! out a request for its own bucket only.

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
    let bytes = api
        .photos
        .request("cat.jpg")
        .bucket("somebody-elses-bucket")
        .send()
        .await?;
    Ok(format!("{bytes:?}"))
}

fn main() {
    let _ = lambda::Function::new("Api").handler(serve);
}
