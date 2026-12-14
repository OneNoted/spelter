use spelter_worker::{Kv, Queue, Worker};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Change {
    key: String,
}

#[derive(Worker)]
pub struct Api {
    pub notes: Kv,
    pub receipts: Kv,
    #[binding(consumer)]
    pub changes: Queue<Change>,
}

#[cfg(target_arch = "wasm32")]
use worker::{Context, MessageBatch, MessageExt, Method, Request, Response, Result};

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Fetch for Api {
    async fn fetch(&self, mut request: Request, _: Context) -> Result<Response> {
        let path = request.path();
        let key = path.trim_start_matches('/');
        if let Some(name) = key.strip_prefix("processed/") {
            if request.method() != Method::Get {
                return Response::error("read only", 405);
            }
            return match self.receipts.get(name).text().await? {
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
                self.notes.put(key, text)?.execute().await?;
                self.changes
                    .send(Change {
                        key: key.to_owned(),
                    })
                    .await?;
                Response::ok("saved")
            }
            Method::Get => match self.notes.get(key).text().await? {
                Some(note) => Response::ok(note),
                None => Response::error("missing", 404),
            },
            _ => Response::error("use GET or PUT", 405),
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Consume<Change> for Api {
    async fn consume(&self, batch: MessageBatch<Change>, _: Context) -> Result<()> {
        for message in batch.messages()? {
            self.receipts
                .put(&message.body().key, "yes")?
                .execute()
                .await?;
            message.ack();
        }
        Ok(())
    }
}
