use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Deserialize)]
struct Record {
    id: String,
    created_at: Option<String>,
    embedding_model: Option<String>,
    source: Option<String>,
    source_params: Option<Pages>,
    sync_interval: Option<u32>,
    chunk_size: Option<u32>,
    chunk_overlap: Option<u32>,
    index_method: Option<Value>,
    custom_metadata: Option<Vec<Value>>,
    reranking: Option<bool>,
    account_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[doc(hidden)]
pub struct Pages {
    #[serde(default)]
    include_items: Option<Vec<String>>,
    #[serde(default)]
    exclude_items: Option<Vec<String>>,
}

#[spelter::attrs]
#[serde(from = "Record")]
pub struct SearchInstanceAttrs {
    #[doc(hidden)]
    pub id: String,
    /// The name a binding uses.
    pub name: String,
    /// `None` in local development.
    pub created_at: Option<String>,
    pub embedding_model: Option<String>,
    /// The website's address.
    pub source: Option<String>,
    #[doc(hidden)]
    pub source_params: Option<Pages>,
    pub sync_interval: Option<u32>,
    pub chunk_size: Option<u32>,
    pub chunk_overlap: Option<u32>,
    #[doc(hidden)]
    pub index_method: Option<Value>,
    #[doc(hidden)]
    pub custom_metadata: Option<Vec<Value>>,
    pub reranking: Option<bool>,
    /// `None` in local development.
    pub account_id: Option<String>,
}

impl From<Record> for SearchInstanceAttrs {
    fn from(record: Record) -> Self {
        let listed = |items: Option<Vec<String>>| Some(items.unwrap_or_default());
        SearchInstanceAttrs {
            name: record.id.clone(),
            id: record.id,
            created_at: record.created_at,
            embedding_model: record.embedding_model,
            source: record.source,
            source_params: record.source_params.map(|pages| Pages {
                include_items: listed(pages.include_items),
                exclude_items: listed(pages.exclude_items),
            }),
            sync_interval: record.sync_interval,
            chunk_size: record.chunk_size,
            chunk_overlap: record.chunk_overlap,
            index_method: record.index_method,
            custom_metadata: record.custom_metadata,
            reranking: record.reranking,
            account_id: record.account_id,
        }
    }
}

/// What a search compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexBy {
    Meaning,
    Words,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    Text,
    Number,
    Boolean,
    Datetime,
}

/// An [AI Search](https://developers.cloudflare.com/ai-search/) instance in the
/// account's default namespace: files, the index over them and a search.
///
/// Its files are the pages of a [`website`](SearchInstance::website), what a
/// Worker uploads through [`Files`](super::Files), or both. An instance that
/// reads a bucket or a database needs a service token, which only a person can
/// make. Make such an instance in the dashboard and look it up with
/// `cx.lookup` and its [`name`](SearchInstance::name).
///
/// Deleting or replacing it deletes its index and every uploaded file.
#[spelter::resource("Cloudflare.AiSearch.Instance", attrs = SearchInstanceAttrs, provider = crate::Cloudflare)]
pub struct SearchInstance {
    /// Generated from the stack, stage and ID if omitted.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Index the pages in this site's sitemap, such as `docs.example.com`. The
    /// domain has to be on the same account. Changing it replaces the instance.
    #[prop(immutable)]
    pub website: Option<String>,
    /// Only pages whose whole address matches one of [these patterns](https://developers.cloudflare.com/ai-search/configuration/data-source/website/),
    /// such as `["**/blog/**"]`.
    pub include: Vec<String>,
    /// No page whose whole address matches one of these patterns.
    pub exclude: Vec<String>,
    /// Seconds between two reads of the website: 900, 1800, 3600, 7200, 14400,
    /// 21600, 43200, or 86400 if omitted.
    pub sync_interval: Option<u32>,
    /// Tokens in one passage, from 64. Files indexed before keep theirs.
    /// Cloudflare keeps the last one it was given, so once set it can be
    /// changed but not left out.
    pub chunk_size: Option<u32>,
    /// How much of a passage the next one repeats, in percent up to 30. Like
    /// `chunk_size`, it cannot be left out again.
    pub chunk_overlap: Option<u32>,
    /// Both if omitted.
    pub index_by: Option<IndexBy>,
    /// Up to five fields a file can carry and a search can filter by, such as
    /// `[("team", FieldType::Text)]`. Changing them indexes every file again.
    pub metadata: BTreeMap<String, FieldType>,
    /// Have a second model put the passages in order.
    pub reranking: Option<bool>,
    /// Cloudflare's own choice if omitted. Changing it replaces the instance, and
    /// so does naming the model that Cloudflare had chosen.
    #[prop(immutable)]
    pub embedding_model: Option<String>,
}

#[cfg(not(spelter_function))]
mod deploy {
    use serde_json::{Map, Value, json};

    use super::{SearchInstance, SearchInstanceProps};
    use crate::remote::plain::{Plain, Update};

    const INTERVALS: [u32; 8] = [900, 1800, 3600, 7200, 14400, 21600, 43200, 86400];
    const RESERVED: [&str; 4] = ["timestamp", "folder", "filename", "file"];

    fn spelled(name: &str) -> bool {
        let part = |part: &str| {
            let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
            !part.is_empty() && part.bytes().all(plain)
        };
        name.len() <= 64 && name.split('-').all(part)
    }

