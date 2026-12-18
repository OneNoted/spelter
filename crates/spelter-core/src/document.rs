//! The stack document: what a program declares, as data.
//!
//! A program in any language produces one of these, and it is all the
//! engine is given besides a way to call the program back. The written form
//! is JSON:
//!
//! ```json
//! {
//!   "spelter": 1,
//!   "stack": "notes",
//!   "stage": "prod",
//!   "resources": [
//!     { "id": "Notes", "type": "AWS.S3.Bucket", "props": { "force_destroy": true } },
//!     { "id": "Api", "type": "AWS.Lambda.Function", "props": { "url": true },
//!       "given": {
//!         "read": {
//!           "capability": "AWS.S3.GetObject", "may": "read", "on": ["Notes"],
//!           "allow": [{ "actions": ["s3:GetObject"],
//!                       "resources": [{ "$concat": [{ "$ref": ["Notes", "arn"] }, "/*"] }] }],
//!           "wiring": { "$ref": ["Notes", "name"] }
//!         }
//!       } }
//!   ],
//!   "outputs": { "url": { "$ref": ["Api", "url"] } }
//! }
//! ```
//!
//! Values are [`Expr`]s. An object with exactly one key that starts with
//! `$` is an expression; everything else is data.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{Error, Result};
use crate::expr::{Expr, Hole, SecretRef};
use crate::tree::{Tree, Written};

/// Built-in graph node for a memoized deploy action.
pub const ACTION: &str = "spelter.Action";

/// The version of the written form this crate reads and writes.
pub const FORMAT: u64 = 1;

/// Everything a program declares for one stage of one stack.
#[derive(Clone, Debug, PartialEq)]
pub struct Document {
    /// The name of the stack.
    pub stack: String,
    /// The stage the program was run for.
    pub stage: String,
    /// The resources, in the order they were declared.
    pub resources: Vec<Resource>,
    /// The values the program reports once the stack is deployed.
    pub outputs: BTreeMap<String, Expr>,
}

/// Which configured provider handles an object. The empty selection is the
/// original default. Persist it per generation so cleanup never follows a move.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local: bool,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "provider")]
    pub name: Option<String>,
}

impl ProviderConfig {
    pub fn check(&self) -> Result<()> {
        if let Some(name) = &self.name
            && !valid_name(name)
        {
            return Err(Error::invalid(format!(
                "invalid provider name {name:?}, use letters, digits, '-' and '_', starting with a letter or digit"
            )));
        }
        Ok(())
    }
}

/// What becomes of a resource's object when the resource leaves the
/// stack, or its stage is destroyed.
///
/// A program that says nothing gets [`Delete`](Self::Delete). Only the
/// program's own word on the resource is [`Destroy`](Self::Destroy): a
/// policy it inherits from a scope, or the default of its type, is not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnRemoval {
    /// Delete the object. What the service would delete along with it
    /// and the stack does not declare stops the deletion.
    #[default]
    Delete,
    /// Forget the object and leave it in the cloud.
    Retain,
    /// Delete the object together with whatever it holds, including what
    /// the stack never declared. The program said so on the resource.
    Destroy,
}

impl OnRemoval {
    /// Whether the object is left in the cloud.
    pub fn retains(self) -> bool {
        self == OnRemoval::Retain
    }
}

/// One declared resource.
#[derive(Clone, Debug, PartialEq)]
pub struct Resource {
    /// Its name within the stack: path segments joined by `/`.
    pub id: String,
    /// Its type, for example `AWS.S3.Bucket`. Written as `type`.
    pub kind: String,
    /// What becomes of its object when it leaves the stack. Written as
    /// `retain: true` or `destroy: true`, and left out for the default.
    pub on_removal: OnRemoval,
    /// Refuse replacement or deletion until a deploy lifts protection.
    pub protect: bool,
    /// Whether to take over an unowned object. None inherits the deploy flag.
    pub adopt: Option<bool>,
    /// Absolute IDs previously used by this resource, most recent first.
    pub former: Vec<String>,
    /// Read through the provider without taking ownership or writing state.
    pub lookup: bool,
    /// Select an explicitly registered configuration or the default.
    pub provider: ProviderConfig,
    /// Its props, and what it is given if it runs code.
    pub inputs: Inputs<Hole>,
}

