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
        database_id: String,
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
/// delivers the queue's batches to the Worker, and tells it which queue a
/// batch is from by the queue's name. How the queue is delivered belongs
/// to the consumer, a resource of its own, so that changing it changes
/// only the consumer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Delivery {
    QueueConsumer {
        queue_name: String,
        /// The key of the handler the queue's batches go to.
        handler: String,
    },
}

/// The plain variable that tells a Worker which handler each queue's
/// batches go to: a JSON object from queue name to handler key.
pub(crate) const QUEUES_VAR: &str = "SPELTER_QUEUES";

/// The value of [`QUEUES_VAR`] for these deliveries, or `None` when the
/// Worker consumes no queue.
pub(crate) fn queue_handlers(deliveries: &[Delivery]) -> Option<String> {
    let map: std::collections::BTreeMap<&str, &str> = deliveries
        .iter()
        .map(
            |Delivery::QueueConsumer {
                 queue_name,
                 handler,
             }| { (queue_name.as_str(), handler.as_str()) },
        )
        .collect();
    (!map.is_empty()).then(|| serde_json::to_string(&map).unwrap_or_default())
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

/// The names Spelter gives every Worker itself: which declaration it is,
/// its stage, and which handler each queue's batches go to.
#[cfg(not(spelter_function))]
pub(crate) const PROVIDER_NAMES: [&str; 3] = ["SPELTER_FUNCTION", "SPELTER_STAGE", QUEUES_VAR];

/// Check every name a Worker is given, in one place: its bindings, its
/// variables and its secrets, each as `(name, what it is)`, with the names
/// Spelter gives it in the same set. A name must be one Cloudflare takes,
/// may not start with `SPELTER_`, which Spelter keeps for its own, and may
/// be used twice only for the same thing. A secret shares its name with
/// nothing else.
///
/// The program's run calls it with what it knows of each binding, before
/// anything is written, and the deploy again with what was resolved.
#[cfg(not(spelter_function))]
pub(crate) fn check_names(
    given: impl IntoIterator<Item = (String, serde_json::Value)>,
) -> spelter::Result<()> {
    let mut seen: std::collections::BTreeMap<String, serde_json::Value> =
        std::collections::BTreeMap::new();
    let secret = |what: &serde_json::Value| what["type"] == crate::values::SECRET_TEXT;
    let kind = |what: &serde_json::Value| {
        if secret(what) {
            "secret".to_owned()
        } else if what["type"] == "plain_text" {
            "variable".to_owned()
        } else {
            format!("{} binding", what["type"].as_str().unwrap_or("other"))
        }
    };
    for (name, what) in given {
        // https://www.unicode.org/reports/tr31/ XID omits some ID characters whose normalization breaks identifier syntax.
        let mut chars = name.chars();
        if !chars
            .next()
            .is_some_and(|c| matches!(c, '$' | '_') || unicode_ident::is_xid_start(c))
            || !chars.all(|c| {
                matches!(c, '$' | '_' | '\u{200c}' | '\u{200d}')
                    || unicode_ident::is_xid_continue(c)
            })
        {
            return Err(spelter::Error::invalid(format!(
                "invalid Worker binding name {name:?}. A binding must be a JavaScript identifier. Start with a letter or underscore and use letters, digits or underscores, as in DATA_1 (https://developers.cloudflare.com/kv/concepts/kv-bindings/)"
            )));
        }
        if secret(&what) && !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
            return Err(spelter::Error::invalid(format!(
                "local Wrangler skips the secret {name} in .dev.vars. Use only ASCII letters, digits and underscores in its binding name"
            )));
        }
        if name.starts_with("SPELTER_") {
            let own = if PROVIDER_NAMES.contains(&name.as_str()) {
                ", and the Worker's own variable has that name"
            } else {
                ""
            };
            return Err(spelter::Error::invalid(format!(
                "the {} {name} has a name that starts with SPELTER_, which Spelter keeps for the Worker's own variables{own}; rename its declaration",
                kind(&what)
            )));
        }
        if let Some(previous) = seen.get(&name)
            && *previous != what
        {
            let message = if secret(previous) && secret(&what) {
                format!(
                    "two different secrets are given under the name {name}; rename one of the declarations"
                )
            } else if secret(previous) || secret(&what) {
                let other = if secret(previous) {
                    kind(&what)
                } else {
                    kind(previous)
                };
                format!(
                    "the secret {name} and a {other} have the same name; rename one of the declarations"
                )
            } else {
                format!(
                    "two capabilities need the binding {name} for different things; rename one of the declarations"
                )
            };
            return Err(spelter::Error::invalid(message));
        }
        seen.insert(name, what);
    }
    Ok(())
}

/// [`check_names`] for what a Worker's provider was handed: its bindings,
/// and its secrets by name.
#[cfg(not(spelter_function))]
pub(crate) fn check_given(allow: &[Allow], secrets: &Secrets) -> spelter::Result<()> {
    let bindings = allow.iter().filter_map(|entry| match entry {
        Allow::Binding(allowed) => Some((
            allowed.name.clone(),
            serde_json::to_value(&allowed.binding).unwrap_or_default(),
        )),
        Allow::Delivery(_) => None,
    });
    let secrets = secrets.keys().map(|name| {
        (
            name.clone(),
            serde_json::json!({"type": crate::values::SECRET_TEXT}),
        )
    });
    check_names(bindings.chain(secrets))
}

