use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spelter::{Error, Result};

/// This data is compiled into a local entry module only. A deployment has
/// neither this module nor a path to the developer's fixtures.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Fixtures {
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
    fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path)
            .map_err(|e| Error::invalid(format!("cannot read SPELTER_AI_FIXTURES: {e}")))?;
        let fixtures: Self = serde_json::from_slice(&bytes).map_err(|e| {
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

pub(super) fn install(dir: &Path, bindings: &super::Dev, path: Option<&Path>) -> Result<()> {
    let fixtures = path.map(Fixtures::read).transpose()?.unwrap_or_default();
    // Parse fixture data as JSON at runtime. Even "__proto__" is data.
    let source = format!(
        "const bindings = {};\nconst fixtures = JSON.parse({});\n{}",
        serde_json::to_string(bindings)?,
        serde_json::to_string(&serde_json::to_string(&fixtures)?)?,
        include_str!("ai.mjs")
    );
    fs::rename(dir.join("index.js"), dir.join("handler.js"))?;
    fs::write(dir.join("index.js"), source)?;
    Ok(())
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