/// What a provider is told about a resource: its props, and for a resource
/// that runs code, what that code is given.
///
/// `L` is the kind of leaf the values may hold, which depends on the phase:
/// expressions in a document, secrets once resolved, fingerprints in state.
#[derive(Clone, Debug, PartialEq)]
pub struct Inputs<L> {
    /// The props: a map.
    pub props: Tree<L>,
    /// What the resource's code is given, by the path of the field that
    /// holds each client.
    pub given: BTreeMap<String, Given<L>>,
}

/// One capability given to a resource that runs code.
///
/// The program has already worked out both halves. The engine fills in the
/// values and hands the result to the provider of the resource that runs
/// the code, which turns `allow` into permissions and `wiring` into
/// configuration. The engine does not know what either means.
#[derive(Clone, Debug, PartialEq)]
pub struct Given<L> {
    /// The name of the capability, for example `AWS.S3.GetObject`.
    pub capability: String,
    /// What the capability lets the code do, as a verb: `read`. A plan says
    /// "Api may now read Notes".
    pub may: Option<String>,
    /// The resources the capability is on.
    pub on: Vec<String>,
    /// What to allow, in the terms of the resource that runs the code.
    pub allow: Tree<L>,
    /// What the client needs when the code runs.
    pub wiring: Tree<L>,
}

impl<L> Default for Inputs<L> {
    fn default() -> Self {
        Inputs {
            props: Tree::map(),
            given: BTreeMap::new(),
        }
    }
}

impl<L> Inputs<L> {
    /// The same inputs with each leaf replaced by what `leaf` makes of it.
    pub fn try_map<M, E>(
        &self,
        leaf: &mut impl FnMut(&L) -> std::result::Result<Tree<M>, E>,
    ) -> std::result::Result<Inputs<M>, E> {
        let mut given = BTreeMap::new();
        for (path, entry) in &self.given {
            given.insert(
                path.clone(),
                Given {
                    capability: entry.capability.clone(),
                    may: entry.may.clone(),
                    on: entry.on.clone(),
                    allow: entry.allow.try_map(leaf)?,
                    wiring: entry.wiring.try_map(leaf)?,
                },
            );
        }
        Ok(Inputs {
            props: self.props.try_map(leaf)?,
            given,
        })
    }

    /// Everything as one tree, `{"props": ..., "given": {...}}`, for code
    /// that compares or walks inputs as a whole.
    pub fn to_tree(&self) -> Tree<L>
    where
        L: Clone,
    {
        let given = self
            .given
            .iter()
            .map(|(path, entry)| {
                let mut map = BTreeMap::new();
                map.insert(
                    "capability".to_string(),
                    Tree::from(entry.capability.as_str()),
                );
                if let Some(may) = &entry.may {
                    map.insert("may".to_string(), Tree::from(may.as_str()));
                }
                map.insert(
                    "on".to_string(),
                    Tree::List(entry.on.iter().map(|id| Tree::from(id.as_str())).collect()),
                );
                map.insert("allow".to_string(), entry.allow.clone());
                map.insert("wiring".to_string(), entry.wiring.clone());
                (path.clone(), Tree::Map(map))
            })
            .collect();
        Tree::Map(BTreeMap::from([
            ("props".to_string(), self.props.clone()),
            ("given".to_string(), Tree::Map(given)),
        ]))
    }

