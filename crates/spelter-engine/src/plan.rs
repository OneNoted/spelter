//! The plan: what a deploy will do.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value;
use spelter_core::{Difference, Given, Inputs, Seal, Sealed, Tree};

use crate::seal::{SECRET, UNKNOWN, Veil, Veiled, show};

/// What a deploy does to one resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Declared and not yet deployed.
    Create,
    /// Declared, not in state, and found in the cloud: taken over and
    /// brought to its declared props.
    Adopt,
    /// Deployed, and its props or what it is given changed.
    Update,
    /// Changed in a way that needs a new resource: the new one is created,
    /// dependents move to it, then the old one is deleted.
    Replace,
    /// Deployed and no longer declared.
    Delete,
    /// No longer declared but marked `retain`: spelter forgets it and the
    /// cloud object stays.
    Forget,
    /// Execute a memoized action.
    Run,
    /// Read a resource without managing it.
    Read,
    /// Unchanged.
    Noop,
}

impl Action {
    /// The one-character marker used in the plan.
    pub fn symbol(self) -> &'static str {
        match self {
            Action::Create | Action::Adopt => "+",
            Action::Update => "~",
            Action::Replace => "±",
            Action::Delete | Action::Forget => "-",
            Action::Run => ">",
            Action::Read => "?",
            Action::Noop => "•",
        }
    }

    /// The past participle, for progress lines.
    pub fn done(self) -> &'static str {
        match self {
            Action::Create => "created",
            Action::Run => "ran",
            Action::Adopt => "adopted",
            Action::Update => "updated",
            Action::Replace => "replaced",
            Action::Delete => "deleted",
            Action::Forget => "retained",
            Action::Read => "read",
            Action::Noop => "unchanged",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Action::Create => "to create",
            Action::Run => "to run",
            Action::Adopt => "to adopt",
            Action::Update => "to update",
            Action::Replace => "to replace",
            Action::Delete => "to delete",
            Action::Forget => "to forget",
            Action::Read => "to read",
            Action::Noop => "unchanged",
        }
    }

    /// How much an action changes: nothing, in place, or a new resource.
    pub(crate) fn weight(self) -> u8 {
        match self {
            Action::Read | Action::Noop => 0,
            Action::Run | Action::Update => 1,
            _ => 2,
        }
    }
}

/// One prop that differs from the last deploy.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PropChange {
    /// Where the value is, for example `tags.team`.
    pub path: String,
    /// The value of the last deploy. A secret reads `<secret>`.
    pub before: Option<Value>,
    /// The new value. A secret reads `<secret>`, and a value that depends
    /// on something not deployed yet reads `<known after deploy>`.
    pub after: Option<Value>,
}

/// How what a resource is given changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantKind {
    /// Newly given.
    Granted,
    /// No longer given.
    Revoked,
    /// Still given, with different permissions or wiring.
    Changed,
}

/// One capability a resource gains, loses or keeps in another form.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct GrantChange {
    /// The field that holds the capability.
    pub field: String,
    /// The capability's name, for example `AWS.S3.GetObject`.
    pub capability: String,
    /// What it lets the code do, as a verb.
    pub may: Option<String>,
    /// The resources it is on.
    pub on: Vec<String>,
    /// What happens to it.
    pub kind: GrantKind,
    /// Permissions the binding requests from the host, or the ones being
    /// revoked. Public statements only. Wiring is never part of a grant diff.
    pub allow: Value,
    /// For an in-place policy change, the permissions it replaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_allow: Option<Value>,
}

impl fmt::Display for GrantChange {
    /// `may read Notes`, `may no longer write Notes`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let on = self.on.join(", ");
        match (&self.may, self.kind) {
            (Some(may), GrantKind::Granted) => write!(f, "may {may} {on}"),
            (Some(may), GrantKind::Revoked) => write!(f, "may no longer {may} {on}"),
            (Some(may), GrantKind::Changed) => {
                write!(f, "may {may} {on}, with changed permissions")
            }
            (None, kind) => {
                let verb = match kind {
                    GrantKind::Granted => "is given",
                    GrantKind::Revoked => "is no longer given",
                    GrantKind::Changed => "is given a different",
                };
                write!(f, "{verb} {} ({})", self.field, self.capability)?;
                if !on.is_empty() {
                    write!(f, " on {on}")?;
                }
                Ok(())
            }
        }
    }
}

