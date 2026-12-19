//! Filling in a document's expressions.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::Value;
use spelter_core::{
    Call, Data, Document, Error, Expr, Given, Hidden, Hole, Inputs, Opaque, Partial, Program, Ref,
    Result, SecretRef, Tree,
};

use crate::seal::{complete, known};

/// The attributes of the resources a value may refer to, as far as they
/// are known.
pub(crate) type Attrs = HashMap<String, Rc<Partial>>;

pub(crate) fn secret_key(secret: &SecretRef) -> String {
    match secret {
        SecretRef::Named(name) => format!("named:{name}"),
        SecretRef::Held(number) => format!("held:{number}"),
    }
}

pub(crate) fn secrets_of(document: &Document) -> Vec<(SecretRef, String)> {
    let mut secrets = Vec::new();
    let mut collect = |expr: &Expr, owner: &str| {
        expr.visit_sources(|source, path, _| {
            if let Hole::Secret(secret) = source
                && !secrets.iter().any(|(s, _)| s == secret)
            {
                let name = match secret {
                    SecretRef::Named(name) => name.clone(),
                    SecretRef::Held(_) => format!("{owner}{}", path.replace('/', ".")),
                };
                secrets.push((secret.clone(), name));
            }
        });
    };
    for resource in &document.resources {
        collect(&resource.inputs.props, &resource.id);
        for (field, given) in &resource.inputs.given {
            let owner = format!("{}.{field}", resource.id);
            collect(&given.allow, &owner);
            collect(&given.wiring, &owner);
        }
    }
    for (name, output) in &document.outputs {
        collect(output, &format!("output {name}"));
    }
    secrets
}

fn unknown() -> Partial {
    Tree::Leaf(Opaque::Unknown)
}

fn has_unknown(partial: &Partial) -> bool {
    let mut found = false;
    partial.leaves(&mut |leaf| found |= *leaf == Opaque::Unknown);
    found
}

/// The part of a resource's attributes a reference points at.
fn pick(attrs: &Partial, path: &[String]) -> Partial {
    let mut current = attrs;
    for (index, key) in path.iter().enumerate() {
        match current {
            Tree::Map(map) => match map.get(key) {
                Some(next) => current = next,
                None => return Tree::Null,
            },
            Tree::Leaf(Opaque::Unknown) => return unknown(),
            Tree::Leaf(Opaque::Secret(hidden)) => {
                let mut value = hidden.expose();
                for key in &path[index..] {
                    value = value.get(key).unwrap_or(&Value::Null);
                }
                return Tree::Leaf(Opaque::Secret(Hidden::new(value.clone())));
            }
            _ => return Tree::Null,
        }
    }
    current.clone()
}

fn plain_text(value: &Value) -> Result<String> {
    match value {
        Value::Null => Ok(String::new()),
        Value::Bool(value) => Ok(value.to_string()),
        Value::Number(value) => Ok(value.to_string()),
        Value::String(value) => Ok(value.clone()),
        Value::Array(_) | Value::Object(_) => Err(Error::invalid(
            "only text, numbers and booleans can be joined into text",
        )),
    }
}

/// Fills in expressions from what is known about other resources, the
/// program's secrets and the program's functions.
pub(crate) struct Resolver<'a> {
    pub(crate) approval: Option<&'a crate::SavedPlan>,
    pub(crate) imports: &'a crate::imports::Imports,
    pub(crate) program: &'a dyn Program,
    pub(crate) secrets: &'a BTreeMap<String, Hidden>,
}