    /// Read back what [`Inputs::to_tree`] made.
    pub fn from_tree(tree: Tree<L>) -> Result<Self> {
        let Tree::Map(mut map) = tree else {
            return Err(Error::invalid("inputs must be a map"));
        };
        let props = map.remove("props").unwrap_or_else(Tree::map);
        let mut given = BTreeMap::new();
        if let Some(Tree::Map(entries)) = map.remove("given") {
            for (path, entry) in entries {
                let Tree::Map(mut entry) = entry else {
                    return Err(Error::invalid(format!("given.{path} must be a map")));
                };
                let capability = match entry.remove("capability") {
                    Some(Tree::String(name)) => name,
                    _ => {
                        return Err(Error::invalid(format!(
                            "given.{path} must name its capability"
                        )));
                    }
                };
                let may = match entry.remove("may") {
                    Some(Tree::String(may)) => Some(may),
                    _ => None,
                };
                let on = match entry.remove("on") {
                    Some(Tree::List(ids)) => ids
                        .iter()
                        .filter_map(|id| id.as_str().map(str::to_string))
                        .collect(),
                    _ => Vec::new(),
                };
                given.insert(
                    path,
                    Given {
                        capability,
                        may,
                        on,
                        allow: entry.remove("allow").unwrap_or_default(),
                        wiring: entry.remove("wiring").unwrap_or_default(),
                    },
                );
            }
        }
        Ok(Inputs { props, given })
    }
}

impl<L: Written> Inputs<L> {
    fn write_into(&self, object: &mut Map<String, Value>) {
        object.insert("props".to_string(), self.props.write());
        if self.given.is_empty() {
            return;
        }
        let given: Map<String, Value> = self
            .given
            .iter()
            .map(|(path, entry)| {
                let mut written = Map::new();
                written.insert("capability".to_string(), json!(entry.capability));
                if let Some(may) = &entry.may {
                    written.insert("may".to_string(), json!(may));
                }
                written.insert("on".to_string(), json!(entry.on));
                written.insert("allow".to_string(), entry.allow.write());
                written.insert("wiring".to_string(), entry.wiring.write());
                (path.clone(), Value::Object(written))
            })
            .collect();
        object.insert("given".to_string(), Value::Object(given));
    }

    /// The inputs as JSON: `{"props": ..., "given": {...}}`, without
    /// `given` when there is none.
    pub fn write(&self) -> Value {
        let mut object = Map::new();
        self.write_into(&mut object);
        Value::Object(object)
    }

    /// Read what [`Inputs::write`] wrote.
    pub fn read(json: &Value) -> Result<Self> {
        let props = match json.get("props") {
            None => Tree::map(),
            Some(props @ Value::Object(_)) => {
                Tree::read(props).map_err(|error| error.context("props"))?
            }
            Some(_) => return Err(Error::invalid("`props` must be an object")),
        };
        let mut given = BTreeMap::new();
        match json.get("given") {
            None => {}
            Some(Value::Object(entries)) => {
                for (path, entry) in entries {
                    let read = read_given(entry)
                        .map_err(|error| error.context(format!("given.{path}")))?;
                    given.insert(path.clone(), read);
                }
            }
            Some(_) => return Err(Error::invalid("`given` must be an object")),
        }
        Ok(Inputs { props, given })
    }
}

impl<L: Written> Serialize for Inputs<L> {
    /// The [written form](Inputs::write).
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.write().serialize(serializer)
    }
}

