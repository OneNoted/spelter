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

/// Replace every secret with its fingerprint.
///
/// A secret that is unchanged from `prior`, the record of the last deploy,
/// gets the same fingerprint again, so two sealed values are equal exactly
/// when the values they came from are equal.
pub(crate) fn seal(value: &Partial, prior: Option<&Sealed>, runtime: &Runtime) -> Result<Veiled> {
    Ok(match value {
        Tree::Leaf(Opaque::Unknown) => Tree::Leaf(Veil::Unknown),
        Tree::Leaf(Opaque::Secret(hidden)) => {
            let reused = match prior {
                Some(Tree::Leaf(seal)) if seal.matches(hidden.expose()) => Some(seal.clone()),
                _ => None,
            };
            let seal = match reused {
                Some(seal) => seal,
                None => Seal::of(&runtime.random_hex(16)?, hidden.expose()),
            };
            Tree::Leaf(Veil::Seal(seal))
        }
        Tree::List(items) => {
            let prior = match prior {
                Some(Tree::List(prior)) => Some(prior),
                _ => None,
            };
            let mut sealed = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                sealed.push(seal(
                    item,
                    prior.and_then(|prior| prior.get(index)),
                    runtime,
                )?);
            }
            Tree::List(sealed)
        }
        Tree::Map(map) => {
            let mut sealed = std::collections::BTreeMap::new();
            for (key, item) in map {
                sealed.insert(
                    key.clone(),
                    seal(item, prior.and_then(|prior| prior.get(key)), runtime)?,
                );
            }
            Tree::Map(sealed)
        }
        Tree::Null => Tree::Null,
        Tree::Bool(value) => Tree::Bool(*value),
        Tree::Number(value) => Tree::Number(value.clone()),
        Tree::String(value) => Tree::String(value.clone()),
    })
}

/// [`seal`] for a resource's whole inputs.
pub(crate) fn seal_inputs(
    inputs: &Inputs<Opaque>,
    prior: Option<&Inputs<Seal>>,
    runtime: &Runtime,
) -> Result<Inputs<Veil>> {
    let prior = prior.map(Inputs::to_tree);
    Inputs::from_tree(seal(&inputs.to_tree(), prior.as_ref(), runtime)?)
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
        Tree::String(text) => Value::String(literal(text)),
        Tree::List(items) => items.iter().map(|item| shown(item, leaf)).collect(),
        Tree::Map(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), shown(value, leaf)))
                .collect(),
        ),
        Tree::Leaf(value) => leaf(value),
    }
}

pub(crate) fn literal(text: &str) -> String {
    if text.starts_with("<secret") || text == UNKNOWN || text.starts_with(LITERAL) {
        format!("{LITERAL}{text}>")
    } else {
        text.to_owned()
    }
}

const LITERAL: &str = "<text ";

/// What a plan prints in place of a secret.
pub const SECRET: &str = "<secret>";
/// What a plan prints in place of a value that is not known yet.
pub const UNKNOWN: &str = "<known after deploy>";

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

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
        assert_eq!(text("<p>secret</p>"), json!("<p>secret</p>"));
        assert!(complete(&partial).is_none());
    }
}
