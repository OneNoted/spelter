use spelter_worker::{Ai, Bucket, D1, Kv, Queue, Secret, Service, Vectorize, WorkerBindings};

#[derive(WorkerBindings)]
pub struct App {
    pub show_counts: bool,
    #[binding(name = "TTL")]
    pub cache_seconds: u32,
    pub title: String,
    pub links: Kv,
    pub db: D1,
    pub images: Bucket,
    pub clicks: Queue,
    pub search: Service,
    pub token: Secret,
    #[binding(name = "INFERENCE")]
    pub ai: Ai,
    pub docs: Vectorize,
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn values_and_references_are_the_only_supported_wire_forms() {
    use serde_json::json;
    let values = App {
        show_counts: true,
        cache_seconds: 60,
        title: "Test".into(),
        links: Kv::new("links-id"),
        db: D1::new("db-id"),
        images: Bucket::new("images"),
        clicks: Queue::new("clicks"),
        search: Service::new("search"),
        token: Secret::new("store-id", "api-key"),
        ai: Ai,
        docs: Vectorize::new("support-docs"),
    }
    .into_bindings();
    assert_eq!(
        json!(values),
        json!({
            "SHOW_COUNTS":{"type":"plain_text","text":"true"},
            "TTL":{"type":"plain_text","text":"60"},
            "TITLE":{"type":"plain_text","text":"Test"},
            "LINKS":{"type":"kv_namespace","namespace_id":"links-id"},
            "DB":{"type":"d1","id":"db-id"},
            "IMAGES":{"type":"r2_bucket","bucket_name":"images"},
            "CLICKS":{"type":"queue","queue_name":"clicks"},
            "SEARCH":{"type":"service","service":"search"},
            "INFERENCE":{"type":"ai"},
            "DOCS":{"type":"vectorize","index_name":"support-docs"},
            "TOKEN":{"type":"secrets_store_secret","store_id":"store-id","secret_name":"api-key"}
        })
    );
    assert!(
        serde_json::from_value::<spelter_worker::Binding>(
            json!({"type":"secret_text","text":"no"})
        )
        .is_err()
    );
}

type Toggle = bool;

#[derive(WorkerBindings)]
pub struct Previews {
    pub counts: Toggle,
}

#[derive(spelter_worker::Worker)]
pub struct Search {
    #[binding(flatten)]
    pub previews: Previews,
    pub index: Kv,
}

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Fetch for Search {
    async fn fetch(
        &self,
        req: worker::Request,
        _: worker::Context,
    ) -> worker::Result<worker::Response> {
        let value = self.index.get(&req.path()).text().await?;
        worker::Response::ok(value.unwrap_or_default())
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn the_handler_and_its_nested_bindings_share_one_contract() {
    use spelter_worker::Worker;
    let worker = Search {
        previews: Previews { counts: true },
        index: Kv::new("index-id"),
    };
    assert_eq!(
        Search::CONTRACT,
        "contract::Search\nCOUNTS=bool\nINDEX=Kv\n"
    );
    let bindings = worker.into_bindings();
    assert_eq!(bindings.len(), 2);
    assert_eq!(
        bindings["COUNTS"],
        spelter_worker::Binding::PlainText {
            text: "true".into()
        }
    );
    assert_eq!(
        bindings["INDEX"],
        spelter_worker::Binding::KvNamespace {
            namespace_id: "index-id".into()
        }
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn an_empty_worker_still_has_a_unique_entry_point() {
    use spelter_worker::Worker;
    #[derive(Worker)]
    struct Empty {}
    assert!(Empty::CONTRACT.ends_with("::Empty\n"));
    assert!(Empty {}.into_bindings().is_empty());
}

pub struct PreviewCache(pub Kv);

impl spelter_worker::Adapter for PreviewCache {
    type Binding = Kv;
    #[cfg(not(target_arch = "wasm32"))]
    fn into_binding(self) -> Kv {
        self.0
    }
    #[cfg(target_arch = "wasm32")]
    fn connect(binding: Kv) -> worker::Result<Self> {
        Ok(Self(binding))
    }
}

#[derive(WorkerBindings)]
pub struct Preview {
    pub cache: PreviewCache,
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn an_external_adapter_uses_the_underlying_platform_contract() {
    assert_eq!(Preview::FIELDS, "CACHE=Kv\n");
    let worker = Preview {
        cache: PreviewCache(Kv::new("namespace")),
    };
    assert_eq!(
        worker.into_bindings()["CACHE"],
        spelter_worker::Binding::KvNamespace {
            namespace_id: "namespace".into()
        }
    );
}