impl<'de, L: Written> Deserialize<'de> for Inputs<L> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Inputs::read(&Value::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// A capability is a leaf of the wiring tree. The empty path denotes a
/// single binding at the root. Reject every shape that could erase a leaf
/// while the runtime reconstructs nested groups.
pub fn check_binding_paths<T>(entries: &BTreeMap<String, T>) -> Result<()> {
    if entries.len() > 1 && entries.contains_key("") {
        return Err(Error::invalid("a root binding cannot have sibling fields"));
    }
    for path in entries.keys().filter(|path| !path.is_empty()) {
        if path.split('.').any(str::is_empty) {
            return Err(Error::invalid(format!("empty binding field in {path:?}")));
        }
        for (i, _) in path.match_indices('.') {
            let parent = &path[..i];
            if entries.contains_key(parent) {
                return Err(Error::invalid(format!(
                    "binding {parent:?} cannot also be a group containing {path:?}"
                )));
            }
        }
    }
    Ok(())
}

fn read_given<L: Written>(json: &Value) -> Result<Given<L>> {
    let capability = json
        .get("capability")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| Error::invalid("`capability` must name the capability"))?;
    let may = match json.get("may") {
        None | Some(Value::Null) => None,
        Some(Value::String(may)) => Some(may.clone()),
        Some(_) => return Err(Error::invalid("`may` must be text")),
    };
    let on = match json.get("on") {
        None => Vec::new(),
        Some(ids) => strings(ids).ok_or_else(|| Error::invalid("`on` must be a list of IDs"))?,
    };
    let part = |name: &str| -> Result<Tree<L>> {
        match json.get(name) {
            None => Ok(Tree::Null),
            Some(value) => Tree::read(value).map_err(|error| error.context(name.to_string())),
        }
    };
    Ok(Given {
        capability: capability.to_string(),
        may,
        on,
        allow: part("allow")?,
        wiring: part("wiring")?,
    })
}

fn strings(json: &Value) -> Option<Vec<String>> {
    json.as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_string))
        .collect()
}

impl Resource {
    /// Named credentials flowing to this resource, identified relative to
    /// its public props and binding fields.
    pub fn secret_inputs(&self) -> BTreeSet<crate::SecretUse> {
        self.inputs.to_tree().named_secrets()
    }

    /// The IDs of the resources this one depends on: every resource its
    /// values refer to and every resource a capability it is given is on.
    pub fn upstream(&self) -> BTreeSet<String> {
        let mut ids = BTreeSet::new();
        self.inputs.props.references(&mut ids);
        for given in self.inputs.given.values() {
            given.allow.references(&mut ids);
            given.wiring.references(&mut ids);
            ids.extend(given.on.iter().cloned());
        }
        ids.remove(&self.id);
        ids
    }
}

fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Why `id` cannot name a resource, if it cannot.
pub fn invalid_id(id: &str) -> Option<String> {
    if id.is_empty() {
        return Some("the ID is empty".to_string());
    }
    for segment in id.split('/') {
        if segment.is_empty() {
            return Some(format!("the ID {id:?} has an empty part"));
        }
        let valid = segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !valid {
            return Some(format!(
                "the ID {id:?} may only contain letters, digits, '-', '_' and '.', with '/' between parts"
            ));
        }
    }
    None
}

impl Document {
    /// An empty document for this stack and stage. Deploying it removes
    /// everything the stage holds.
    pub fn empty(stack: impl Into<String>, stage: impl Into<String>) -> Self {
        Document {
            stack: stack.into(),
            stage: stage.into(),
            resources: Vec::new(),
            outputs: BTreeMap::new(),
        }
    }

    /// The resource with this ID.
    pub fn resource(&self, id: &str) -> Option<&Resource> {
        self.resources.iter().find(|resource| resource.id == id)
    }