impl Resolver<'_> {
    /// The value of an expression, as far as it is known.
    pub(crate) fn resolve<'b>(
        &'b self,
        expr: &'b Expr,
        attrs: &'b Attrs,
    ) -> LocalBoxFuture<'b, Result<Partial>> {
        if expr.is_plain() {
            let copy = expr.map_leaves(&mut |_| unknown());
            return Box::pin(async move { Ok(copy) });
        }
        Box::pin(async move {
            Ok(match expr {
                Tree::Leaf(hole) => self.hole(hole, attrs).await?,
                Tree::List(items) => {
                    let mut resolved = Vec::with_capacity(items.len());
                    for item in items {
                        resolved.push(self.resolve(item, attrs).await?);
                    }
                    Tree::List(resolved)
                }
                Tree::Map(map) => {
                    let mut resolved = BTreeMap::new();
                    for (key, item) in map {
                        resolved.insert(key.clone(), self.resolve(item, attrs).await?);
                    }
                    Tree::Map(resolved)
                }
                Tree::Null => Tree::Null,
                Tree::Bool(value) => Tree::Bool(*value),
                Tree::Number(value) => Tree::Number(value.clone()),
                Tree::String(value) => Tree::String(value.clone()),
            })
        })
    }

    async fn hole(&self, hole: &Hole, attrs: &Attrs) -> Result<Partial> {
        match hole {
            Hole::External(reference) => self
                .imports
                .get(reference)
                .cloned()
                .map(Tree::from)
                .ok_or_else(|| Error::invalid("missing external reference")),
            Hole::Ref(Ref { resource, path }) => Ok(match attrs.get(resource) {
                Some(found) => pick(found, path),
                None => unknown(),
            }),
            Hole::Secret(secret) => match self.secrets.get(&secret_key(secret)) {
                Some(value) => Ok(Tree::Leaf(Opaque::Secret(value.clone()))),
                None => Err(Error::msg(format!(
                    "spelter bug: the secret {secret:?} was not read before it was needed"
                ))),
            },
            Hole::Concat(parts) => {
                let mut text = String::new();
                let mut secret = false;
                for part in parts {
                    match self.resolve(part, attrs).await? {
                        Tree::Leaf(Opaque::Unknown) => return Ok(unknown()),
                        Tree::Leaf(Opaque::Secret(hidden)) => {
                            secret = true;
                            text.push_str(&plain_text(hidden.expose())?);
                        }
                        other => match other.as_plain() {
                            Some(value) => text.push_str(&plain_text(&value)?),
                            None if has_unknown(&other) => return Ok(unknown()),
                            None => {
                                return Err(Error::invalid(
                                    "only text, numbers and booleans can be joined into text",
                                ));
                            }
                        },
                    }
                }
                Ok(if secret {
                    Tree::Leaf(Opaque::Secret(Hidden::new(Value::String(text))))
                } else {
                    Tree::String(text)
                })
            }
            Hole::Call(Call { closure, args }) => {
                let mut resolved: Vec<Data> = Vec::with_capacity(args.len());
                let mut secret = false;
                for arg in args {
                    let partial = self.resolve(arg, attrs).await?;
                    let Some(data) = complete(&partial) else {
                        return Ok(unknown());
                    };
                    secret |= !data.is_plain();
                    resolved.push(data);
                }
                let result = self.program.call(*closure, resolved).await?;
                // What is made from a secret is a secret.
                Ok(if secret {
                    Tree::Leaf(Opaque::Secret(Hidden::new(result.expose())))
                } else {
                    known(&result)
                })
            }
        }
    }

    /// A resource's inputs, as far as they are known.
    pub(crate) async fn inputs(
        &self,
        inputs: &Inputs<Hole>,
        attrs: &Attrs,
    ) -> Result<Inputs<Opaque>> {
        let mut given = BTreeMap::new();
        for (field, entry) in &inputs.given {
            let context = |error: Error| error.context(format!("given.{field}"));
            given.insert(
                field.clone(),
                Given {
                    capability: entry.capability.clone(),
                    may: entry.may.clone(),
                    on: entry.on.clone(),
                    allow: self.resolve(&entry.allow, attrs).await.map_err(context)?,
                    wiring: self.resolve(&entry.wiring, attrs).await.map_err(context)?,
                },
            );
        }
        Ok(Inputs {
            props: self
                .resolve(&inputs.props, attrs)
                .await
                .map_err(|error| error.context("props"))?,
            given,
        })
    }
}

/// The inputs with nothing left unknown, if that is so.
pub(crate) fn complete_inputs(inputs: &Inputs<Opaque>) -> Option<Inputs<Hidden>> {
    inputs
        .try_map(&mut |leaf| match leaf {
            Opaque::Secret(hidden) => Ok(Tree::Leaf(hidden.clone())),
            Opaque::Unknown => Err(()),
        })
        .ok()
}

