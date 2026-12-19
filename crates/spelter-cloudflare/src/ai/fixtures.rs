//! Recorded Workers AI, AI Search and Vectorize calls: what answers in
//! local development, where nothing reaches the account, and in a
//! handler's native test.
//!
//! In local development the data is compiled into the Worker's local
//! entry module only. A deployed module has neither that entry nor a path
//! to the developer's fixtures.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spelter::{Error, Result};

/// Recorded calls, in the format of `ai.fixtures.json`.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Fixtures {
    #[serde(default)]
    calls: Vec<Call>,
    #[serde(default)]
    models: Vec<Value>,
    #[serde(default)]
    searches: BTreeMap<String, Vec<SearchCall>>,
    #[serde(default)]
    indexes: BTreeMap<String, Index>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Index {
    dimensions: usize,
    #[serde(default)]
    vectors: Vec<Vector>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Vector {
    id: String,
    values: Vec<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<BTreeMap<String, Value>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Call {
    model: String,
    #[serde(default)]
    gateway: Option<String>,
    input: Value,
    #[serde(flatten)]
    reply: Reply,
}

#[derive(Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "camelCase")]
enum SearchMethod {
    Info,
    Stats,
    Search,
    ChatCompletions,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SearchCall {
    method: SearchMethod,
    #[serde(default)]
    input: Value,
    #[serde(flatten)]
    reply: Reply,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Output(Value),
    Bytes(Vec<u8>),
    Error(String),
}

impl Fixtures {
    /// Read and check a fixture file.
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path)
            .map_err(|e| Error::invalid(format!("cannot read SPELTER_AI_FIXTURES: {e}")))?;
        Self::parse(&bytes)
    }

    /// Parse and check fixtures.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let fixtures: Self = serde_json::from_slice(bytes).map_err(|e| {
            Error::invalid(format!("invalid SPELTER_AI_FIXTURES at line {}, column {}. Each call needs a model or search method and one of output, bytes or error", e.line(), e.column()))
        })?;
        let mut seen = BTreeSet::new();
        for call in &fixtures.calls {
            if call.model.is_empty()
                || !seen.insert((&call.model, &call.gateway, call.input.to_string()))
            {
                return Err(Error::invalid(
                    "empty model or duplicate Workers AI fixture",
                ));
            }
        }
        for calls in fixtures.searches.values() {
            let mut seen = BTreeSet::new();
            for call in calls {
                match call.method {
                    SearchMethod::Info | SearchMethod::Stats if !call.input.is_null() => {
                        return Err(Error::invalid("omit input for AI Search info and stats"));
                    }
                    SearchMethod::Search | SearchMethod::ChatCompletions
                        if call.input.is_null() =>
                    {
                        return Err(Error::invalid(
                            "supply input for AI Search search and chatCompletions",
                        ));
                    }
                    _ => {}
                }
                if !seen.insert((&call.method, call.input.to_string())) {
                    return Err(Error::invalid("duplicate AI Search fixture"));
                }
            }
        }
        for index in fixtures.indexes.values() {
            let mut ids = BTreeSet::new();
            if !(1..=1536).contains(&index.dimensions)
                || index.vectors.iter().any(|v| {
                    v.id.is_empty()
                        || v.id.len() > 64
                        || !ids.insert(&v.id)
                        || v.values.len() != index.dimensions
                        || v.values.iter().any(|x| !x.is_finite())
                        || v.values.iter().all(|&x| x == 0.0)
                })
            {
                return Err(Error::invalid(
                    "invalid Vectorize fixture. Expected unique IDs and nonzero vectors matching the index dimensions",
                ));
            }
        }
        Ok(fixtures)
    }
}

/// The same deep equality the local stand-in uses: objects compare by
/// keys and values, in any order.
fn same(a: &Value, b: &Value) -> bool {
    a == b
}

impl Fixtures {
    /// The recorded reply to `model` called through `gateway` with `input`.
    pub(crate) fn call(&self, model: &str, gateway: Option<&str>, input: &Value) -> Result<Value> {
        let call = self
            .calls
            .iter()
            .find(|c| c.model == model && c.gateway.as_deref() == gateway && same(&c.input, input))
            .ok_or_else(|| {
                Error::msg(format!(
                    "No recorded call for {model} with this input and gateway. Add it to the test fixtures (ai.fixtures.json in the starter)."
                ))
            })?;
        match &call.reply {
            Reply::Output(output) => Ok(output.clone()),
            Reply::Error(message) => Err(Error::msg(message.clone())),
            Reply::Bytes(_) => Err(Error::msg(
                "this call is recorded as a stream, which a native test cannot read",
            )),
        }
    }