    /// Check everything that can be checked without a cloud or state:
    /// names, unique IDs, and that every reference names a declared
    /// resource. Fails with every problem found, one per line.
    pub fn check(&self) -> Result<()> {
        let mut problems = Vec::new();
        if !valid_name(&self.stack) {
            problems.push(format!(
                "invalid stack name {:?}: use letters, digits, '-' and '_', starting with a letter or digit",
                self.stack
            ));
        }
        if !valid_name(&self.stage) {
            problems.push(format!(
                "invalid stage name {:?}: use letters, digits, '-' and '_', starting with a letter or digit",
                self.stage
            ));
        }
        let mut ids = BTreeSet::new();
        let mut spellings = BTreeMap::new();
        for resource in &self.resources {
            if let Some(reason) = invalid_id(&resource.id) {
                problems.push(format!("{} {:?}: {reason}", resource.kind, resource.id));
            }
            if let Err(error) = check_binding_paths(&resource.inputs.given) {
                problems.push(format!("{}: {error}", resource.id));
            }
            if let Err(error) = resource.provider.check() {
                problems.push(format!("{}: {error}", resource.id));
            }
            if resource.kind == ACTION
                && (resource.on_removal != OnRemoval::Retain
                    || resource.provider.name.is_some()
                    || resource.protect
                    || resource.lookup
                    || resource.adopt.is_some()
                    || !resource.former.is_empty()
                    || resource.inputs.props.get("input").is_none())
            {
                problems.push(format!(
                    "{} is an action and must have an input and no resource lifecycle",
                    resource.id
                ));
            }
            if resource.lookup
                && (resource.adopt.is_some()
                    || resource.protect
                    || resource.on_removal != OnRemoval::Delete
                    || !resource.former.is_empty()
                    || !resource.inputs.given.is_empty())
            {
                problems.push(format!(
                    "{} is a lookup and cannot have lifecycle policies or bindings of its own",
                    resource.id
                ));
            }
            for old in &resource.former {
                if let Some(reason) = invalid_id(old) {
                    problems.push(format!(
                        "{} has an invalid former ID: {reason}",
                        resource.id
                    ));
                }
            }
            match (resource.protect, resource.on_removal) {
                (true, OnRemoval::Retain) => problems.push(format!(
                    "{:?} cannot select both retain and protect",
                    resource.id
                )),
                (true, OnRemoval::Destroy) => problems.push(format!(
                    "{:?} cannot select both destroy and protect",
                    resource.id
                )),
                _ => {}
            }
            if resource.kind.is_empty() {
                problems.push(format!("{:?} has no type", resource.id));
            }
            if !matches!(resource.inputs.props, Tree::Map(_)) {
                problems.push(format!("the props of {:?} must be a map", resource.id));
            }
            if !ids.insert(resource.id.as_str()) {
                problems.push(format!("{:?} is declared twice", resource.id));
            } else {
                let first = spellings
                    .entry(resource.id.to_ascii_lowercase())
                    .or_insert(&resource.id);
                if *first != &resource.id {
                    problems.push(format!(
                        "{first:?} and {:?} differ only in case",
                        resource.id
                    ));
                }
            }
        }
        for resource in &self.resources {
            let mut references = BTreeSet::new();
            resource.inputs.props.references(&mut references);
            for given in resource.inputs.given.values() {
                given.allow.references(&mut references);
                given.wiring.references(&mut references);
                references.extend(given.on.iter().cloned());
            }
            for reference in references {
                if reference == resource.id {
                    problems.push(format!("{} refers to itself", resource.id));
                } else if !ids.contains(reference.as_str()) {
                    problems.push(format!(
                        "{} depends on {reference}, which is not declared in this stack",
                        resource.id
                    ));
                }
            }
        }
        for (name, output) in &self.outputs {
            let mut references = BTreeSet::new();
            output.references(&mut references);
            for reference in references {
                if !ids.contains(reference.as_str()) {
                    problems.push(format!(
                        "the stack output {name:?} uses {reference}, which is not declared in this stack"
                    ));
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::invalid(problems.join("\n")))
        }
    }

    /// Check that resolving the document never calls back into its author.
    /// Named secrets are read by the host. Literal held values are not portable.
    pub fn check_closed(&self) -> Result<()> {
        self.check_portable(false)
    }

    /// The stricter form used between a dev build and its disposable host.
    /// A rebuild must not turn a local session into a live deployment or
    /// ask the parent process for its secrets or other stages' state.
    pub fn check_isolated(&self) -> Result<()> {
        self.check_portable(true)
    }

    fn check_portable(&self, isolated: bool) -> Result<()> {
        fn check(expr: &Expr, isolated: bool) -> Result<()> {
            let mut result = Ok(());
            expr.leaves(&mut |hole| {
                if result.is_err() {
                    return;
                }
                result = match hole {
                    Hole::Call(_) => Err(Error::invalid(
                        "a closed document cannot call application code",
                    )),
                    Hole::Secret(SecretRef::Held(_)) => Err(Error::invalid(
                        "a held secret is not portable. Use a named secret",
                    )),
                    Hole::Secret(_) | Hole::External(_) if isolated => Err(Error::invalid(
                        "isolated documents cannot reference host secrets or external state",
                    )),
                    Hole::Concat(parts) => parts.iter().try_for_each(|expr| check(expr, isolated)),
                    _ => Ok(()),
                };
            });
            result
        }
        self.check()?;
        for resource in &self.resources {
            if resource.kind == ACTION {
                return Err(Error::invalid(format!(
                    "{} is an application action. Build and pin its artifact first",
                    resource.id
                )));
            }
            if isolated && !resource.provider.local {
                return Err(Error::invalid(format!(
                    "{} requires a live provider",
                    resource.id
                )));
            }
            let check_input = |expr| check(expr, isolated).map_err(|e| e.context(&resource.id));
            check_input(&resource.inputs.props)?;
            for grant in resource.inputs.given.values() {
                check_input(&grant.allow)?;
                check_input(&grant.wiring)?;
            }
        }
        for (name, expr) in &self.outputs {
            check(expr, isolated).map_err(|e| e.context(format!("output {name}")))?;
        }
        Ok(())
    }

    /// The written form.
    pub fn write(&self) -> Value {
        let resources: Vec<Value> = self
            .resources
            .iter()
            .map(|resource| {
                let mut object = Map::new();
                object.insert("id".to_string(), json!(resource.id));
                object.insert("type".to_string(), json!(resource.kind));
                resource.inputs.write_into(&mut object);
                match resource.on_removal {
                    OnRemoval::Delete => {}
                    OnRemoval::Retain => {
                        object.insert("retain".to_string(), json!(true));
                    }
                    OnRemoval::Destroy => {
                        object.insert("destroy".to_string(), json!(true));
                    }
                }
                if resource.protect {
                    object.insert("protect".to_string(), json!(true));
                }
                if let Some(provider) = &resource.provider.name {
                    object.insert("provider".into(), json!(provider));
                }
                if resource.provider.local {
                    object.insert("local".into(), json!(true));
                }
                if resource.lookup {
                    object.insert("lookup".into(), json!(true));
                }
                if !resource.former.is_empty() {
                    object.insert("renamedFrom".into(), json!(resource.former));
                }
                if let Some(adopt) = resource.adopt {
                    object.insert("adopt".to_string(), json!(adopt));
                }
                Value::Object(object)
            })
            .collect();
        let outputs: Map<String, Value> = self
            .outputs
            .iter()
            .map(|(name, value)| (name.clone(), value.write()))
            .collect();
        json!({
            "spelter": FORMAT,
            "stack": self.stack,
            "stage": self.stage,
            "resources": resources,
            "outputs": outputs,
        })
    }

    /// Read the written form and [check](Document::check) the result. A
    /// document that cannot be used is refused with the reason.
    pub fn read(json: &Value) -> Result<Self> {
        let invalid = |reason: &str| Error::invalid(format!("not a stack document: {reason}"));
        let object = json
            .as_object()
            .ok_or_else(|| invalid("expected an object"))?;
        match object.get("spelter").and_then(Value::as_u64) {
            Some(FORMAT) => {}
            Some(other) => {
                return Err(Error::invalid(format!(
                    "this stack document is in format {other}; this version of spelter reads format {FORMAT}"
                )));
            }
            None => return Err(invalid("`spelter` must hold the format version")),
        }
        let text = |name: &str| -> Result<String> {
            object
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| invalid(&format!("`{name}` must be text")))
        };
        let mut resources = Vec::new();
        match object.get("resources") {
            None => {}
            Some(Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    let id = item.get("id").and_then(Value::as_str);
                    let at = match id {
                        Some(id) => format!("resource {id:?}"),
                        None => format!("resource {index}"),
                    };
                    let kind = item.get("type").and_then(Value::as_str);
                    let (Some(id), Some(kind)) = (id, kind) else {
                        return Err(Error::invalid(format!(
                            "{at}: a resource needs `id` and `type`, both text"
                        )));
                    };
                    let flag = |name: &str| match item.get(name) {
                        None => Ok(None),
                        Some(Value::Bool(value)) => Ok(Some(*value)),
                        Some(_) => Err(Error::invalid(format!(
                            "{at}: `{name}` must be true or false"
                        ))),
                    };
                    let on_removal = match (
                        flag("retain")?.unwrap_or_default(),
                        flag("destroy")?.unwrap_or_default(),
                    ) {
                        (true, true) => {
                            return Err(Error::invalid(format!(
                                "{at}: `retain` and `destroy` cannot both be true"
                            )));
                        }
                        (true, false) => OnRemoval::Retain,
                        (false, true) => OnRemoval::Destroy,
                        (false, false) => OnRemoval::Delete,
                    };
                    resources.push(Resource {
                        id: id.to_string(),
                        kind: kind.to_string(),
                        on_removal,
                        protect: flag("protect")?.unwrap_or_default(),
                        adopt: flag("adopt")?,
                        lookup: flag("lookup")?.unwrap_or_default(),
                        provider: ProviderConfig {
                            local: flag("local")?.unwrap_or_default(),
                            name: item
                                .get("provider")
                                .map(|v| {
                                    v.as_str().map(str::to_owned).ok_or_else(|| {
                                        Error::invalid(format!("{at}: provider must be text"))
                                    })
                                })
                                .transpose()?,
                        },
                        former: item
                            .get("renamedFrom")
                            .map(|v| serde_json::from_value(v.clone()))
                            .transpose()
                            .map_err(|_| {
                                Error::invalid(format!("{at}: renamedFrom must be a list of IDs"))
                            })?
                            .unwrap_or_default(),
                        inputs: Inputs::read(item).map_err(|error| error.context(at))?,
                    });
                }
            }
            Some(_) => return Err(invalid("`resources` must be a list")),
        }
        let mut outputs = BTreeMap::new();
        match object.get("outputs") {
            None | Some(Value::Null) => {}
            Some(Value::Object(entries)) => {
                for (name, value) in entries {
                    outputs.insert(
                        name.clone(),
                        Expr::read(value)
                            .map_err(|error| error.context(format!("output {name:?}")))?,
                    );
                }
            }
            Some(_) => return Err(invalid("`outputs` must be an object")),
        }
        let document = Document {
            stack: text("stack")?,
            stage: text("stage")?,
            resources,
            outputs,
        };
        document.check()?;
        Ok(document)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notes() -> Value {
        json!({
            "spelter": 1,
            "stack": "notes",
            "stage": "prod",
            "resources": [
                { "id": "Notes", "type": "AWS.S3.Bucket", "props": { "force_destroy": true }, "retain": true },
                { "id": "Api", "type": "AWS.Lambda.Function", "props": { "url": true },
                  "destroy": true,
                  "given": {
                    "read": {
                        "capability": "AWS.S3.GetObject", "may": "read", "on": ["Notes"],
                        "allow": [{ "actions": ["s3:GetObject"],
                                    "resources": [{ "$concat": [{ "$ref": ["Notes", "arn"] }, "/*"] }] }],
                        "wiring": { "$ref": ["Notes", "name"] }
                    },
                    "token": {
                        "capability": "AWS.Lambda.Secret", "on": [],
                        "allow": null,
                        "wiring": { "$secret": "NOTES_WRITE_TOKEN" }
                    }
                  } }
            ],
            "outputs": { "url": { "$ref": ["Api", "url"] } }
        })
    }