/// What a deploy does to one resource, and why.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Change {
    /// The resource's ID.
    pub id: String,
    /// Its type, for example `AWS.S3.Bucket`.
    pub kind: String,
    /// The provider's public physical address, when known. Opaque engine
    /// instance IDs are omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Previous logical ID when this deploy moves the object.
    pub renamed_from: Option<String>,
    /// What happens to it.
    pub action: Action,
    /// True if the action only happens should a value that is not known
    /// yet turn out to differ. The deploy then does this or nothing.
    pub conditional: bool,
    /// The props that differ.
    pub props: Vec<PropChange>,
    /// The capabilities that differ.
    pub grants: Vec<GrantChange>,
    /// Replaced instances an earlier deploy left behind. This deploy
    /// deletes them.
    pub leftovers: usize,
}

impl Change {
    /// The change as the lines a plan shows for it, with ANSI colors if
    /// `color` is set.
    pub fn render(&self, color: bool) -> String {
        let paint = Paint { color };
        let note = match (self.action, self.conditional) {
            (Action::Forget, _) => " retained",
            (Action::Adopt, _) => " exists already",
            (_, true) => " if what it depends on changes",
            _ => "",
        };
        let mut text = format!(
            "{} {} {}{}\n",
            paint.action(self.action, self.action.symbol()),
            paint.bold(&self.id),
            paint.dim(&format!("({})", self.kind)),
            paint.dim(note),
        );
        if let Some(old) = &self.renamed_from {
            text.push_str(&format!("    renamed from {old}\n"));
        }
        if self.action != Action::Noop
            && let Some(target) = &self.target
        {
            text.push_str(&format!(
                "    {}\n",
                paint.dim(&format!("target {target:?}"))
            ));
        }
        for prop in &self.props {
            let before = prop.before.as_ref().map(compact);
            let after = prop.after.as_ref().map(compact);
            let line = match (before, after) {
                (Some(before), Some(after)) => format!("~ {}: {before} → {after}", prop.path),
                (None, Some(after)) => format!("+ {}: {after}", prop.path),
                (Some(before), None) => format!("- {}: {before}", prop.path),
                (None, None) => continue,
            };
            text.push_str(&format!("    {}\n", paint.dim(&line)));
        }
        if self.leftovers > 0 {
            let line = format!(
                "- {} replaced instance(s) left by an earlier deploy",
                self.leftovers
            );
            text.push_str(&format!("    {}\n", paint.dim(&line)));
        }
        for grant in &self.grants {
            let (mark, action) = match grant.kind {
                GrantKind::Granted => ("+", Action::Create),
                GrantKind::Revoked => ("-", Action::Delete),
                GrantKind::Changed => ("~", Action::Update),
            };
            text.push_str(&format!("    {} {grant}\n", paint.action(action, mark)));
            if let Some(previous) = &grant.previous_allow {
                text.push_str(&format!("      {previous} → {}\n", grant.allow));
            } else if !grant.allow.is_null() && !grant.allow.as_array().is_some_and(Vec::is_empty) {
                text.push_str(&format!("      {}\n", grant.allow));
            }
        }
        text
    }
}

/// One declared resource, as the plan decided it.
#[derive(Clone, Debug)]
pub(crate) struct Decided {
    /// Fresh instance to use unless the resolved address belongs to a saved generation.
    pub(crate) instance: String,
    /// For a replacement: delete the old generation first.
    pub(crate) delete_first: bool,
    /// The sealed inputs the decision was made for, if all were known. A
    /// deploy that arrives at the same inputs does what was decided.
    pub(crate) expect: Option<Inputs<Seal>>,
}

/// What the engine keeps from planning so that a deploy does what was
/// planned.
pub(crate) struct Work {
    pub(crate) document: spelter_core::Document,
    pub(crate) claims: crate::engine::Claims,
    pub(crate) reserved: crate::graph::Reservations,
    pub(crate) imports: crate::imports::Imports,
    pub(crate) migration: Option<crate::rename::Migration>,
    pub(crate) rows: BTreeMap<String, spelter_core::Row>,
    pub(crate) decided: Vec<Decided>,
    pub(crate) secrets: BTreeMap<String, Value>,
}

