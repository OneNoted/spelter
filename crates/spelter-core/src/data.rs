use std::fmt;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::Result;
use crate::tree::{Marked, Tree, from_tree};

/// A fully resolved value. Parts of it may be secret.
pub type Data = Tree<Hidden>;

/// The newtype struct name a type deserializes under to be handed a secret.
pub const SECRET_MARKER: &str = "$spelter::Secret";

/// A secret value inside [`Data`]. It does not print.
#[derive(Clone, PartialEq)]
pub struct Hidden(Value);

impl Hidden {
    pub fn new(value: Value) -> Self {
        Hidden(value)
    }

    /// Do not print or store the result.
    pub fn expose(&self) -> &Value {
        &self.0
    }

    /// Do not print or store the result.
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
    /// A field typed as a secret is handed the secret. Any other field that
    /// meets one fails.
    pub fn into_typed<T: DeserializeOwned>(self) -> Result<T> {
        from_tree(self)
    }

    /// Every secret exposed. Do not print or store the result.
    pub fn expose(&self) -> Value {
        self.json_with(&|hidden| Some(hidden.expose().clone()))
            .unwrap()
    }

    /// Every secret reads `<secret>`.
    pub fn redacted(&self) -> Value {
        self.json_with(&|_| Some(Value::from("<secret>"))).unwrap()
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
