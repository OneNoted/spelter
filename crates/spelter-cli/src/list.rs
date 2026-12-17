use std::num::NonZeroUsize;

use serde_json::Value;

#[derive(clap::Args)]
pub struct ListArgs {
    pub kind: String,
    #[arg(long)]
    pub provider: Option<String>,
    /// Match a public field or JSON pointer, e.g. --where /tags/team=notes. Repeat to require all.
    #[arg(long = "where", value_name = "FIELD=VALUE", value_parser = filter)]
    pub filters: Vec<Filter>,
    /// Show at most this many matches after listing the provider's objects.
    #[arg(long)]
    pub limit: Option<NonZeroUsize>,
}

#[derive(Clone)]
pub struct Filter {
    field: String,
    expected: String,
    scalar: Option<Value>,
}

fn filter(input: &str) -> std::result::Result<Filter, &'static str> {
    let (field, expected) = input
        .split_once('=')
        .filter(|(k, _)| !k.is_empty())
        .ok_or("expected FIELD=VALUE or /nested/field=VALUE")?;
    Ok(Filter {
        field: field.into(),
        expected: expected.into(),
        scalar: serde_json::from_str(expected)
            .ok()
            .filter(|v: &Value| v.is_number() || v.is_boolean() || v.is_null()),
    })
}

impl Filter {
    pub fn matches(&self, object: &Value) -> bool {
        let value = if self.field.starts_with('/') {
            object.pointer(&self.field)
        } else {
            object.get(&self.field)
        };
        match value {
            Some(Value::String(s)) => s == &self.expected,
            Some(v) => self.scalar.as_ref() == Some(v),
            None => false,
        }
    }
}

#[test]
fn match_public_scalars_without_confusing_null_with_absence() {
    let item = serde_json::json!({"key": "x=y", "tags": {"a/b":true}, "v":[22, null]});
    for expr in ["key=x=y", "/tags/a~1b=true", "/v/0=22", "/v/1=null"] {
        assert!(filter(expr).unwrap().matches(&item));
    }
    for expr in ["missing=null", "/v/2=null", "v=[22,null]", "key=x"] {
        assert!(!filter(expr).unwrap().matches(&item));
    }
    assert!(filter("=bad").is_err());
}
