#![cfg(target_arch = "wasm32")]
use worker::*;

#[derive(serde::Serialize, serde::Deserialize)]
struct Change {
    key: String,
}

#[event(fetch)]
async fn fetch(mut request: Request, env: Env, _: Context) -> Result<Response> {
    // The public service has only a service binding. The backing Worker
    // owns both KV namespaces and handles its own queue.
    if let Ok(api) = env.service("API") {
        return api.fetch_request(request).await;
    }
    let notes = env.kv("NOTES")?;
    let path = request.path();
    let key = path.trim_start_matches('/');
    if let Some(name) = key.strip_prefix("processed/") {
        if request.method() != Method::Get {
            return Response::error("read only", 405);
        }
        return match env.kv("RECEIPTS")?.get(name).text().await? {
            Some(receipt) => Response::ok(receipt),
            None => Response::error("pending", 404),
        };
    }
    if key.is_empty() {
        return Response::error("name a note", 400);
    }
    match request.method() {
        Method::Put => {
            let text = request.text().await?;
            notes.put(key, text)?.execute().await?;
            env.queue("CHANGES")?
                .send(Change {
                    key: key.to_owned(),
                })
                .await?;
            Response::ok("saved")
        }
        Method::Get => match notes.get(key).text().await? {
            Some(note) => Response::ok(note),
            None => Response::error("missing", 404),
        },
        _ => Response::error("use GET or PUT", 405),
    }
}

#[event(queue)]
async fn changed(batch: MessageBatch<Change>, env: Env, _: Context) -> Result<()> {
    let receipts = env.kv("RECEIPTS")?;
    for message in batch.messages()? {
        receipts.put(&message.body().key, "yes")?.execute().await?;
        message.ack();
    }
    Ok(())
}