    /// The recorded catalog, filtered as Workers AI filters it.
    pub(crate) fn models(&self, filter: &Value) -> Result<Value> {
        let filter = filter.as_object().cloned().unwrap_or_default();
        let supported = ["search", "author", "task", "page", "per_page"];
        if filter.keys().any(|key| !supported.contains(&key.as_str())) {
            return Err(Error::invalid(
                "Unsupported filter for the local Workers AI catalog",
            ));
        }
        let text = |key: &str| filter.get(key).and_then(Value::as_str);
        let matches: Vec<&Value> = self
            .models
            .iter()
            .filter(|m| {
                let name = m["name"].as_str().unwrap_or_default();
                text("search").is_none_or(|s| name.contains(s))
                    && text("author").is_none_or(|a| name.split('/').nth(1) == Some(a))
                    && text("task").is_none_or(|t| m["task"]["name"].as_str() == Some(t))
            })
            .collect();
        let count = filter
            .get("per_page")
            .and_then(Value::as_u64)
            .map_or(matches.len(), |n| n as usize);
        let page = filter
            .get("page")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1) as usize;
        let start = (page - 1) * count;
        Ok(Value::Array(
            matches
                .into_iter()
                .skip(start)
                .take(count)
                .cloned()
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_indexes_are_rejected_before_switching_the_handler() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("indexes.json");
        let valid = serde_json::json!({"id":"item","values":[1,0]});
        for vectors in [
            vec![valid.clone(), valid.clone()],
            vec![serde_json::json!({"id":"x".repeat(65),"values":[1,0]})],
            vec![serde_json::json!({"id":"item","values":[0,0]})],
            vec![serde_json::json!({"id":"item","values":[1]})],
        ] {
            let seed = serde_json::json!({"indexes":{"DOCS":{"dimensions":2,"vectors":vectors}}});
            fs::write(&file, seed.to_string()).unwrap();
            assert!(Fixtures::read(&file).is_err());
        }
    }

    #[test]
    fn search_metadata_has_no_inputs() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("search.json");
        let info = serde_json::json!({"method":"info","output":{"id":"help"}});
        let stats = serde_json::json!({"method":"stats","output":{"completed":3}});
        let parse = |calls: Value| {
            fs::write(
                &file,
                serde_json::json!({"searches":{"A":calls}}).to_string(),
            )
            .unwrap();
            Fixtures::read(&file)
        };
        assert!(parse(serde_json::json!([info, stats])).is_ok());
        assert!(parse(serde_json::json!([info, info])).is_err());
        assert!(parse(serde_json::json!([{"method":"info","input":{},"output":{}}])).is_err());
        assert!(parse(serde_json::json!([{"method":"search","output":{}}])).is_err());
    }

    #[test]
    fn search_fixtures_are_distinct_per_binding_and_method() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("search.json");
        let query = serde_json::json!({"method":"search","input":{"query":"private"},"output":{}});
        let mut chat = query.clone();
        chat["method"] = "chatCompletions".into();
        let mut fixtures = serde_json::json!({
            "searches": {"A":[query,chat],"B":[query]}
        });
        fs::write(&file, fixtures.to_string()).unwrap();
        Fixtures::read(&file).unwrap();
        fixtures["searches"]["A"][1] = query;
        fs::write(&file, fixtures.to_string()).unwrap();
        assert!(Fixtures::read(&file).is_err());
    }

    #[test]
    fn fixtures_require_an_unambiguous_reply_without_echoing_prompts() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("calls.json");
        let call = r#"{"model":"test","input":{"prompt":"private"},"output":{"response":"ok"}}"#;
        fs::write(&file, format!(r#"{{"calls":[{call}]}}"#)).unwrap();
        let fixtures = Fixtures::read(&file).unwrap();
        let error = fixtures
            .call("missing", None, &Value::from("private"))
            .unwrap_err();
        assert!(error.message().contains("missing") && !error.message().contains("private"));
        assert_eq!(
            serde_json::to_value(fixtures).unwrap()["calls"][0]["output"]["response"],
            "ok"
        );
        for bad in [
            format!("{call},{call}"),
            call.replace("\"output\":", "\"error\":\"oops\",\"output\":"),
            call.replace("\"output\"", "\"private\""),
        ] {
            fs::write(&file, format!(r#"{{"calls":[{bad}]}}"#)).unwrap();
            let Err(error) = Fixtures::read(&file) else {
                panic!("invalid fixture accepted")
            };
            assert!(!error.to_string().contains("private"));
        }
    }
}
