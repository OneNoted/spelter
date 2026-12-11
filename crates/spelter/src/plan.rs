//! The plan: what a deploy would change.

use std::fmt;

use serde_json::Value;

use crate::output::redact;

/// What a deploy does to one resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// Declared and not yet deployed.
    Create,
    /// Deployed, and its props or bindings changed.
    Update,
    /// Changed in a way that needs a new resource: the new one is created,
    /// dependents move to it, then the old one is deleted.
    Replace,
    /// Deployed and no longer declared.
    Delete,
    /// No longer declared but marked `retain`: spelter forgets it and the
    /// cloud object stays.
    Forget,
    /// Unchanged.
    Noop,
}

impl Action {
    /// The one-character marker used in the plan.
    pub fn symbol(self) -> &'static str {
        match self {
            Action::Create => "+",
            Action::Update => "~",
            Action::Replace => "±",
            Action::Delete | Action::Forget => "-",
            Action::Noop => "•",
        }
    }

    /// The past participle, for progress lines.
    pub fn done(self) -> &'static str {
        match self {
            Action::Create => "created",
            Action::Update => "updated",
            Action::Replace => "replaced",
            Action::Delete => "deleted",
            Action::Forget => "retained",
            Action::Noop => "unchanged",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Action::Create => "to create",
            Action::Update => "to update",
            Action::Replace => "to replace",
            Action::Delete => "to delete",
            Action::Forget => "to forget",
            Action::Noop => "unchanged",
        }
    }
}

/// One prop that differs from the last deploy.
#[derive(Clone, Debug, PartialEq)]
pub struct PropChange {
    /// Where the value is, for example `tags.team`.
    pub path: String,
    /// The value of the last deploy, with secrets hidden.
    pub before: Option<Value>,
    /// The new value, with secrets hidden. A value that depends on a
    /// resource not yet deployed reads `<computed>`.
    pub after: Option<Value>,
}

/// What a deploy does to one resource, and why.
#[derive(Clone, Debug)]
pub struct Change {
    /// The fully qualified name of the resource.
    pub fqn: String,
    /// Its type, for example `AWS.S3.Bucket`.
    pub resource_type: String,
    /// What happens to it.
    pub action: Action,
    /// The props that differ, for updates and replacements.
    pub props: Vec<PropChange>,
}

/// What a deploy would change, resource by resource.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The name of the stack.
    pub stack: String,
    /// The stage the plan is for.
    pub stage: String,
    /// One entry per resource, declared ones first in declaration order.
    pub changes: Vec<Change>,
}

const ORDER: [Action; 6] = [
    Action::Create,
    Action::Update,
    Action::Replace,
    Action::Delete,
    Action::Forget,
    Action::Noop,
];

impl Plan {
    /// How many resources get this action.
    pub fn count(&self, action: Action) -> usize {
        self.changes
            .iter()
            .filter(|change| change.action == action)
            .count()
    }

    /// True if applying the plan would change nothing.
    pub fn is_noop(&self) -> bool {
        self.changes
            .iter()
            .all(|change| change.action == Action::Noop)
    }

    /// The change planned for one resource.
    pub fn change(&self, fqn: &str) -> Option<&Change> {
        self.changes.iter().find(|change| change.fqn == fqn)
    }

    /// The plan as text, with ANSI colors if `color` is set.
    pub fn render(&self, color: bool) -> String {
        let paint = Paint { color };
        let mut text = String::new();
        let counts: Vec<String> = ORDER
            .iter()
            .filter(|action| **action != Action::Noop)
            .filter_map(|&action| {
                let count = self.count(action);
                (count > 0).then(|| paint.action(action, &format!("{count} {}", action.summary())))
            })
            .collect();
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
            let note = if change.action == Action::Forget {
                " retained"
            } else {
                ""
            };
            text.push_str(&format!(
                "{} {} {}{note}\n",
                paint.action(change.action, change.action.symbol()),
                paint.bold(&change.fqn),
                paint.dim(&format!("({})", change.resource_type)),
            ));
            for prop in &change.props {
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
    let text = value.to_string();
    if text.chars().count() > 60 {
        let head: String = text.chars().take(57).collect();
        format!("{head}...")
    } else {
        text
    }
}

/// ANSI styling that can be switched off.
pub(crate) struct Paint {
    pub(crate) color: bool,
}

impl Paint {
    fn wrap(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub(crate) fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    pub(crate) fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    pub(crate) fn underline(&self, text: &str) -> String {
        self.wrap("4", text)
    }

    pub(crate) fn red(&self, text: &str) -> String {
        self.wrap("31", text)
    }

    pub(crate) fn green(&self, text: &str) -> String {
        self.wrap("32", text)
    }

    pub(crate) fn action(&self, action: Action, text: &str) -> String {
        match action {
            Action::Create => self.wrap("32", text),
            Action::Update => self.wrap("33", text),
            Action::Replace => self.wrap("35", text),
            Action::Delete | Action::Forget => self.wrap("31", text),
            Action::Noop => self.wrap("2", text),
        }
    }
}

/// List the leaves that differ between two JSON values.
pub(crate) fn prop_changes(before: &Value, after: &Value) -> Vec<PropChange> {
    let mut changes = Vec::new();
    collect(before, after, String::new(), &mut changes);
    changes
}

fn collect(before: &Value, after: &Value, path: String, changes: &mut Vec<PropChange>) {
    if before == after {
        return;
    }
    if let (Some(before), Some(after)) = (plain_object(before), plain_object(after)) {
        let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
        keys.sort();
        keys.dedup();
        for key in keys {
            let child = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            match (before.get(key), after.get(key)) {
                (Some(before), Some(after)) => collect(before, after, child, changes),
                (before, after) => changes.push(PropChange {
                    path: child,
                    before: before.map(redact),
                    after: after.map(redact),
                }),
            }
        }
        return;
    }
    if let (Value::Array(before), Value::Array(after)) = (before, after) {
        for index in 0..before.len().max(after.len()) {
            let child = format!("{path}[{index}]");
            match (before.get(index), after.get(index)) {
                (Some(before), Some(after)) => collect(before, after, child, changes),
                (before, after) => changes.push(PropChange {
                    path: child,
                    before: before.map(redact),
                    after: after.map(redact),
                }),
            }
        }
        return;
    }
    changes.push(PropChange {
        path,
        before: Some(redact(before)),
        after: Some(redact(after)),
    });
}

/// List what differs between the bindings of the last deploy and the new
/// ones, under the path `bindings`.
pub(crate) fn binding_changes(before: &[Value], after: &[Value]) -> Vec<PropChange> {
    let mut changes = Vec::new();
    collect(
        &Value::Array(before.to_vec()),
        &Value::Array(after.to_vec()),
        "bindings".to_string(),
        &mut changes,
    );
    changes
}

/// An object that is data, not a wrapped secret or an unresolved output.
fn plain_object(value: &Value) -> Option<&serde_json::Map<String, Value>> {
    let map = value.as_object()?;
    let wrapper = map.len() == 1 && map.keys().any(|key| key.starts_with("$spelter."));
    (!wrapper).then_some(map)
}
