use serde::{Deserialize, Serialize};
use spelter::Input;

/// One binding of a Worker, as its upload metadata names it. It carries
/// identifiers and public text only. A [Secrets Store reference](https://developers.cloudflare.com/secrets-store/integrations/workers/#2-bind-an-account-secret-to-your-worker) names the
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
    MtlsCertificate {
        certificate_id: String,
        #[serde(default, skip_serializing)]
        certificate_name: Option<String>,
    },
    Service {
        service: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entrypoint: Option<String>,
    },
    SecretsStoreSecret {
        store_id: String,
        secret_name: String,
    },
    Hyperdrive {
        id: String,
    },
    VpcService {
        service_id: String,
    },
    Flagship {
        app_id: String,
    },
    /// Cloudflare signs the Worker's requests with what this [exchanges the
    /// Worker's identity](https://developers.cloudflare.com/workers/configuration/federated-credentials/) for.
    FederatedCredential {
        provider: String,
        role_arn: String,
        region: String,
    },
    DurableObjectNamespace {
        class_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        script_name: Option<String>,
    },
    VersionMetadata {},
    Media {},
    WorkerLoader {},
    Images {},
    Browser {},
    Assets {},
    Ratelimit {
        namespace_id: String,
        simple: RateLimit,
    },
    AnalyticsEngine {
        dataset: String,
    },
    Workflow {
        workflow_name: String,
        class_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        script_name: Option<String>,
    },
}

/// A rate limiter's limit, as its binding gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    pub limit: u32,
    pub period: u32,
}

/// A binding under a name, as a capability asks a Worker to be given it.
///
/// The name is the key the running code finds it under. Capabilities name a
/// binding after the declaration it reaches, so `kv::Store<Notes>` is `NOTES`,
/// and two fields reaching the same thing share one binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowed {
    pub name: String,
    #[serde(flatten)]
    pub binding: Binding,
}

/// What a Worker's trigger asks for beside its bindings. Cloudflare delivers a
/// queue's batches to the Worker and names the queue in each batch by its
/// [name](https://developers.cloudflare.com/queues/configuration/javascript-apis/#messagebatch).
/// Delivery belongs to the consumer, a resource of its own, so changing it
/// changes only the consumer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Delivery {
    QueueConsumer {
        queue_name: String,
        handler: String,
    },
    /// The script that is handed this Worker's events.
    TailConsumer {
        service: String,
    },
}

#[cfg_attr(all(spelter_function, not(target_arch = "wasm32")), allow(dead_code))]
pub(crate) const QUEUES_VAR: &str = "SPELTER_QUEUES";

pub(crate) const BUILD_VAR: &str = "SPELTER_BUILD";

/// Lists the hosted classes whose containers the deploy opened the internet
/// to.
#[cfg_attr(all(spelter_function, not(target_arch = "wasm32")), allow(dead_code))]
pub(crate) const ONLINE_VAR: &str = "SPELTER_ONLINE";

/// The steps each hosted class's objects can have run, for the next deploy to
/// read from the live version.
#[cfg(not(spelter_function))]
pub(crate) const SCHEMAS_VAR: &str = "SPELTER_SCHEMAS";

#[cfg(not(spelter_function))]
pub(crate) fn queue_handlers(deliveries: &[Delivery]) -> Option<String> {
    let map: std::collections::BTreeMap<&str, &str> = deliveries
        .iter()
        .filter_map(|delivery| match delivery {
            Delivery::QueueConsumer {
                queue_name,
                handler,
            } => Some((queue_name.as_str(), handler.as_str())),
            Delivery::TailConsumer { .. } => None,
        })
        .collect();
    (!map.is_empty()).then(|| serde_json::to_string(&map).unwrap_or_default())
}

#[cfg(not(spelter_function))]
pub(crate) fn tail_consumers(deliveries: &[Delivery]) -> Vec<&str> {
    let mut consumers: Vec<&str> = deliveries
        .iter()
        .filter_map(|delivery| match delivery {
            Delivery::TailConsumer { service } => Some(service.as_str()),
            Delivery::QueueConsumer { .. } => None,
        })
        .collect();
    consumers.sort_unstable();
    consumers
}

/// What a capability or a trigger asks of a Worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Allow {
    Binding(Allowed),
    Delivery(Delivery),
    After(After),
}

/// What must be there before the Worker's code is, such as a policy in another
/// cloud. Nothing the Worker may do follows from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct After {
    pub after: String,
}

impl Allow {
    /// Ask for a binding of this type, with fields that may be outputs.
    pub fn binding<'a>(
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

    /// Upload the Worker once the resource with this name is there. It permits
    /// nothing.
    pub fn after(name: impl Into<Input<String>>) -> Input<Allow> {
        Input::fields([("after", name.into().erase())])
    }
}

