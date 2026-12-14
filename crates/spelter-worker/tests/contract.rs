use spelter_worker::{Bucket, D1, Kv, Queue, Secret, Service, WorkerBindings};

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