/// What a deploy will do, resource by resource.
///
/// A plan is a promise. A deploy made from it does what it shows. Where a
/// value was not known when the plan was made and turns out to need more
/// than was shown, the deploy stops before that resource and asks.
#[derive(serde::Serialize)]
pub struct Plan {
    /// The name of the stack.
    pub stack: String,
    /// The stage the plan is for.
    pub stage: String,
    /// One entry per resource, declared ones first in declaration order.
    pub changes: Vec<Change>,
    #[serde(skip)]
    pub(crate) work: Work,
}

impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field("stack", &self.stack)
            .field("stage", &self.stage)
            .field("changes", &self.changes)
            .finish_non_exhaustive()
    }
}

const ORDER: [Action; 8] = [
    Action::Run,
    Action::Read,
    Action::Create,
    Action::Adopt,
    Action::Update,
    Action::Replace,
    Action::Delete,
    Action::Forget,
];

impl Plan {
    /// How many resources get this action for certain.
    pub fn count(&self, action: Action) -> usize {
        self.changes
            .iter()
            .filter(|change| change.action == action && !change.conditional)
            .count()
    }

    /// True if applying the plan changes nothing.
    pub fn is_noop(&self) -> bool {
        self.changes.iter().all(|change| {
            matches!(change.action, Action::Read | Action::Noop) && change.leftovers == 0
        })
    }

    /// The change planned for one resource.
    pub fn change(&self, id: &str) -> Option<&Change> {
        self.changes.iter().find(|change| change.id == id)
    }

    /// The plan as text, with ANSI colors if `color` is set.
    pub fn render(&self, color: bool) -> String {
        let paint = Paint { color };
        let mut text = String::new();
        let mut counts: Vec<String> = ORDER
            .iter()
            .filter_map(|&action| {
                let count = self.count(action);
                (count > 0).then(|| paint.action(action, &format!("{count} {}", action.summary())))
            })
            .collect();
        for (action, message) in [(Action::Update, "may update"), (Action::Run, "may run")] {
            let count = self
                .changes
                .iter()
                .filter(|change| change.conditional && change.action == action)
                .count();
            if count > 0 {
                counts.push(paint.action(action, &format!("{count} {message}")));
            }
        }
        let headline = if counts.is_empty() {
            "no changes".to_string()
        } else {
            counts.join(", ")
        };
        text.push_str(&format!("{}: {headline}\n", paint.underline("Plan")));
        if !self.changes.is_empty() {
            text.push('\n');
        }
        for change in &self.changes {
            text.push_str(&change.render(color));
        }
        text
    }
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render(false))
    }
}

fn compact(value: &Value) -> String {
    const LONGEST: usize = 80;
    let shorten = |text: &str| -> String {
        if text.chars().count() > LONGEST {
            let head: String = text.chars().take(LONGEST - 1).collect();
            format!("{head}…")
        } else {
            text.to_string()
        }
    };
    match value {
        Value::String(text) if text == SECRET || text == UNKNOWN => text.clone(),
        // Shortened inside its quotes, so it still reads as text.
        Value::String(text) => Value::String(shorten(text)).to_string(),
        // Keep small structured values such as artifact descriptors intact.
        Value::Array(_) | Value::Object(_) => {
            let json = value.to_string();
            if json.chars().count() > 256 {
                "<see plan --json>".to_owned()
            } else {
                json
            }
        }
        other => shorten(&other.to_string()),
    }
}

/// ANSI styling that can be switched off.
#[derive(Clone, Copy, Debug)]
pub struct Paint {
    /// Whether to emit color codes.
    pub color: bool,
}

