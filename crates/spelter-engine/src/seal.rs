//! Sealing a value for state, and comparing it with what state holds.

use serde_json::Value;
use spelter_core::{Data, Hidden, Inputs, Opaque, Partial, Result, Seal, Sealed, Tree};

use crate::runtime::Runtime;

pub(crate) use spelter_core::Veil;

/// A [`Partial`] with its secrets sealed, ready to compare with state.
pub(crate) type Veiled = Tree<Veil>;

/// Lift resolved data into a partial value with nothing unknown.
pub(crate) fn known(data: &Data) -> Partial {
    data.map_leaves(&mut |hidden: &Hidden| Tree::Leaf(Opaque::Secret(hidden.clone())))
}

/// The value with nothing left unknown, if that is so.
pub(crate) fn complete(partial: &Partial) -> Option<Data> {
    partial
        .try_map(&mut |leaf| match leaf {
            Opaque::Secret(hidden) => Ok(Tree::Leaf(hidden.clone())),
            Opaque::Unknown => Err(()),
        })
        .ok()
}

/// The sealed value with nothing left unknown, if that is so.
pub(crate) fn settled(veiled: &Veiled) -> Option<Sealed> {
    veiled
        .try_map(&mut |leaf| match leaf {
            Veil::Seal(seal) => Ok(Tree::Leaf(seal.clone())),
            Veil::Unknown => Err(()),
        })
        .ok()
}

/// Keep domains disjoint even if a source name equals a generation ID.
#[derive(Clone, Copy, serde::Serialize)]
pub(crate) enum Location<'a> {
    Inputs(&'a str, &'a str),
    Outputs,
    Source(&'a str),
}

/// Use one traversal for writing, checking and rotating. JSON strings and
/// numbers distinguish map keys (including "0" and "/") from list indices.
pub(crate) fn at_paths<L, M>(
    tree: &Tree<L>,
    prior: Option<&Sealed>,
    visit: &mut impl FnMut(&L, Option<&Seal>, &[Value]) -> Result<M>,
) -> Result<Tree<M>> {
    fn walk<L, M>(
        value: &Tree<L>,
        prior: Option<&Sealed>,
        path: &mut Vec<Value>,
        visit: &mut impl FnMut(&L, Option<&Seal>, &[Value]) -> Result<M>,
    ) -> Result<Tree<M>> {
        Ok(match value {
            Tree::Leaf(leaf) => Tree::Leaf(visit(
                leaf,
                match prior {
                    Some(Tree::Leaf(s)) => Some(s),
                    _ => None,
                },
                path,
            )?),
            Tree::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    let before = match prior {
                        Some(Tree::List(list)) => list.get(index),
                        _ => None,
                    };
                    path.push(index.into());
                    out.push(walk(item, before, path, visit)?);
                    path.pop();
                }
                Tree::List(out)
            }
            Tree::Map(map) => {
                let mut out = std::collections::BTreeMap::new();
                for (key, item) in map {
                    path.push(Value::from(key.as_str()));
                    out.insert(
                        key.clone(),
                        walk(item, prior.and_then(|t| t.get(key)), path, visit)?,
                    );
                    path.pop();
                }
                Tree::Map(out)
            }
            Tree::Null => Tree::Null,
            Tree::Bool(v) => Tree::Bool(*v),
            Tree::Number(v) => Tree::Number(v.clone()),
            Tree::String(v) => Tree::String(v.clone()),
        })
    }
    walk(tree, prior, &mut Vec::new(), visit)
}

fn veil(
    value: &Partial,
    prior: Option<&Sealed>,
    runtime: &Runtime,
    location: Location<'_>,
) -> Result<Veiled> {
    at_paths(value, prior, &mut |leaf, before, path| {
        let Opaque::Secret(hidden) = leaf else {
            return Ok(Veil::Unknown);
        };
        if let Some(seal) = before
            && runtime.matches(seal, hidden.expose(), location, path)?
        {
            return Ok(Veil::Seal(seal.clone()));
        }
        Ok(Veil::Seal(runtime.fingerprint(
            hidden.expose(),
            location,
            path,
        )?))
    })
}

pub(crate) fn seal(value: &Partial, prior: Option<&Sealed>, runtime: &Runtime) -> Result<Veiled> {
    veil(value, prior, runtime, Location::Outputs)
}

pub(crate) fn seal_inputs(
    inputs: &Inputs<Opaque>,
    prior: Option<&Inputs<Seal>>,
    runtime: &Runtime,
    id: &str,
    instance: &str,
) -> Result<Inputs<Veil>> {
    let prior = prior.map(Inputs::to_tree);
    Inputs::from_tree(veil(
        &inputs.to_tree(),
        prior.as_ref(),
        runtime,
        Location::Inputs(id, instance),
    )?)
}

