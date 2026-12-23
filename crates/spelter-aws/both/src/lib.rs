use spelter::prelude::*;
use spelter_aws::lambda::{self, Body, RequestExt};
use spelter_aws::{bedrock, s3, sqs};
use spelter_cloudflare::kv;
use spelter_cloudflare::worker::{Body as Page, Request, Response, StatusCode, Worker};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Photo {
    pub key: String,
}

spelter::vars! {
    pub Largest: usize = 1_000_000;
}

spelter::secret! {
    pub UploadToken = "BOTH_CLOUDS_UPLOAD_TOKEN";
}

spelter::declare! {
    pub Photos: s3::Bucket = s3::Bucket::new("Photos");
    pub Uploaded: sqs::Queue<Photo> = sqs::Queue::new("Uploaded");
    pub Resize: lambda::Function<ResizeDeps, Photo, u64> =
        lambda::Function::new("Resize").build(code()).handler(resize);
    pub Nova: bedrock::Model = bedrock::Model::new("Nova", "amazon.nova-micro-v1:0");
    pub Pages: kv::Namespace = kv::Namespace::new("Pages");
    pub Front: Worker<FrontDeps> = Worker::new("Front").handler(front);
    pub Gallery: Worker<GalleryDeps> = Worker::new("Gallery").handler(gallery);
}

fn code() -> lambda::Build {
    match std::env::var_os("BOTH_CLOUDS_EXECUTABLE") {
        Some(executable) => lambda::Build::new().prebuilt(executable),
        None => lambda::Build::new(),
    }
}

#[derive(Bindings)]
pub struct UploadDeps {
    photos: s3::PutObject<Photos>,
    uploaded: sqs::Send<Uploaded>,
    token: SecretValue<UploadToken>,
    largest: Var<Largest>,
}

async fn upload(deps: &UploadDeps, request: lambda::Request) -> Result<lambda::Response<Body>> {
    let answer = |status: u16, said: &str| {
        Ok(lambda::Response::builder()
            .status(status)
            .body(said.into())?)
    };
    let query = request.query_string_parameters();
    if query.first("token") != Some(deps.token.expose().as_str()) {
        return answer(401, "a photo needs the token");
    }
    if request.body().len() > *deps.largest {
        return answer(413, "that photo is too large");
    }
    let key = request.raw_http_path().trim_start_matches('/').to_owned();
    let photo = deps.photos.request(&key, request.body().to_vec());
    photo.content_type("image/png").send().await?;
    deps.uploaded.send(&Photo { key }).await?;
    answer(202, "saved")
}

#[derive(Bindings)]
pub struct ConsumeDeps {
    resize: lambda::Invoke<Resize>,
}

async fn consume(deps: &ConsumeDeps, batch: sqs::Batch<Uploaded>) -> Result<()> {
    batch
        .process(|message| async move {
            let request = lambda::context().map(|context| context.request_id);
            let size = deps.resize.invoke(&message.body).await?;
            println!("{} is {size} bytes, in {request:?}", message.body.key);
            Ok(())
        })
        .await
}

#[derive(Bindings)]
pub struct ResizeDeps {
    photos: s3::GetObject<Photos>,
    kept: s3::ListObjects<Photos>,
    old: s3::DeleteObject<Photos>,
}

async fn resize(deps: &ResizeDeps, photo: Photo) -> Result<u64> {
    let bytes = deps.photos.get(&photo.key).await?.unwrap_or_default();
    for old in deps.kept.keys("old/").await? {
        deps.old.delete(&old).await?;
    }
    Ok(bytes.len() as u64)
}

#[derive(Bindings)]
pub struct FrontDeps {
    pages: kv::Store<Pages>,
}

async fn front(deps: &FrontDeps, request: Request) -> Result<Response> {
    Ok(match deps.pages.get(request.path()).await? {
        Some(page) => Response::ok(page),
        None => Response::error("missing", 404),
    })
}

#[derive(Bindings)]
pub struct GalleryDeps {
    photos: s3::GetObject<Photos>,
    kept: s3::ListObjects<Photos>,
    save: s3::PutObject<Photos>,
    remove: s3::DeleteObject<Photos>,
    uploaded: sqs::Send<Uploaded>,
    resize: lambda::Invoke<Resize>,
    nova: bedrock::Converse<Nova>,
}

async fn gallery(deps: &GalleryDeps, request: Request) -> Result<Response> {
    let answered = change(deps, request).await;
    answered.or_else(|error| Ok(Response::error(error.to_string(), 502)))
}

async fn change(deps: &GalleryDeps, request: Request) -> Result<Response> {
    let key = request.path().trim_start_matches('/').to_owned();
    let key = key.replace("%20", " ");
    let method = request.method().clone();
    if let Some(question) = key.strip_prefix("ask/") {
        let question = [bedrock::Message::User(question)];
        return Ok(match method.as_str() {
            "POST" => Response::ok(deps.nova.chat(&question).await?.text()),
            _ => {
                let pieces = deps.nova.stream(&question).await?;
                Response::new(StatusCode::OK, Page::from_stream(pieces.text()))
            }
        });
    }
    Ok(match method.as_str() {
        "PUT" => {
            let body = request.into_inner().into_body().bytes().await?;
            let save = deps.save.request(&key, body.to_vec());
            let save = save.content_type("image/png");
            match key.starts_with("kept") {
                true => save.cache_control("max-age=60").send().await?,
                false => save.send().await?,
            }
            Response::ok(deps.uploaded.send(&Photo { key }).await?)
        }
        "DELETE" => {
            deps.remove.delete(&key).await?;
            Response::ok("gone")
        }
        "POST" => {
            let size = deps.resize.invoke(&Photo { key }).await?;
            Response::ok(size.to_string())
        }
        _ => match key.strip_suffix('*') {
            Some(prefix) => Response::ok(deps.kept.keys(prefix).await?.join(" ")),
            None => match deps.photos.get(&key).await? {
                Some(photo) => Response::new(StatusCode::OK, photo),
                None => Response::error("missing", 404),
            },
        },
    })
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let upload = cx.add(
        lambda::Function::new("Upload")
            .build(code())
            .handler(upload)
            .url(true),
    );
    cx.add(
        lambda::Function::new("Consume")
            .build(code())
            .handler(consume),
    );
    let front = cx.add(Front);
    Ok(outputs! { upload: upload.url, front: front.name })
}