/// [`check_names`] for what a program declares for a Worker, as far as it
/// knows each binding while it runs: a secret by its source, and a value a
/// deploy supplies as `null`.
#[cfg(not(spelter_function))]
pub(crate) fn check_known(
    allow: &std::collections::BTreeMap<String, Vec<serde_json::Value>>,
) -> spelter::Result<()> {
    check_names(allow.values().flatten().filter_map(|statement| {
        let name = statement.get("name")?.as_str()?.to_owned();
        let mut what = statement.clone();
        what.as_object_mut()?.remove("name");
        if what["type"] == crate::values::SECRET_TEXT {
            // The same secret declared twice is one binding; two sources
            // under one name are not.
            what = serde_json::json!({"type": crate::values::SECRET_TEXT, "source": what["text"]});
        }
        Some((name, what))
    }))
}

/// The secrets a Worker is given, by binding name. Each is uploaded with
/// the Worker as a `secret_text` binding and kept nowhere else.
#[cfg(not(spelter_function))]
pub(crate) type Secrets = std::collections::BTreeMap<String, spelter::Secret<String>>;

/// What a Worker's provider was handed, split: the bindings and triggers
/// to allow, and the secrets to upload with it. A secret binding is taken
/// out before the rest is read, because its text is a secret and nothing
/// else may hold one.
#[cfg(not(spelter_function))]
pub(crate) fn split(
    given: &std::collections::BTreeMap<String, spelter_core::Given<spelter::Hidden>>,
) -> spelter::Result<(Vec<Allow>, Secrets)> {
    use spelter_core::Tree;
    let mut public = given.clone();
    let mut secrets = Secrets::new();
    for (field, entry) in &mut public {
        let Tree::List(items) = &mut entry.allow else {
            continue;
        };
        let mut kept = Vec::new();
        for item in std::mem::take(items) {
            let secret = match &item {
                Tree::Map(binding) => {
                    binding.get("type") == Some(&Tree::String(crate::values::SECRET_TEXT.into()))
                }
                _ => false,
            };
            if !secret {
                kept.push(item);
                continue;
            }
            let Tree::Map(mut binding) = item else {
                unreachable!("checked above")
            };
            let name = match binding.remove("name") {
                Some(Tree::String(name)) => name,
                _ => {
                    return Err(spelter::Error::invalid(format!(
                        "the secret binding of `{field}` has no name"
                    )));
                }
            };
            let text = match binding.remove("text") {
                Some(Tree::Leaf(hidden)) => match hidden.into_exposed() {
                    serde_json::Value::String(text) => spelter::Secret::new(text),
                    _ => {
                        return Err(spelter::Error::invalid(format!(
                            "the secret {name} is not text"
                        )));
                    }
                },
                _ => {
                    // Its text must reach the provider as a secret, so that
                    // nothing on the way could have printed or stored it.
                    return Err(spelter::Error::invalid(format!(
                        "the secret binding {name} was handed a value that is not a secret"
                    )));
                }
            };
            binding.remove("type");
            if let Some(extra) = binding.keys().next() {
                return Err(spelter::Error::invalid(format!(
                    "the secret binding {name} has an unexpected field {extra:?}"
                )));
            }
            if let Some(previous) = secrets.insert(name.clone(), text.clone())
                && previous.expose() != text.expose()
            {
                return Err(spelter::Error::invalid(format!(
                    "two capabilities need the binding {name} for different secrets; rename one of the declarations"
                )));
            }
        }
        *items = kept;
    }
    let (allow, _) = spelter::allowed::<crate::worker::Worker>(&public)?;
    check_given(&allow, &secrets)?;
    Ok((allow, secrets))
}

/// The binding name for a declaration called `name`: `ReceiptsArchive`
/// becomes `RECEIPTS_ARCHIVE`, by the rule every host names what a
/// program declared.
pub(crate) fn binding_name(name: &str) -> String {
    spelter::host_name(name)
}

/// The binding name of a declaration type: its `declare!` name, or the
/// last segment of its Rust path when it has none.
pub(crate) fn binding_name_of<D: spelter::Declare>() -> String {
    binding_name(declared_name::<D>())
}

/// The name a declaration type was given: `Notes` for
/// `declare! { pub Notes: ... }`, or the last segment of its Rust path.
pub(crate) fn declared_name<D: spelter::Declare>() -> &'static str {
    if D::NAME.is_empty() {
        let full = std::any::type_name::<D>();
        let base = full.split('<').next().unwrap_or(full);
        base.rsplit("::").next().unwrap_or(base)
    } else {
        D::NAME
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        let consumer: Allow = serde_json::from_value(
            json!({"type":"queue_consumer","queue_name":"jobs","handler":"JOBS"}),
        )
        .unwrap();
        assert!(matches!(consumer, Allow::Delivery(_)));
        // How the queue is delivered is the consumer's, never the Worker's.
        assert!(
            serde_json::from_value::<Delivery>(
                json!({"type":"queue_consumer","queue_name":"jobs","handler":"JOBS","batch_size":5})
            )
            .is_err()
        );
    }
}