/// The sealed inputs with nothing left unknown, if that is so.
pub(crate) fn settled_inputs(inputs: &Inputs<Veil>) -> Option<Inputs<Seal>> {
    inputs
        .try_map(&mut |leaf| match leaf {
            Veil::Seal(seal) => Ok(Tree::Leaf(seal.clone())),
            Veil::Unknown => Err(()),
        })
        .ok()
}

/// How a sealed value reads in a plan.
pub(crate) fn show(veiled: &Veiled) -> Value {
    shown(veiled, &mut |leaf| {
        Value::from(match leaf {
            Veil::Seal(_) => SECRET,
            Veil::Unknown => UNKNOWN,
        })
    })
}

pub(crate) fn shown<L>(tree: &Tree<L>, leaf: &mut impl FnMut(&L) -> Value) -> Value {
    match tree {
        Tree::Null => Value::Null,
        Tree::Bool(value) => Value::Bool(*value),
        Tree::Number(value) => Value::Number(value.clone()),
        Tree::String(text) => Value::String(spelter_core::shown::literal(text)),
        Tree::List(items) => items.iter().map(|item| shown(item, leaf)).collect(),
        Tree::Map(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), shown(value, leaf)))
                .collect(),
        ),
        Tree::Leaf(value) => leaf(value),
    }
}

/// What a plan prints in place of a secret.
pub const SECRET: &str = "<secret>";
/// What a plan prints in place of a value that is not known yet.
pub const UNKNOWN: &str = "<known after deploy>";

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    #[test]
    fn traversal_distinguishes_list_indices_from_numeric_map_keys() {
        let tree = Tree::List(vec![Tree::Map(BTreeMap::from([(
            "0".into(),
            Tree::Leaf(()),
        )]))]);
        let mut paths = Vec::new();
        at_paths(&tree, None, &mut |_, _, path| {
            paths.push(path.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(json!(paths), json!([[0, "0"]]));
    }

    fn secret(value: &str) -> Partial {
        Tree::Leaf(Opaque::Secret(Hidden::new(json!(value))))
    }

    fn props(token: &str) -> Partial {
        Tree::Map(BTreeMap::from([
            ("name".to_string(), Tree::from("main")),
            ("token".to_string(), secret(token)),
        ]))
    }

    #[test]
    fn the_same_secret_seals_to_the_same_fingerprint_and_a_new_one_does_not() {
        let runtime = Runtime::instant();
        let first = settled(&seal(&props("hunter2"), None, &runtime).unwrap()).unwrap();
        let written = serde_json::to_string(&first).unwrap();
        assert!(!written.contains("hunter2"), "{written}");
        assert!(written.contains("$sealed"), "{written}");

        let again = settled(&seal(&props("hunter2"), Some(&first), &runtime).unwrap()).unwrap();
        assert_eq!(first, again);

        let rotated = settled(&seal(&props("hunter3"), Some(&first), &runtime).unwrap()).unwrap();
        assert_ne!(first, rotated);

        // Without the record, the same value gets a new salt.
        let fresh = settled(&seal(&props("hunter2"), None, &runtime).unwrap()).unwrap();
        assert_ne!(first, fresh);
    }

    #[test]
    fn a_sealed_value_reads_back_from_its_written_form() {
        let runtime = Runtime::instant();
        let sealed = settled(&seal(&props("hunter2"), None, &runtime).unwrap()).unwrap();
        let written = serde_json::to_value(&sealed).unwrap();
        let read: Sealed = serde_json::from_value(written).unwrap();
        assert_eq!(read, sealed);
    }

    #[test]
    fn an_unknown_value_keeps_a_seal_from_settling() {
        let runtime = Runtime::instant();
        let partial: Partial = Tree::List(vec![secret("a"), Tree::Leaf(Opaque::Unknown)]);
        let veiled = seal(&partial, None, &runtime).unwrap();
        assert!(settled(&veiled).is_none());
        assert_eq!(show(&veiled), json!(["<secret>", "<known after deploy>"]));
        let text = |text: &str| show(&Tree::String(text.to_owned()));
        assert_eq!(text("<secret>"), json!("<text <secret>>"));
        assert_eq!(text("<secret TOKEN>"), json!("<text <secret TOKEN>>"));
        assert_eq!(
            text("<known after deploy>"),
            json!("<text <known after deploy>>")
        );
        assert_eq!(text("<text <secret>>"), json!("<text <text <secret>>>"));
        assert_eq!(text("Bearer <secret A>"), json!("<text Bearer <secret A>>"));
        assert_eq!(text("plain"), json!("plain"));
        assert!(complete(&partial).is_none());
    }
}
