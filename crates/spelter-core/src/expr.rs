//! Expressions: values in a stack document that are not known yet.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::tree::{Tree, Written};

/// A value in a stack document: JSON in which some places are filled in
/// when the stack is planned or deployed.
pub type Expr = Tree<Hole>;

/// A place in an [`Expr`] that is filled in later.
#[derive(Clone, Debug, PartialEq)]
pub enum Hole {
    /// An attribute of another resource. Written `{"$ref": ["Notes", "name"]}`.
    Ref(Ref),
    /// A read-only reference to another deployed stage.
    External(External),
    /// The parts, each turned into text, joined. Written `{"$concat": [...]}`.
    Concat(Vec<Expr>),
    /// A function in the program applied to arguments. Written
    /// `{"$call": {"closure": 0, "args": [...]}}`.
    Call(Call),
    /// A secret. The document names it and never holds it. Written
    /// `{"$secret": "NAME"}` or `{"$secret": {"held": 0}}`.
    Secret(SecretRef),
}

/// A value exported by a different stack or stage.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct External {
    /// Owning stack.
    pub stack: String,
    /// Owning stage.
    pub stage: String,
    /// Value to read from the owner.
    pub source: Source,
}

/// The value selected by an external reference.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Source {
    /// A named stack output.
    Output(String),
    /// A managed resource's confirmed attributes.
    Resource {
        /// Full logical ID.
        id: String,
        /// Expected resource type.
        kind: String,
    },
}

/// An attribute of a resource in the same document.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct Ref {
    /// The ID of the resource.
    pub resource: String,
    /// The path into its attributes. Empty means all of them.
    pub path: Vec<String>,
}

/// A function the program keeps, and what to apply it to.
///
/// The engine asks the program for the result once every argument is
/// known. The function must give the same result for the same arguments:
/// state stores the result, never the function.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    /// Which function, by the number the program gave it.
    pub closure: u32,
    /// What to apply it to.
    pub args: Vec<Expr>,
}

/// Where a secret's value comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretRef {
    /// Read under this name from the environment of whoever deploys.
    Named(String),
    /// Held by the program under this number.
    Held(u32),
}

/// One named secret requested at a JSON pointer in a public input tree.
/// It contains an identifier, never the material or its fingerprint.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretUse {
    pub name: String,
    pub pointer: String,
}

impl Expr {
    /// Visit every source, including nested expressions, with the pointer
    /// into which its value flows. A computed input cannot be reconstructed
    /// by simply replacing the value at that pointer.
    pub fn visit_sources(&self, mut source: impl FnMut(&Hole, &str, bool)) {
        fn walk(
            expr: &Expr,
            pointer: &str,
            computed: bool,
            source: &mut impl FnMut(&Hole, &str, bool),
        ) {
            match expr {
                Tree::Map(map) => {
                    for (key, child) in map {
                        let key = key.replace('~', "~0").replace('/', "~1");
                        walk(child, &format!("{pointer}/{key}"), computed, source);
                    }
                }
                Tree::List(list) => {
                    for (i, child) in list.iter().enumerate() {
                        walk(child, &format!("{pointer}/{i}"), computed, source);
                    }
                }
                Tree::Leaf(Hole::Concat(args) | Hole::Call(Call { args, .. })) => {
                    for arg in args {
                        walk(arg, pointer, true, source);
                    }
                }
                Tree::Leaf(hole) => source(hole, pointer, computed),
                _ => {}
            }
        }
        walk(self, "", false, &mut source);
    }

    /// The public names and input paths of every named secret in this tree.
    pub fn named_secrets(&self) -> BTreeSet<SecretUse> {
        let mut uses = BTreeSet::new();
        self.visit_sources(|source, pointer, _| {
            if let Hole::Secret(SecretRef::Named(name)) = source {
                uses.insert(SecretUse {
                    name: name.clone(),
                    pointer: pointer.to_string(),
                });
            }
        });
        uses
    }