impl Paint {
    fn wrap(&self, code: &str, text: &str) -> String {
        if self.color && !text.is_empty() {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    /// Bold.
    pub fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    /// Dim.
    pub fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    /// Underlined.
    pub fn underline(&self, text: &str) -> String {
        self.wrap("4", text)
    }

    /// Red.
    pub fn red(&self, text: &str) -> String {
        self.wrap("31", text)
    }

    /// Green.
    pub fn green(&self, text: &str) -> String {
        self.wrap("32", text)
    }

    /// The color of an action.
    pub fn action(&self, action: Action, text: &str) -> String {
        match action {
            Action::Create | Action::Adopt => self.wrap("32", text),
            Action::Run | Action::Update => self.wrap("33", text),
            Action::Replace => self.wrap("35", text),
            Action::Delete | Action::Forget => self.wrap("31", text),
            Action::Read | Action::Noop => self.wrap("2", text),
        }
    }
}

/// Everything that differs between the last deploy and new inputs.
#[derive(Default)]
pub(crate) struct Diff {
    pub(crate) props: Vec<PropChange>,
    pub(crate) grants: Vec<GrantChange>,
    pub(crate) differences: Vec<Difference>,
}

impl Diff {
    /// True if something is known to differ.
    pub(crate) fn certain(&self) -> bool {
        self.differences.iter().any(|difference| difference.known)
    }

    /// True if nothing differs and nothing is unknown.
    pub(crate) fn is_empty(&self) -> bool {
        self.differences.is_empty()
    }
}

fn lift(sealed: &Sealed) -> Veiled {
    sealed.map_leaves(&mut |seal| Tree::Leaf(Veil::Seal(seal.clone())))
}

fn has_unknown(veiled: &Veiled) -> bool {
    let mut unknown = false;
    veiled.leaves(&mut |leaf| unknown |= *leaf == Veil::Unknown);
    unknown
}

struct Leaf {
    path: String,
    before: Option<Value>,
    after: Option<Value>,
    known: bool,
}

/// List the leaves that differ between two values.
fn collect(before: Option<&Veiled>, after: Option<&Veiled>, path: String, out: &mut Vec<Leaf>) {
    match (before, after) {
        (Some(before), Some(after)) if before == after => {}
        (Some(Tree::Map(before)), Some(Tree::Map(after))) => {
            let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                collect(before.get(key), after.get(key), child, out);
            }
        }
        (Some(Tree::List(before)), Some(Tree::List(after))) => {
            for index in 0..before.len().max(after.len()) {
                collect(
                    before.get(index),
                    after.get(index),
                    format!("{path}[{index}]"),
                    out,
                );
            }
        }
        (None, None) => {}
        (before, after) => out.push(Leaf {
            path,
            before: before.map(show),
            after: after.map(show),
            known: !after.is_some_and(has_unknown),
        }),
    }
}

fn grant(field: &str, before: Option<&Given<Seal>>, after: Option<&Given<Veil>>) -> GrantChange {
    let (capability, may, on, kind, allow) = match (before, after) {
        (old, Some(new)) => (
            &new.capability,
            &new.may,
            &new.on,
            if old.is_some() {
                GrantKind::Changed
            } else {
                GrantKind::Granted
            },
            show(&new.allow),
        ),
        (Some(old), None) => (
            &old.capability,
            &old.may,
            &old.on,
            GrantKind::Revoked,
            show(&lift(&old.allow)),
        ),
        (None, None) => unreachable!("a grant diff must have a source or destination"),
    };
    GrantChange {
        field: field.to_string(),
        capability: capability.clone(),
        may: may.clone(),
        on: on.clone(),
        kind,
        previous_allow: before
            .map(|old| show(&lift(&old.allow)))
            .filter(|old| old != &allow),
        allow,
    }
}

/// Compare new inputs with those of the last deploy.
pub(crate) fn diff(before: &Inputs<Seal>, after: &Inputs<Veil>) -> Diff {
    let mut diff = Diff::default();
    let mut leaves = Vec::new();
    collect(
        Some(&lift(&before.props)),
        Some(&after.props),
        String::new(),
        &mut leaves,
    );
    for leaf in leaves {
        diff.differences.push(Difference {
            path: format!("props.{}", leaf.path),
            known: leaf.known,
        });
        diff.props.push(PropChange {
            path: leaf.path,
            before: leaf.before,
            after: leaf.after,
        });
    }
    let mut fields: Vec<&String> = before.given.keys().chain(after.given.keys()).collect();
    fields.sort();
    fields.dedup();
    for field in fields {
        let (kind, known) = match (before.given.get(field), after.given.get(field)) {
            (None, Some(new)) => {
                diff.grants.push(grant(field, None, Some(new)));
                (GrantKind::Granted, true)
            }
            (Some(old), None) => {
                diff.grants.push(grant(field, Some(old), None));
                (GrantKind::Revoked, true)
            }
            (Some(old), Some(new)) => {
                let mut leaves = Vec::new();
                collect(
                    Some(&lift(&old.allow)),
                    Some(&new.allow),
                    String::new(),
                    &mut leaves,
                );
                collect(
                    Some(&lift(&old.wiring)),
                    Some(&new.wiring),
                    String::new(),
                    &mut leaves,
                );
                // The same field now holds another capability, or the same
                // one on another resource: one grant goes and one comes.
                if old.capability != new.capability || old.on != new.on {
                    diff.grants.push(grant(field, Some(old), None));
                    diff.grants.push(grant(field, None, Some(new)));
                    (GrantKind::Changed, true)
                } else if leaves.is_empty() {
                    continue;
                } else {
                    let known = leaves.iter().any(|leaf| leaf.known);
                    // A grant whose values are merely not known yet is not
                    // shown as changed; the resource is planned as "may
                    // update".
                    if known {
                        diff.grants.push(grant(field, Some(old), Some(new)));
                    }
                    (GrantKind::Changed, known)
                }
            }
            (None, None) => continue,
        };
        let _ = kind;
        diff.differences.push(Difference {
            path: format!("given.{field}"),
            known,
        });
    }
    diff
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn given(may: &str, on: &str, allow: Value) -> Given<Seal> {
        Given {
            capability: format!("Test.{may}"),
            may: Some(may.to_string()),
            on: vec![on.to_string()],
            allow: Tree::from(allow),
            wiring: Tree::Null,
        }
    }

    fn veil(inputs: &Inputs<Seal>) -> Inputs<Veil> {
        inputs
            .try_map(&mut |seal| Ok::<_, ()>(Tree::Leaf(Veil::Seal(seal.clone()))))
            .unwrap()
    }

    #[test]
    fn changed_props_are_listed_leaf_by_leaf() {
        let before = Inputs {
            props: Tree::from(
                json!({ "size": 1, "tags": { "team": "a", "env": "x" }, "list": [1, 2] }),
            ),
            given: BTreeMap::new(),
        };
        let mut after = veil(&Inputs {
            props: Tree::from(json!({ "size": 2, "tags": { "team": "a" }, "list": [1, 2, 3] })),
            given: BTreeMap::new(),
        });
        if let Tree::Map(props) = &mut after.props {
            props.insert("label".to_string(), Tree::Leaf(Veil::Unknown));
        }
        let diff = diff(&before, &after);
        let lines: Vec<String> = diff
            .props
            .iter()
            .map(|prop| format!("{} {:?} {:?}", prop.path, prop.before, prop.after))
            .collect();
        assert_eq!(
            lines,
            [
                "label None Some(String(\"<known after deploy>\"))",
                "list[2] None Some(Number(3))",
                "size Some(Number(1)) Some(Number(2))",
                "tags.env Some(String(\"x\")) None",
            ]
        );
        assert!(diff.certain());
        assert_eq!(
            diff.differences[0],
            Difference {
                path: "props.label".to_string(),
                known: false
            }
        );
    }

    #[test]
    fn grants_read_as_sentences() {
        let before = Inputs {
            props: Tree::map(),
            given: BTreeMap::from([
                ("read".to_string(), given("read", "Notes", json!(["get"]))),
                (
                    "delete".to_string(),
                    given("delete from", "Notes", json!(["delete"])),
                ),
                ("list".to_string(), given("list", "Notes", json!(["list"]))),
            ]),
        };
        let mut token = given("x", "y", json!(null));
        token.may = None;
        token.on = Vec::new();
        token.capability = "Test.Secret".to_string();
        let after = veil(&Inputs {
            props: Tree::map(),
            given: BTreeMap::from([
                ("read".to_string(), given("read", "Notes", json!(["get"]))),
                ("write".to_string(), given("write", "Notes", json!(["put"]))),
                (
                    "list".to_string(),
                    given("list", "Notes", json!(["list", "versions"])),
                ),
                ("token".to_string(), token),
            ]),
        });
        let diff = diff(&before, &after);
        let lines: Vec<String> = diff.grants.iter().map(ToString::to_string).collect();
        assert_eq!(
            lines,
            [
                "may no longer delete from Notes",
                "may list Notes, with changed permissions",
                "is given token (Test.Secret)",
                "may write Notes",
            ]
        );
        assert!(diff.props.is_empty());
    }

    #[test]
    fn equal_inputs_have_no_differences() {
        let inputs = Inputs {
            props: Tree::from(json!({ "size": 1 })),
            given: BTreeMap::from([("read".to_string(), given("read", "Notes", json!(["get"])))]),
        };
        assert!(diff(&inputs, &veil(&inputs)).is_empty());
    }
}
