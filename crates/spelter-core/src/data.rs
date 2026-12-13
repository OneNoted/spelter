//! Resolved values: JSON in which some parts are secret.

use std::fmt;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::Result;
use crate::tree::{Marked, Tree, from_tree};

/// A value with nothing left to fill in: what a provider is handed and what
/// a function is wired with. Parts of it may be secret.
pub type Data = Tree<Hidden>;

/// The newtype struct name a type deserializes under to be handed a secret.
pub const SECRET_MARKER: &str = "$spelter::Secret";

/// A secret value inside [`Data`]. It does not print.
#[derive(Clone, PartialEq)]
pub struct Hidden(Value);

impl Hidden {
    /// Mark a value as secret.
    pub fn new(value: Value) -> Self {
        Hidden(value)
    }

    /// The value. Do not print or store it.
    pub fn expose(&self) -> &Value {
        &self.0
    }

    /// The value, by ownership. Do not print or store it.
    pub fn into_exposed(self) -> Value {
        self.0
    }
}

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<secret>")
    }
}

impl Marked for Hidden {
    const MARKER: &'static str = SECRET_MARKER;
    const ACCEPTS_PLAIN: bool = true;
    const MISPLACED: &'static str = "a secret was passed where an ordinary value is expected";

    fn reveal(self) -> Value {
        self.0
    }
}

impl Data {
    /// Build a `T` from the data. A field typed as a secret is handed the
    /// secret; any other field that meets one fails.
    pub fn into_typed<T: DeserializeOwned>(self) -> Result<T> {
        from_tree(self)
    }

    /// The data with every secret exposed. Do not print or store it.
    pub fn expose(&self) -> Value {
        match self {
            Tree::Leaf(hidden) => hidden.expose().clone(),
            Tree::List(items) => Value::Array(items.iter().map(Data::expose).collect()),
            Tree::Map(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), value.expose()))
                    .collect(),
            ),
            Tree::Null => Value::Null,
            Tree::Bool(value) => Value::Bool(*value),
            Tree::Number(value) => Value::Number(value.clone()),
            Tree::String(value) => Value::String(value.clone()),
        }
    }

    /// The data as JSON that is safe to print: every secret reads
    /// `<secret>`.
    pub fn redacted(&self) -> Value {
        match self
            .map_leaves(&mut |_| Tree::<Hidden>::from("<secret>"))
            .as_plain()
        {
            Some(json) => json,
            None => Value::Null,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    #[test]
    fn a_secret_does_not_print_and_is_redacted() {
        let data: Data = Tree::Map(BTreeMap::from([
            ("name".to_string(), Tree::from("main")),
            (
                "token".to_string(),
                Tree::Leaf(Hidden::new(json!("hunter2"))),
            ),
        ]));
        assert!(!format!("{data:?}").contains("hunter2"));
        assert_eq!(
            data.redacted(),
            json!({ "name": "main", "token": "<secret>" })
        );
        assert_eq!(data.expose(), json!({ "name": "main", "token": "hunter2" }));
    }
}