/// Where two forecasts of the same value agree, that value; elsewhere
/// unknown.
pub(crate) fn agree(a: &Partial, b: &Partial) -> Partial {
    match (a, b) {
        (a, b) if a == b => a.clone(),
        (Tree::Map(a), Tree::Map(b)) => Tree::Map(
            a.keys()
                .chain(b.keys())
                .map(|key| {
                    let value = match (a.get(key), b.get(key)) {
                        (Some(a), Some(b)) => agree(a, b),
                        _ => unknown(),
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        _ => unknown(),
    }
}

#[cfg(test)]
mod tests {
    use futures::executor::block_on;
    use futures::future::BoxFuture;
    use serde_json::json;

    use super::*;

    struct Doubler;

    impl Program for Doubler {
        fn call<'a>(&'a self, closure: u32, args: Vec<Data>) -> BoxFuture<'a, Result<Data>> {
            Box::pin(async move {
                assert_eq!(closure, 7);
                let number = args[0].expose().as_u64().unwrap();
                Ok(Tree::from(json!(number * 2)))
            })
        }

        fn secret<'a>(&'a self, _: &'a SecretRef) -> BoxFuture<'a, Result<Hidden>> {
            Box::pin(async { Ok(Hidden::new(json!("unused"))) })
        }
    }

    fn resolve(expr: Value, attrs: &Attrs) -> Partial {
        let secrets = BTreeMap::from([("named:TOKEN".to_string(), Hidden::new(json!("hunter2")))]);
        let resolver = Resolver {
            approval: None,
            imports: &BTreeMap::new(),
            program: &Doubler,
            secrets: &secrets,
        };
        let expr = Expr::read(&expr).unwrap();
        block_on(resolver.resolve(&expr, attrs)).unwrap()
    }

    fn attrs() -> Attrs {
        let mut base: Partial =
            Tree::from(json!({ "name": "base-1", "size": 4, "nested": { "a": true } }));
        if let Tree::Map(map) = &mut base {
            map.insert("url".to_string(), unknown());
        }
        HashMap::from([("Base".to_string(), Rc::new(base))])
    }

    #[test]
    fn references_pick_attributes_and_stay_unknown_where_they_are() {
        let attrs = attrs();
        assert_eq!(
            resolve(json!({ "$ref": ["Base", "name"] }), &attrs),
            Tree::from("base-1")
        );
        assert_eq!(
            resolve(json!({ "$ref": ["Base", "nested", "a"] }), &attrs),
            Tree::Bool(true)
        );
        assert_eq!(
            resolve(json!({ "$ref": ["Base", "url"] }), &attrs),
            unknown()
        );
        assert_eq!(
            resolve(json!({ "$ref": ["Base", "url", "host"] }), &attrs),
            unknown()
        );
        assert_eq!(
            resolve(json!({ "$ref": ["Base", "missing"] }), &attrs),
            Tree::Null
        );
        // A resource nothing is known about yet.
        assert_eq!(
            resolve(json!({ "$ref": ["Other", "name"] }), &attrs),
            unknown()
        );
    }

    #[test]
    fn text_is_joined_from_known_parts_only() {
        let attrs = attrs();
        assert_eq!(
            resolve(
                json!({ "$concat": ["arn:", { "$ref": ["Base", "name"] }, "/", { "$ref": ["Base", "size"] }] }),
                &attrs
            ),
            Tree::from("arn:base-1/4")
        );
        assert_eq!(
            resolve(
                json!({ "$concat": ["https://", { "$ref": ["Base", "url"] }] }),
                &attrs
            ),
            unknown()
        );
    }

    #[test]
    fn a_function_is_called_once_its_arguments_are_known() {
        let attrs = attrs();
        assert_eq!(
            resolve(
                json!({ "$call": { "closure": 7, "args": [{ "$ref": ["Base", "size"] }] } }),
                &attrs
            ),
            Tree::from(json!(8))
        );
        assert_eq!(
            resolve(
                json!({ "$call": { "closure": 7, "args": [{ "$ref": ["Base", "url"] }] } }),
                &attrs
            ),
            unknown()
        );
    }

    #[test]
    fn what_is_made_from_a_secret_is_a_secret() {
        let attrs = attrs();
        let joined = resolve(
            json!({ "$concat": ["Bearer ", { "$secret": "TOKEN" }] }),
            &attrs,
        );
        let Tree::Leaf(Opaque::Secret(hidden)) = &joined else {
            panic!("expected a secret, found {joined:?}");
        };
        assert_eq!(hidden.expose(), &json!("Bearer hunter2"));
        assert!(!format!("{joined:?}").contains("hunter2"));
    }

    #[test]
    fn forecasts_agree_only_where_they_are_equal() {
        let a: Partial = Tree::from(json!({ "name": "x", "size": 1, "gone": true }));
        let b: Partial = Tree::from(json!({ "name": "x", "size": 2 }));
        let mut expected: Partial = Tree::from(json!({ "name": "x" }));
        if let Tree::Map(map) = &mut expected {
            map.insert("size".to_string(), unknown());
            map.insert("gone".to_string(), unknown());
        }
        assert_eq!(agree(&a, &b), expected);
    }
}
