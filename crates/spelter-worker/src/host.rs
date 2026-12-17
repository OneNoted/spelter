use serde::{Deserialize, Serialize};

/// The public metadata that can go into a plan and a multipart Worker upload.
/// A Secrets Store reference contains only the store ID and entry name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Binding {
    Ai {},
    AiSearch {
        instance_name: String,
    },
    Vectorize {
        index_name: String,
    },
    PlainText {
        text: String,
    },
    D1 {
        id: String,
    },
    KvNamespace {
        namespace_id: String,
    },
    R2Bucket {
        bucket_name: String,
    },
    Queue {
        queue_name: String,
    },
    Service {
        service: String,
    },
    SecretsStoreSecret {
        store_id: String,
        secret_name: String,
    },
}

/// Native metadata for a Worker crate. Service links point at other Workers
/// directly, so the stack only needs to name its public entry point.
#[derive(Clone, Copy)]
pub struct Source {
    pub name: &'static str,
    pub directory: &'static str,
    pub contract: &'static str,
    pub services: &'static [(&'static str, &'static Source)],
}