    #[test]
    fn a_document_reads_back_as_written() {
        let document = Document::read(&notes()).unwrap();
        assert_eq!(document.write(), notes());
        let api = document.resource("Api").unwrap();
        assert_eq!(api.on_removal, OnRemoval::Destroy);
        assert_eq!(
            document.resource("Notes").unwrap().on_removal,
            OnRemoval::Retain
        );
        assert_eq!(api.upstream().into_iter().collect::<Vec<_>>(), ["Notes"]);
        assert_eq!(api.inputs.given["read"].may.as_deref(), Some("read"));
        assert_eq!(Inputs::from_tree(api.inputs.to_tree()).unwrap(), api.inputs);
    }

    fn refused(edit: impl FnOnce(&mut Value)) -> String {
        let mut json = notes();
        edit(&mut json);
        Document::read(&json).unwrap_err().to_string()
    }

    #[test]
    fn case_collisions_and_missing_references_are_reported_together() {
        assert_eq!(
            refused(|json| json["resources"][0]["id"] = json!("api")),
            "\"api\" and \"Api\" differ only in case\nApi depends on Notes, which is not declared in this stack"
        );
    }

    #[test]
    fn a_bad_document_is_refused_with_the_reason() {
        assert_eq!(
            refused(|json| json["resources"][0]["protect"] = json!(true)),
            "\"Notes\" cannot select both retain and protect"
        );
        assert_eq!(
            refused(|json| json["resources"][1]["protect"] = json!(true)),
            "\"Api\" cannot select both destroy and protect"
        );
        assert_eq!(
            refused(|json| json["resources"][0]["destroy"] = json!(true)),
            "resource \"Notes\": `retain` and `destroy` cannot both be true"
        );
        assert_eq!(
            refused(|json| json["spelter"] = json!(2)),
            "this stack document is in format 2; this version of spelter reads format 1"
        );
        assert_eq!(
            refused(|json| json["stage"] = json!("-Prod")),
            "invalid stage name \"-Prod\": use letters, digits, '-' and '_', starting with a letter or digit"
        );
        assert_eq!(
            refused(|json| json["resources"][0]["id"] = json!("Api")),
            "\"Api\" is declared twice\nApi depends on Notes, which is not declared in this stack"
        );
        assert_eq!(
            refused(|json| json["resources"][0]["props"]["name"] =
                json!({ "$ref": ["Missing", "name"] })),
            "Notes depends on Missing, which is not declared in this stack"
        );
        assert_eq!(
            refused(|json| json["resources"][0]["props"]["name"] = json!({ "$unknown": 1 })),
            "resource \"Notes\": props: name: $unknown: unknown expression `$unknown`"
        );
        assert_eq!(
            refused(|json| json["resources"][1]["given"]["read"]["capability"] = json!(null)),
            "resource \"Api\": given.read: `capability` must name the capability"
        );
        assert_eq!(
            refused(|json| json["resources"][0]["id"] = json!("a b")),
            "AWS.S3.Bucket \"a b\": the ID \"a b\" may only contain letters, digits, '-', '_' and '.', with '/' between parts\nApi depends on Notes, which is not declared in this stack"
        );
        assert_eq!(
            refused(|json| json["outputs"]["other"] = json!({ "$ref": ["Gone"] })),
            "the stack output \"other\" uses Gone, which is not declared in this stack"
        );
        assert_eq!(
            refused(|json| {
                json["resources"][0].as_object_mut().unwrap().remove("type");
            }),
            "resource \"Notes\": a resource needs `id` and `type`, both text"
        );
    }
}
