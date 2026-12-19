//! JSON with leaves of another kind in it.
//!
//! A stack document, a resolved value, a plan and a state record all hold
//! JSON in which some places are not JSON: a reference to another resource,
//! a secret, a value not known yet, a fingerprint. [`Tree`] is that shape,
//! and the kind of leaf says which of them a tree may hold. A tree for one
//! phase cannot hold the leaves of another, so a provider is never handed an
//! unresolved reference and state is never handed a secret.

use std::collections::BTreeMap;

use serde::de::value::{MapAccessDeserializer, MapDeserializer, SeqDeserializer};
use serde::de::{self, DeserializeOwned, IntoDeserializer, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};

use crate::error::{Error, Result};

/// JSON in which some places hold an `L` instead.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Tree<L> {
    /// JSON `null`.
    #[default]
    Null,
    /// A boolean.
    Bool(bool),
    /// A number.
    Number(Number),
    /// A string.
    String(String),
    /// A list.
    List(Vec<Tree<L>>),
    /// A map with string keys, in key order.
    Map(BTreeMap<String, Tree<L>>),
    /// Something that is not JSON. What, depends on the phase.
    Leaf(L),
}

impl<L> From<Value> for Tree<L> {
    /// Plain JSON as a tree without leaves. Nothing in it is interpreted.
    fn from(json: Value) -> Self {
        match json {
            Value::Null => Tree::Null,
            Value::Bool(value) => Tree::Bool(value),
            Value::Number(value) => Tree::Number(value),
            Value::String(value) => Tree::String(value),
            Value::Array(items) => Tree::List(items.into_iter().map(Tree::from).collect()),
            Value::Object(map) => Tree::Map(
                map.into_iter()
                    .map(|(key, value)| (key, Tree::from(value)))
                    .collect(),
            ),
        }
    }
}

impl<L> From<&str> for Tree<L> {
    fn from(text: &str) -> Self {
        Tree::String(text.to_string())
    }
}

impl<L> From<String> for Tree<L> {
    fn from(text: String) -> Self {
        Tree::String(text)
    }
}

impl<L> Tree<L> {
    /// An empty map.
    pub fn map() -> Self {
        Tree::Map(BTreeMap::new())
    }

    /// The tree as plain JSON, or `None` if it holds a leaf anywhere.
    pub fn as_plain(&self) -> Option<Value> {
        self.json_with(&|_| None)
    }

    pub(crate) fn json_with(&self, leaf: &impl Fn(&L) -> Option<Value>) -> Option<Value> {
        Some(match self {
            Tree::Null => Value::Null,
            Tree::Bool(value) => Value::Bool(*value),
            Tree::Number(value) => Value::Number(value.clone()),
            Tree::String(value) => Value::String(value.clone()),
            Tree::List(items) => Value::Array(
                items
                    .iter()
                    .map(|item| item.json_with(leaf))
                    .collect::<Option<_>>()?,
            ),
            Tree::Map(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| Some((key.clone(), value.json_with(leaf)?)))
                    .collect::<Option<_>>()?,
            ),
            Tree::Leaf(value) => leaf(value)?,
        })
    }

    /// The same tree with each leaf replaced by what `leaf` makes of it. A
    /// leaf may become a whole subtree.
    pub fn try_map<M, E>(
        &self,
        leaf: &mut impl FnMut(&L) -> std::result::Result<Tree<M>, E>,
    ) -> std::result::Result<Tree<M>, E> {
        Ok(match self {
            Tree::Null => Tree::Null,
            Tree::Bool(value) => Tree::Bool(*value),
            Tree::Number(value) => Tree::Number(value.clone()),
            Tree::String(value) => Tree::String(value.clone()),
            Tree::List(items) => Tree::List(
                items
                    .iter()
                    .map(|item| item.try_map(leaf))
                    .collect::<std::result::Result<_, E>>()?,
            ),
            Tree::Map(map) => Tree::Map(
                map.iter()
                    .map(|(key, value)| Ok((key.clone(), value.try_map(leaf)?)))
                    .collect::<std::result::Result<_, E>>()?,
            ),
            Tree::Leaf(value) => leaf(value)?,
        })
    }

    /// [`Tree::try_map`] for a function that cannot fail.
    pub fn map_leaves<M>(&self, leaf: &mut impl FnMut(&L) -> Tree<M>) -> Tree<M> {
        match self.try_map(&mut |value| Ok::<_, std::convert::Infallible>(leaf(value))) {
            Ok(tree) => tree,
            Err(never) => match never {},
        }
    }

    /// Visit every leaf, in order.
    pub fn leaves<'a>(&'a self, visit: &mut impl FnMut(&'a L)) {
        match self {
            Tree::List(items) => items.iter().for_each(|item| item.leaves(visit)),
            Tree::Map(map) => map.values().for_each(|value| value.leaves(visit)),
            Tree::Leaf(leaf) => visit(leaf),
            _ => {}
        }
    }

    /// True if the tree holds no leaf.
    pub fn is_plain(&self) -> bool {
        let mut plain = true;
        self.leaves(&mut |_| plain = false);
        plain
    }

    /// The entry of a map under `key`. `None` for a missing key and for
    /// anything that is not a map.
    pub fn get(&self, key: &str) -> Option<&Tree<L>> {
        match self {
            Tree::Map(map) => map.get(key),
            _ => None,
        }
    }

    /// The text of a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Tree::String(text) => Some(text),
            _ => None,
        }
    }
}

