use serde::{Deserialize, Serialize};

/// The public metadata that can go into a plan and a multipart Worker upload.
/// A Secrets Store reference contains only the store ID and entry name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Binding {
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