    fn site(address: &str) -> &str {
        let address = address.strip_prefix("https://").unwrap_or(address);
        address.trim_end_matches('/')
    }

    impl Plain for SearchInstance {
        const KIND: &'static str = "ai-search";
        const PATH: &'static str = "ai-search/namespaces/default/instances";
        const ID: &'static str = "id";
        const LONGEST: usize = 64;
        const HOLDS: Option<&'static str> = Some("its index and every file uploaded to it");
        const UPDATE: Update = Update::PutSome;
        const MISSING: Option<(u16, u64)> = Some((404, 7002));
        const KEYED: bool = true;
        const READ_LATE: bool = true;
        const IN_USE: Option<(u64, &'static str)> =
            Some((7104, "Cloudflare is still changing it. Try again"));
        const SHARED: bool = true;
        const FIXED: &'static [&'static str] = &["id", "type", "source"];
        const KEPT: &'static [&'static str] = &["chunk_size", "chunk_overlap"];
        const SETS: &'static [&'static str] = &["custom_metadata"];

        fn note_on(changed: &dyn Fn(&str) -> bool) -> Option<&'static str> {
            if changed("metadata") {
                return Some(
                    "Cloudflare indexes every file again for other metadata fields, and bills it",
                );
            }
            (changed("chunk_size") || changed("chunk_overlap"))
                .then_some("files that are indexed already keep their passages until they change")
        }

        fn check(props: &SearchInstanceProps) -> Option<String> {
            if let Some(name) = props.name.as_ref().filter(|name| !spelled(name)) {
                return Some(format!(
                    "the name {name:?} is not one Cloudflare takes: write up to 64 lowercase letters, digits and '_', with single '-' between them"
                ));
            }
            let picks = !props.include.is_empty() || !props.exclude.is_empty();
            if props.website.is_none() && (picks || props.sync_interval.is_some()) {
                return Some("include, exclude and sync_interval are about the pages of a website. Give it a .website(…)".to_owned());
            }
            if let Some(seconds) = props.sync_interval.filter(|s| !INTERVALS.contains(s)) {
                return Some(format!(
                    "Cloudflare does not read a website every {seconds} seconds, only every {INTERVALS:?}"
                ));
            }
            if props.chunk_size.is_some_and(|tokens| tokens < 64)
                || props.chunk_overlap.is_some_and(|percent| percent > 30)
            {
                return Some("a passage has at least 64 tokens and repeats at most 30 percent of the one before".to_owned());
            }
            let fields = props.metadata.keys();
            let taken =
                |name: &&String| name.to_lowercase() != **name || RESERVED.contains(&name.as_str());
            if let Some(name) = fields.clone().find(taken) {
                return Some(format!(
                    "the metadata field {name:?} needs another name: in lowercase, and none of {RESERVED:?}"
                ));
            }
            (fields.count() > 5).then(|| "an instance has at most five metadata fields".to_owned())
        }

        fn absent() -> Map<String, Value> {
            let fields = [
                ("custom_metadata", json!([])),
                ("reranking", json!(false)),
                ("index_method", json!({ "vector": true, "keyword": true })),
            ];
            fields
                .map(|(field, value)| (field.to_owned(), value))
                .into_iter()
                .collect()
        }

        fn shaped(body: &mut Map<String, Value>) {
            if let Some(name) = body.remove("name") {
                body.insert("id".into(), name);
            }
            if let Some(Value::Object(fields)) = body.remove("metadata") {
                let fields = fields.into_iter();
                let fields =
                    fields.map(|(name, kind)| json!({ "field_name": name, "data_type": kind }));
                body.insert("custom_metadata".into(), fields.collect());
            }
            if let Some(Value::String(by)) = body.remove("index_by") {
                let method = json!({ "vector": by != "words", "keyword": by != "meaning" });
                body.insert("index_method".into(), method);
            }
            let (include, exclude) = (body.remove("include"), body.remove("exclude"));
            if let Some(Value::String(website)) = body.remove("website") {
                let source = format!("https://{}", site(&website));
                let list = |of: Option<Value>| of.unwrap_or_else(|| json!([]));
                let pages =
                    json!({ "include_items": list(include), "exclude_items": list(exclude) });
                body.insert("type".into(), json!("web-crawler"));
                body.insert("source".into(), json!(source));
                body.insert("source_params".into(), pages);
                let interval = body.entry("sync_interval").or_insert(Value::Null);
                if interval.is_null() {
                    *interval = json!(86400);
                }
            }
        }

        fn read_back(body: &mut Map<String, Value>) {
            for prop in ["website", "include", "exclude", "metadata", "index_by"] {
                body.remove(prop);
            }
            if let Some(Value::String(source)) = body.get_mut("source") {
                *source = site(source).to_owned();
            }
            if let Some(pages) = body.get_mut("source_params") {
                let list = |field: &str| match &pages[field] {
                    Value::Array(items) => json!(items),
                    _ => json!([]),
                };
                *pages = json!([list("include_items"), list("exclude_items")]);
            }
        }

        fn refusal(code: u64, _: &str) -> Option<String> {
            match code {
                7103 => {
                    Some("the domain of its .website(…) has to be on the same account".to_owned())
                }
                7022 => Some("the account already has an instance of that name".to_owned()),
                7124 => Some("Cloudflare is still deleting another of that name".to_owned()),
                _ => None,
            }
        }

        fn passes(code: u64, _: &str) -> bool {
            matches!(code, 7022 | 7124)
        }
    }
}