    /// Where a secret is joined to other text, the text a reviewer may
    /// see, by the JSON pointer it flows into: `Bearer <secret TOKEN>` for
    /// `interpolate!("Bearer {}", ...)`. A named secret reads `<secret
    /// NAME>`, a held one `<secret>`, an attribute `<Resource.path>`, and
    /// what a function of the program computes `<computed>`. Never a value.
    pub fn joined_secrets(&self) -> BTreeMap<String, String> {
        fn holds_secret(expr: &Expr) -> bool {
            let mut found = false;
            expr.leaves(&mut |hole| {
                found |= matches!(hole, Hole::Secret(_));
                if let Hole::Concat(parts) | Hole::Call(Call { args: parts, .. }) = hole {
                    found |= parts.iter().any(holds_secret);
                }
            });
            found
        }
        fn text(expr: &Expr) -> String {
            match expr {
                Tree::Null => "null".to_owned(),
                Tree::Bool(value) => value.to_string(),
                Tree::Number(value) => value.to_string(),
                Tree::String(value) => value.clone(),
                Tree::Leaf(Hole::Secret(SecretRef::Named(name))) => format!("<secret {name}>"),
                Tree::Leaf(Hole::Secret(SecretRef::Held(_))) => "<secret>".to_owned(),
                Tree::Leaf(Hole::Ref(Ref { resource, path })) => {
                    format!(
                        "<{}>",
                        [resource.as_str()]
                            .into_iter()
                            .chain(path.iter().map(String::as_str))
                            .collect::<Vec<_>>()
                            .join(".")
                    )
                }
                Tree::Leaf(Hole::Concat(parts)) => parts.iter().map(text).collect(),
                Tree::Leaf(Hole::External(_) | Hole::Call(_)) => "<computed>".to_owned(),
                Tree::List(_) | Tree::Map(_) => "<value>".to_owned(),
            }
        }
        fn walk(expr: &Expr, pointer: &str, into: &mut BTreeMap<String, String>) {
            match expr {
                Tree::Map(map) => {
                    for (key, child) in map {
                        let key = key.replace('~', "~0").replace('/', "~1");
                        walk(child, &format!("{pointer}/{key}"), into);
                    }
                }
                Tree::List(list) => {
                    for (i, child) in list.iter().enumerate() {
                        walk(child, &format!("{pointer}/{i}"), into);
                    }
                }
                Tree::Leaf(hole @ Hole::Concat(parts)) if parts.iter().any(holds_secret) => {
                    into.insert(pointer.to_owned(), text(&Tree::Leaf(hole.clone())));
                }
                _ => {}
            }
        }
        let mut joined = BTreeMap::new();
        walk(self, "", &mut joined);
        joined
    }

    /// A reference to an attribute of a resource.
    pub fn reference<S: Into<String>>(
        resource: impl Into<String>,
        path: impl IntoIterator<Item = S>,
    ) -> Expr {
        Tree::Leaf(Hole::Ref(Ref {
            resource: resource.into(),
            path: path.into_iter().map(Into::into).collect(),
        }))
    }

    /// The IDs of the resources this refers to.
    pub fn references(&self, into: &mut BTreeSet<String>) {
        self.leaves(&mut |hole| match hole {
            Hole::Ref(reference) => {
                into.insert(reference.resource.clone());
            }
            Hole::Concat(parts) => parts.iter().for_each(|part| part.references(into)),
            Hole::Call(call) => call.args.iter().for_each(|arg| arg.references(into)),
            Hole::External(_) | Hole::Secret(_) => {}
        });
    }
}

fn exprs(value: &Value) -> Result<Vec<Expr>> {
    value
        .as_array()
        .ok_or_else(|| Error::invalid("expected a list"))?
        .iter()
        .map(Expr::read)
        .collect()
}

impl Written for Hole {
    fn write(&self) -> (&'static str, Value) {
        match self {
            Hole::Ref(reference) => {
                let mut parts = vec![reference.resource.clone()];
                parts.extend(reference.path.iter().cloned());
                ("$ref", json!(parts))
            }
            Hole::External(reference) => ("$external", json!(reference)),
            Hole::Concat(parts) => (
                "$concat",
                Value::Array(parts.iter().map(Tree::write).collect()),
            ),
            Hole::Call(call) => (
                "$call",
                json!({
                    "closure": call.closure,
                    "args": call.args.iter().map(Tree::write).collect::<Vec<_>>(),
                }),
            ),
            Hole::Secret(SecretRef::Named(name)) => ("$secret", json!(name)),
            Hole::Secret(SecretRef::Held(number)) => ("$secret", json!({ "held": number })),
        }
    }