/// A kind of leaf that has a written form: a JSON object with one key that
/// starts with `$`.
pub trait Written: Sized {
    /// The key and the value under it.
    fn write(&self) -> (&'static str, Value);

    /// The leaf written as `{key: value}`. Fails for a key this kind of
    /// leaf does not have, and for a value of the wrong shape.
    fn read(key: &str, value: &Value) -> Result<Self>;

    fn into_tree(self) -> Tree<Self> {
        Tree::Leaf(self)
    }
}

/// The key that marks a map as data, where its own key would read as a leaf.
const LITERAL: &str = "$literal";

fn reserved(map: &BTreeMap<String, impl Sized>) -> bool {
    map.len() == 1 && map.keys().any(|key| key.starts_with('$'))
}

impl<L: Written> Tree<L> {
    /// The tree as JSON, each leaf as an object with one `$` key.
    ///
    /// Every object with exactly one key that starts with `$` is reserved
    /// for leaves, now and later. A map of data that has that shape is
    /// written inside `{"$literal": ...}`, so data never reads as a leaf.
    pub fn write(&self) -> Value {
        match self {
            Tree::Null => Value::Null,
            Tree::Bool(value) => Value::Bool(*value),
            Tree::Number(value) => Value::Number(value.clone()),
            Tree::String(value) => Value::String(value.clone()),
            Tree::List(items) => Value::Array(items.iter().map(Tree::write).collect()),
            Tree::Map(map) => {
                let written = Value::Object(
                    map.iter()
                        .map(|(key, value)| (key.clone(), value.write()))
                        .collect(),
                );
                if reserved(map) {
                    Value::Object([(LITERAL.to_string(), written)].into_iter().collect())
                } else {
                    written
                }
            }
            Tree::Leaf(leaf) => {
                let (key, value) = leaf.write();
                debug_assert!(key.starts_with('$') && key != LITERAL);
                Value::Object([(key.to_string(), value)].into_iter().collect())
            }
        }
    }

    /// Read what [`Tree::write`] wrote.
    pub fn read(json: &Value) -> Result<Self> {
        Ok(match json {
            Value::Null => Tree::Null,
            Value::Bool(value) => Tree::Bool(*value),
            Value::Number(value) => Tree::Number(value.clone()),
            Value::String(value) => Tree::String(value.clone()),
            Value::Array(items) => {
                let mut list = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    list.push(
                        Tree::read(item).map_err(|error| error.context(format!("[{index}]")))?,
                    );
                }
                Tree::List(list)
            }
            Value::Object(map) => {
                let single = (map.len() == 1)
                    .then(|| map.iter().next())
                    .flatten()
                    .filter(|(key, _)| key.starts_with('$'));
                match single {
                    Some((key, Value::Object(inner))) if key == LITERAL => read_map(inner)?,
                    Some((key, _)) if key == LITERAL => {
                        return Err(Error::invalid("`$literal` must hold an object"));
                    }
                    Some((key, value)) => L::read(key, value)
                        .map_err(|error| error.context(key.clone()))?
                        .into_tree(),
                    None => read_map(map)?,
                }
            }
        })
    }
}

