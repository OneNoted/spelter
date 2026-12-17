//! What a Worker's code is given, in the form Cloudflare's upload takes.

use serde::{Deserialize, Serialize};
use spelter::Input;

/// One binding of a Worker, as its upload metadata names it. It carries
/// identifiers and public text only: a Secrets Store reference names the
/// store and the secret, never its value.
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

/// What a capability asks a Worker to be given: a binding under a name.
///
/// The name is the key the running code finds it under. Capabilities name
/// a binding after the declaration it reaches, so `kv::Store<Notes>` is
/// `NOTES`, and two fields that reach the same thing share one binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowed {
    pub name: String,
    #[serde(flatten)]
    pub binding: Binding,
}

/// What a Worker's trigger asks for beside its bindings. A queue consumer
/// is not something the code reads from its environment: Cloudflare
/// delivers the queue's batches to the Worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Delivery {
    QueueConsumer {
        queue_name: String,
        /// The queue's ID, where the service has one. Local queues are
        /// known by name alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue_id: Option<String>,
    },
}

/// What a capability or a trigger asks of a Worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Allow {
    Binding(Allowed),
    Delivery(Delivery),
}

impl Allow {
    /// A binding named `name`, from its parts: the Cloudflare binding type
    /// and its fields, any of which may be outputs of a declared resource.
    pub(crate) fn binding<'a>(
        name: &str,
        kind: &'static str,
        fields: impl IntoIterator<Item = (&'a str, Input<serde_json::Value>)>,
    ) -> Input<Allow> {
        Input::fields(
            [
                ("name", Input::from(name.to_owned()).erase()),
                ("type", Input::from(kind.to_owned()).erase()),
            ]
            .into_iter()
            .chain(fields),
        )
    }
}

/// The binding name for a declaration called `name`: `ReceiptsArchive`
/// becomes `RECEIPTS_ARCHIVE`.
pub(crate) fn binding_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut previous: Option<char> = None;
    let chars: Vec<char> = name.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
            previous = Some(c);
            continue;
        }
        let next_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
        let boundary = c.is_ascii_uppercase()
            && previous.is_some_and(|p| {
                p.is_ascii_lowercase()
                    || p.is_ascii_digit()
                    || (p.is_ascii_uppercase() && next_lower)
            });
        if boundary && !out.ends_with('_') {
            out.push('_');
        }
        out.push(c.to_ascii_uppercase());
        previous = Some(c);
    }
    out.trim_matches('_').to_owned()
}

/// The binding name of a declaration type: its `declare!` name, or the
/// last segment of its Rust path when it has none.
pub(crate) fn binding_name_of<D: spelter::Declare>() -> String {
    let name = if D::NAME.is_empty() {
        let full = std::any::type_name::<D>();
        let base = full.split('<').next().unwrap_or(full);
        base.rsplit("::").next().unwrap_or(base)
    } else {
        D::NAME
    };
    binding_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_follow_the_declaration() {
        for (name, expected) in [
            ("Notes", "NOTES"),
            ("ReceiptsArchive", "RECEIPTS_ARCHIVE"),
            ("HTTPCache", "HTTP_CACHE"),
            ("Ai", "AI"),
            ("Queue2Jobs", "QUEUE2_JOBS"),
            ("already_snake", "ALREADY_SNAKE"),
        ] {
            assert_eq!(binding_name(name), expected);
        }
    }

    #[test]
    fn a_binding_is_the_upload_metadata_itself() {
        let allowed = Allowed {
            name: "NOTES".into(),
            binding: Binding::KvNamespace {
                namespace_id: "abc".into(),
            },
        };
        let wire = json!({"name":"NOTES","type":"kv_namespace","namespace_id":"abc"});
        assert_eq!(serde_json::to_value(&allowed).unwrap(), wire);
        assert_eq!(serde_json::from_value::<Allowed>(wire).unwrap(), allowed);
        assert!(
            serde_json::from_value::<Allowed>(json!({"name":"X","type":"secret_text","text":"no"}))
                .is_err()
        );
        let consumer: Allow =
            serde_json::from_value(json!({"type":"queue_consumer","queue_name":"jobs"})).unwrap();
        assert!(matches!(consumer, Allow::Delivery(_)));
    }
}