    fn read(key: &str, value: &Value) -> Result<Self> {
        match key {
            "$external" => Ok(Hole::External(serde_json::from_value(value.clone())?)),
            "$ref" => {
                let parts: Option<Vec<String>> = value.as_array().and_then(|parts| {
                    parts
                        .iter()
                        .map(|part| part.as_str().map(str::to_string))
                        .collect()
                });
                match parts {
                    Some(mut parts) if !parts.is_empty() => {
                        let resource = parts.remove(0);
                        Ok(Hole::Ref(Ref {
                            resource,
                            path: parts,
                        }))
                    }
                    _ => Err(Error::invalid(
                        "a reference is a list of strings: the resource, then the path into its attributes",
                    )),
                }
            }
            "$concat" => Ok(Hole::Concat(exprs(value)?)),
            "$call" => {
                let closure = value
                    .get("closure")
                    .and_then(Value::as_u64)
                    .and_then(|number| u32::try_from(number).ok());
                let args = value.get("args").map(exprs).transpose()?;
                match (closure, args) {
                    (Some(closure), Some(args)) => Ok(Hole::Call(Call { closure, args })),
                    _ => Err(Error::invalid(
                        "a call holds `closure`, a number, and `args`, a list",
                    )),
                }
            }
            "$secret" => {
                if let Some(name) = value.as_str() {
                    return Ok(Hole::Secret(SecretRef::Named(name.to_string())));
                }
                let held = value
                    .get("held")
                    .and_then(Value::as_u64)
                    .and_then(|number| u32::try_from(number).ok());
                held.map(|number| Hole::Secret(SecretRef::Held(number)))
                    .ok_or_else(|| {
                        Error::invalid(
                            "a secret is a name, or `{\"held\": n}` for one the program holds",
                        )
                    })
            }
            other => Err(Error::invalid(format!("unknown expression `{other}`"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn every_kind_of_hole_reads_back_as_written() {
        let expr: Expr = Tree::Map(BTreeMap::from([
            (
                "plain".to_string(),
                Tree::from(json!({ "a": [1, "two", null] })),
            ),
            ("name".to_string(), Expr::reference("Notes", ["name"])),
            (
                "objects".to_string(),
                Tree::Leaf(Hole::Concat(vec![
                    Expr::reference("Notes", ["arn"]),
                    Tree::from("/*"),
                ])),
            ),
            (
                "bigger".to_string(),
                Tree::Leaf(Hole::Call(Call {
                    closure: 2,
                    args: vec![Expr::reference("First", ["size"])],
                })),
            ),
            (
                "token".to_string(),
                Tree::Leaf(Hole::Secret(SecretRef::Named("API_TOKEN".to_string()))),
            ),
            (
                "generated".to_string(),
                Tree::Leaf(Hole::Secret(SecretRef::Held(0))),
            ),
        ]));
        let written = expr.write();
        assert_eq!(
            written,
            json!({
                "plain": { "a": [1, "two", null] },
                "name": { "$ref": ["Notes", "name"] },
                "objects": { "$concat": [{ "$ref": ["Notes", "arn"] }, "/*"] },
                "bigger": { "$call": { "closure": 2, "args": [{ "$ref": ["First", "size"] }] } },
                "token": { "$secret": "API_TOKEN" },
                "generated": { "$secret": { "held": 0 } },
            })
        );
        assert_eq!(Expr::read(&written).unwrap(), expr);

        let mut references = BTreeSet::new();
        expr.references(&mut references);
        assert_eq!(
            references.into_iter().collect::<Vec<_>>(),
            ["First", "Notes"]
        );
    }

    #[test]
    fn a_malformed_hole_says_what_shape_it_needs() {
        let error = Expr::read(&json!({ "tags": { "$ref": [] } })).unwrap_err();
        assert_eq!(
            error.to_string(),
            "tags: $ref: a reference is a list of strings: the resource, then the path into its attributes"
        );
    }
}