impl<L: Written> Serialize for Tree<L> {
    /// The [written form](Tree::write).
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.write().serialize(serializer)
    }
}

impl<'de, L: Written> Deserialize<'de> for Tree<L> {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Tree::read(&Value::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

fn read_map<L: Written>(map: &serde_json::Map<String, Value>) -> Result<Tree<L>> {
    let mut entries = BTreeMap::new();
    for (key, value) in map {
        entries.insert(
            key.clone(),
            Tree::read(value).map_err(|error| error.context(key.clone()))?,
        );
    }
    Ok(Tree::Map(entries))
}

/// A kind of leaf that a Rust type can ask for while it is deserialized
/// from a tree.
///
/// A type asks by deserializing itself as a newtype struct called
/// [`MARKER`](Marked::MARKER). Any other type that meets the leaf fails, so
/// a secret cannot end up in a field that is not typed as one.
pub trait Marked: Sized {
    /// The newtype struct name that asks for this leaf.
    const MARKER: &'static str;

    /// Whether a type that asks for the leaf may be given plain JSON
    /// instead.
    const ACCEPTS_PLAIN: bool;

    /// What a type that did not ask is told when it meets the leaf.
    const MISPLACED: &'static str;

    /// What the type that asked is given.
    fn reveal(self) -> Value;
}

/// Build a `T` from a tree. See [`Marked`] for how leaves are handled.
pub fn from_tree<T: DeserializeOwned, L: Marked>(tree: Tree<L>) -> Result<T> {
    T::deserialize(tree).map_err(|error| Error::invalid(error.to_string()))
}

impl<'de, L: Marked> IntoDeserializer<'de, serde_json::Error> for Tree<L> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de, L: Marked> de::Deserializer<'de> for Tree<L> {
    type Error = serde_json::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Tree::Null => visitor.visit_unit(),
            Tree::Bool(value) => visitor.visit_bool(value),
            Tree::Number(value) => value.deserialize_any(visitor),
            Tree::String(value) => visitor.visit_string(value),
            Tree::List(items) => {
                let mut sequence = SeqDeserializer::new(items.into_iter());
                let value = visitor.visit_seq(&mut sequence)?;
                sequence.end()?;
                Ok(value)
            }
            Tree::Map(map) => {
                let mut entries = MapDeserializer::new(map.into_iter());
                let value = visitor.visit_map(&mut entries)?;
                entries.end()?;
                Ok(value)
            }
            Tree::Leaf(_) => Err(de::Error::custom(L::MISPLACED)),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Tree::Null => visitor.visit_none(),
            other => visitor.visit_some(other),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        if name != L::MARKER {
            return visitor.visit_newtype_struct(self);
        }
        match self {
            Tree::Leaf(leaf) => visitor.visit_newtype_struct(leaf.reveal()),
            plain if L::ACCEPTS_PLAIN => match plain.as_plain() {
                Some(json) => visitor.visit_newtype_struct(json),
                None => Err(de::Error::custom(L::MISPLACED)),
            },
            _ => Err(de::Error::custom(format!(
                "expected {}, found plain data",
                L::MARKER
            ))),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self {
            Tree::String(variant) => visitor.visit_enum(variant.into_deserializer()),
            Tree::Map(map) if map.len() == 1 => visitor.visit_enum(MapAccessDeserializer::new(
                MapDeserializer::new(map.into_iter()),
            )),
            Tree::Leaf(_) => Err(de::Error::custom(L::MISPLACED)),
            _ => Err(de::Error::custom(
                "expected a variant name or a map with one entry",
            )),
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Tree::Null => visitor.visit_unit(),
            other => other.deserialize_any(visitor),
        }
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_unit()
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit_struct seq tuple tuple_struct map struct identifier
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    /// A leaf for these tests: a marked number.
    #[derive(Clone, Debug, PartialEq)]
    struct Star(u32);

    impl Written for Star {
        fn write(&self) -> (&'static str, Value) {
            ("$star", json!(self.0))
        }

        fn read(key: &str, value: &Value) -> Result<Self> {
            match (key, value.as_u64()) {
                ("$star", Some(number)) => Ok(Star(number as u32)),
                ("$star", None) => Err(Error::invalid("a star holds a number")),
                _ => Err(Error::invalid(format!("unknown expression `{key}`"))),
            }
        }
    }

    impl Marked for Star {
        const MARKER: &'static str = "$test::Star";
        const ACCEPTS_PLAIN: bool = false;
        const MISPLACED: &'static str = "a star where plain data is expected";

        fn reveal(self) -> Value {
            json!(self.0)
        }
    }

    #[derive(Debug, PartialEq)]
    struct Starred(u32);

    impl<'de> Deserialize<'de> for Starred {
        fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Inner;
            impl<'de> Visitor<'de> for Inner {
                type Value = Starred;

                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a star")
                }

                fn visit_newtype_struct<D: de::Deserializer<'de>>(
                    self,
                    deserializer: D,
                ) -> Result<Starred, D::Error> {
                    u32::deserialize(deserializer).map(Starred)
                }
            }
            deserializer.deserialize_newtype_struct(Star::MARKER, Inner)
        }
    }

    #[test]
    fn data_that_looks_like_a_leaf_is_written_so_it_reads_back_as_data() {
        let mut inner = BTreeMap::new();
        inner.insert("$star".to_string(), Tree::Leaf(Star(7)));
        let tree: Tree<Star> = Tree::Map(inner);
        let written = tree.write();
        assert_eq!(written, json!({ "$literal": { "$star": { "$star": 7 } } }));
        assert_eq!(Tree::<Star>::read(&written).unwrap(), tree);
    }

    #[test]
    fn an_unknown_leaf_is_refused_with_where_it_is() {
        let error = Tree::<Star>::read(&json!({ "a": [1, { "$moon": 2 }] })).unwrap_err();
        assert_eq!(
            error.to_string(),
            "a: [1]: $moon: unknown expression `$moon`"
        );
    }

    #[test]
    fn a_tree_deserializes_into_a_struct_and_hands_leaves_to_the_types_that_ask() {
        #[derive(Deserialize, Debug, PartialEq)]
        enum Shape {
            #[serde(rename = "round")]
            Round,
            Sided(u32),
        }

        #[derive(Deserialize, Debug, PartialEq)]
        struct Props {
            name: Option<String>,
            #[serde(default)]
            size: u32,
            tags: BTreeMap<String, String>,
            shapes: Vec<Shape>,
            star: Starred,
        }

        let mut tree: Tree<Star> = Tree::from(json!({
            "name": null,
            "tags": { "team": "notes" },
            "shapes": ["round", { "Sided": 3 }],
            "ignored": [1, 2, 3],
        }));
        if let Tree::Map(map) = &mut tree {
            map.insert("star".to_string(), Tree::Leaf(Star(5)));
        }
        let props: Props = from_tree(tree).unwrap();
        assert_eq!(
            props,
            Props {
                name: None,
                size: 0,
                tags: BTreeMap::from([("team".to_string(), "notes".to_string())]),
                shapes: vec![Shape::Round, Shape::Sided(3)],
                star: Starred(5),
            }
        );
    }

    #[test]
    fn a_leaf_cannot_land_in_a_field_that_did_not_ask_for_it() {
        #[derive(Deserialize, Debug)]
        struct Props {
            #[allow(dead_code)]
            name: String,
        }
        let tree: Tree<Star> =
            Tree::Map(BTreeMap::from([("name".to_string(), Tree::Leaf(Star(1)))]));
        let error = from_tree::<Props, Star>(tree).unwrap_err().to_string();
        assert_eq!(error, "a star where plain data is expected");
    }
}
