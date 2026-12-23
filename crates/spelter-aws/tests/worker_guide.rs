use spelter::prelude::*;
use spelter_aws::{s3, sqs};
use spelter_cloudflare::worker::{Request, Response, Worker};

declare! {
    pub Photos: s3::Bucket = s3::Bucket::new("Photos");
    pub Uploaded: sqs::Queue<String> = sqs::Queue::new("Uploaded");
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(save);
}

#[derive(Bindings)]
pub struct ApiDeps {
    photos: s3::PutObject<Photos>,
    uploaded: sqs::Send<Uploaded>,
}

async fn save(deps: &ApiDeps, request: Request) -> Result<Response> {
    let key = request.path().trim_start_matches('/').to_owned();
    let photo = request.into_inner().into_body().bytes().await?;
    deps.photos.put(&key, photo.to_vec()).await?;
    deps.uploaded.send(&key).await?;
    Ok(Response::ok("saved"))
}

#[tokio::test]
async fn a_worker_with_fields_in_aws_runs_in_a_native_test() {
    let bucket = s3::Memory::new();
    let deps = ApiDeps {
        photos: s3::PutObject::memory(&bucket),
        uploaded: sqs::Send::memory(),
    };
    let saved = save(&deps, Request::put("/cat.jpg", "meow")).await.unwrap();
    assert_eq!(saved.text_body().await.unwrap(), "saved");
    let photos = s3::GetObject::<Photos>::memory(&bucket);
    assert_eq!(photos.get("cat.jpg").await.unwrap().unwrap(), b"meow");
    assert_eq!(deps.uploaded.sent(), ["cat.jpg"]);
}