#[cfg(not(spelter_function))]
pub(crate) const PROVIDER_NAMES: [&str; 6] = [
    "SPELTER_FUNCTION",
    "SPELTER_STAGE",
    QUEUES_VAR,
    BUILD_VAR,
    ONLINE_VAR,
    SCHEMAS_VAR,
];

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

#[cfg(not(spelter_function))]
pub(crate) fn check_given(allow: &[Allow], secrets: &Secrets) -> spelter::Result<()> {
    let bindings = allow.iter().filter_map(|entry| match entry {
        Allow::Binding(allowed) => Some((
            allowed.name.clone(),
            serde_json::to_value(&allowed.binding).unwrap_or_default(),
        )),
        Allow::Delivery(_) | Allow::After(_) => None,
    });
    let secrets = secrets.keys().map(|name| {
        (
            name.clone(),
            serde_json::json!({"type": crate::values::SECRET_TEXT}),
        )
    });
    check_names(bindings.chain(secrets))
}

#[cfg(not(spelter_function))]
pub(crate) fn check_known(
    allow: &std::collections::BTreeMap<String, Vec<serde_json::Value>>,
) -> spelter::Result<()> {
    check_names(allow.values().flatten().filter_map(|statement| {
        let name = statement.get("name")?.as_str()?.to_owned();
        let mut what = statement.clone();
        what.as_object_mut()?.remove("name");
        if what["type"] == crate::values::SECRET_TEXT {
            what = serde_json::json!({"type": crate::values::SECRET_TEXT, "source": what["text"]});
        }
        Some((name, what))
    }))
}

#[cfg(not(spelter_function))]
pub(crate) type Secrets = std::collections::BTreeMap<String, spelter::Secret<String>>;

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

pub(crate) fn object(
    env: &crate::worker::Env,
    name: &str,
    what: &str,
) -> spelter::Result<wasm_bindgen::JsValue> {
    ::worker::js_sys::Reflect::get(env, &name.into())
        .ok()
        .filter(wasm_bindgen::JsValue::is_object)
        .ok_or_else(|| {
            spelter::Error::invalid(format!("the binding {name} is missing: expected {what}"))
        })
}

pub(crate) fn binding_name(name: &str) -> String {
    spelter::host_name(name)
}

/// The name a binding for the declaration `D` starts with: `BIG_PHOTOS` for
/// `BigPhotos`.
pub fn binding_name_of<D: spelter::Declare>() -> String {
    binding_name(declared_name::<D>())
}

/// The name of the declaration `D`, such as `BigPhotos`.
pub fn declared_name<D: spelter::Declare>() -> &'static str {
    if D::NAME.is_empty() {
        base_name(std::any::type_name::<D>())
    } else {
        D::NAME
    }
}

pub(crate) fn hash(parts: [&str; 3]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in parts.join("\0").bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

pub(crate) fn base_name(path: &str) -> &str {
    let base = path.split('<').next().unwrap_or(path);
    base.rsplit("::").next().unwrap_or(base)
}

pub(crate) fn claim(
    cx: &spelter::Scope,
    what: &str,
    name: &str,
    by: &'static str,
) -> spelter::Result<()> {
    claimed([what, cx.stack(), cx.stage(), name], by)
}

fn claimed(key: [&str; 4], by: &'static str) -> spelter::Result<()> {
    static CLAIMED: std::sync::Mutex<std::collections::BTreeMap<[String; 4], &'static str>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let mut claimed = CLAIMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let first = *claimed.entry(key.map(str::to_owned)).or_insert(by);
    if first == by {
        return Ok(());
    }
    let [what, _, stage, name] = key;
    Err(spelter::Error::invalid(format!(
        "the {what} {first} and {by} both take {name} in the stage {stage}, so they would share it; rename one of the types"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn two_types_cannot_take_one_name_in_a_stage() {
        let key = |stage| ["rate limiters", "web", stage, "the namespace 7"];
        assert!(claimed(key("prod"), "app::Logins").is_ok());
        assert!(claimed(key("prod"), "app::Logins").is_ok());
        assert!(claimed(key("dev"), "app::Signups").is_ok());
        assert_eq!(
            claimed(key("prod"), "app::Signups")
                .unwrap_err()
                .to_string(),
            "the rate limiters app::Logins and app::Signups both take the namespace 7 in the stage prod, so they would share it; rename one of the types"
        );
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
        let consumer: Allow = serde_json::from_value(
            json!({"type":"queue_consumer","queue_name":"jobs","handler":"JOBS"}),
        )
        .unwrap();
        assert!(matches!(consumer, Allow::Delivery(_)));
        assert!(
            serde_json::from_value::<Delivery>(
                json!({"type":"queue_consumer","queue_name":"jobs","handler":"JOBS","batch_size":5})
            )
            .is_err()
        );
    }
}
