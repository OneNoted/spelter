//! The declaration graph. A graph may contain unresolved expressions. Only
//! a saved plan supplies concrete targets for checking a permission policy.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spelter_core::{
    Description, Document, Error, External, Hole, InputLink, Inputs, Inspection, Provider,
    ProviderConfig, Resource, Result, Seal, Sealed, SecretUse, Tree,
};

use crate::{Providers, drift};

mod policy;
pub use policy::{PolicyVerdict, PolicyViolation};

/// Access requested by the last confirmed generation and its replacement.
/// No report means that side has no resource. An absent `additional` value
/// inside a report means that the provider did not disclose its permissions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessChange {
    pub before: Option<AccessReport>,
    pub after: Option<AccessReport>,
    /// The request cannot be shown to stay within the previous grants.
    pub requires_review: bool,
    /// Some inputs are only known after the upstream resource is applied.
    pub unresolved: bool,
}

impl AccessChange {
    pub(crate) fn compare(
        previous: Option<&spelter_core::Generation>,
        after: Option<AccessReport>,
        unresolved: bool,
        retargeted: bool,
    ) -> Option<Self> {
        let before = previous.map(|row| {
            AccessReport::from_inputs(
                row.inputs(),
                row.access().map(ToOwned::to_owned),
                row.secret_inputs().clone(),
            )
        });
        let empty = |a: &AccessReport| {
            a.bindings.is_empty()
                && a.secrets.is_empty()
                && a.additional
                    .as_ref()
                    .is_some_and(|v| v.as_object().is_some_and(|o| o.is_empty()))
        };
        if !unresolved
            && ((before == after && !retargeted)
                || before.as_ref().is_none_or(empty) && after.as_ref().is_none_or(empty))
        {
            return None;
        }
        let requires_review = unresolved
            || after.as_ref().is_some_and(|next| {
                !empty(next)
                    && (retargeted || before.as_ref().is_none_or(|old| !next.covered_by(old)))
            });
        Some(Self {
            before,
            after,
            requires_review,
            unresolved,
        })
    }
}

/// One call to the declaring API. Multiple callers may request the same resource.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceLocation {
    /// A binding field or group within the resource. Absent for the call
    /// that declared the resource itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
    pub file: String,
    pub line: u32,
    pub column: u32,
}

pub type Sources = BTreeMap<String, BTreeSet<SourceLocation>>;

/// The exact permissions supplied to the provider, separate from the
/// application author's description of them.
#[derive(Clone, Debug, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessReport {
    /// Statements keyed by the Rust binding's field path.
    pub bindings: BTreeMap<String, Value>,
    /// Which named credentials flow into which fields, never their material.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub secrets: BTreeSet<SecretUse>,
    /// Where a secret is joined to other text, that text with the secret
    /// named in place of its value, such as `Bearer <secret TOKEN>`, by
    /// JSON pointer. What a reviewer reads; comparisons go by the
    /// statements and the secrets, which a record of an earlier deploy
    /// also has.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub joined: BTreeMap<String, String>,
    /// Additional requests made by the provider. None means unreported.
    pub additional: Option<Value>,
}

/// Name the secrets in what a plan shows of each grant: the statements
/// the resource is given now from its declaration, which also has the text
/// a secret is joined to, and those it had from the record of the last
/// deploy, which has the names. Where the plan reads `<secret>`, a
/// secret is sealed: a plain value is shown as it is.
pub(crate) fn name_secrets_in_grants(
    grants: &mut [crate::plan::GrantChange],
    resource: Option<&Resource>,
    previous: Option<&spelter_core::Generation>,
) {
    fn rename(value: &mut Value, pointer: &str, name: &dyn Fn(&str) -> String) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    let escaped = key.replace('~', "~0").replace('/', "~1");
                    rename(child, &format!("{pointer}/{escaped}"), name);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter_mut().enumerate() {
                    rename(child, &format!("{pointer}/{index}"), name);
                }
            }
            Value::String(text) if text == crate::SECRET => *text = name(pointer),
            _ => {}
        }
    }
    let now = resource.map(|r| (r.secret_inputs(), joined_in_permissions(r)));
    let before = previous.map(spelter_core::Generation::secret_inputs);
    let named_now = |pointer: &str| match &now {
        Some((secrets, joined)) => joined
            .get(pointer)
            .cloned()
            .unwrap_or_else(|| secret_at(pointer, secrets)),
        None => crate::SECRET.to_owned(),
    };
    let named_before = |pointer: &str| match before {
        Some(secrets) => secret_at(pointer, secrets),
        None => crate::SECRET.to_owned(),
    };
    for grant in grants {
        let escaped = grant.field.replace('~', "~0").replace('/', "~1");
        let pointer = format!("/given/{escaped}/allow");
        if grant.kind == crate::plan::GrantKind::Revoked {
            rename(&mut grant.allow, &pointer, &named_before);
        } else {
            rename(&mut grant.allow, &pointer, &named_now);
        }
        if let Some(previous) = &mut grant.previous_allow {
            rename(previous, &pointer, &named_before);
        }
    }
}

/// The text each secret in a permission statement is joined to, by
/// pointer. Only permissions: a secret in a prop or in wiring is not
/// something a reviewer approves as access.
pub(crate) fn joined_in_permissions(resource: &Resource) -> BTreeMap<String, String> {
    resource
        .inputs
        .to_tree()
        .joined_secrets()
        .into_iter()
        .filter(|(pointer, _)| {
            pointer.starts_with("/given/") && pointer.split('/').nth(3) == Some("allow")
        })
        .collect()
}

/// The policy treats provider statements as opaque JSON. Compare exactly
/// the representation given to Lean, including the sign of a floating zero.
/// Applications can enable serde_json's preserve_order feature.
pub(crate) fn canonical_statement(value: &Value) -> String {
    let mut sorted = value.clone();
    sorted.sort_all_objects();
    sorted.to_string()
}

pub(crate) fn same_statement(left: Option<&Value>, right: Option<&Value>) -> bool {
    left.map(canonical_statement) == right.map(canonical_statement)
}

fn public(value: &Sealed) -> Value {
    value
        .map_leaves::<std::convert::Infallible>(&mut |_| Tree::from(crate::SECRET))
        .as_plain()
        .unwrap_or_default()
}

/// What a reviewer reads in place of a secret at `pointer`: the names of
/// the secrets that flow there, as `<secret TOKEN>`, so that two secrets
/// in one statement are told apart. `<secret>` where none is named, as
/// for a value the program holds.
pub(crate) fn secret_at(pointer: &str, secrets: &BTreeSet<SecretUse>) -> String {
    let names: BTreeSet<&str> = secrets
        .iter()
        .filter(|used| used.pointer == pointer)
        .map(|used| used.name.as_str())
        .collect();
    if names.is_empty() {
        crate::SECRET.to_owned()
    } else {
        format!(
            "<secret {}>",
            names.into_iter().collect::<Vec<_>>().join(", ")
        )
    }
}

/// [`public`], with each secret named by [`secret_at`]. `pointer` is where
/// `value` sits among the inputs, such as `/given/token/allow`.
pub(crate) fn public_named(value: &Sealed, pointer: &str, secrets: &BTreeSet<SecretUse>) -> Value {
    fn walk(value: &Sealed, pointer: &str, secrets: &BTreeSet<SecretUse>) -> Value {
        match value {
            Tree::Map(map) => Value::Object(
                map.iter()
                    .map(|(key, child)| {
                        let escaped = key.replace('~', "~0").replace('/', "~1");
                        (
                            key.clone(),
                            walk(child, &format!("{pointer}/{escaped}"), secrets),
                        )
                    })
                    .collect(),
            ),
            Tree::List(items) => Value::Array(
                items
                    .iter()
                    .enumerate()
                    .map(|(index, child)| walk(child, &format!("{pointer}/{index}"), secrets))
                    .collect(),
            ),
            Tree::Leaf(_) => Value::String(secret_at(pointer, secrets)),
            Tree::String(text) => Value::String(crate::seal::literal(text)),
            plain => public(plain),
        }
    }
    walk(value, pointer, secrets)
}

impl AccessReport {
    pub(crate) fn new(
        resource: &Resource,
        inputs: &Inputs<Seal>,
        description: &Description,
    ) -> Self {
        let mut report =
            Self::from_inputs(inputs, description.access.clone(), resource.secret_inputs());
        report.joined = joined_in_permissions(resource);
        report
    }

    /// From what a record of a deploy keeps: the statements, with each
    /// secret named, and the secrets, but not the text a secret was
    /// joined to.
    fn from_inputs(
        inputs: &Inputs<Seal>,
        additional: Option<Value>,
        secrets: BTreeSet<SecretUse>,
    ) -> Self {
        Self {
            bindings: inputs
                .given
                .iter()
                .map(|(field, g)| {
                    let escaped = field.replace('~', "~0").replace('/', "~1");
                    let pointer = format!("/given/{escaped}/allow");
                    (field.clone(), public_named(&g.allow, &pointer, &secrets))
                })
                .collect(),
            secrets,
            joined: BTreeMap::new(),
            additional,
        }
    }
}

/// Record what the provider actually requested at confirmation. Recomputing
/// old access with a newer provider can hide changes in implicit grants.
pub(crate) fn confirmed(
    provider: &dyn Provider,
    identity: spelter_core::Identity<'_>,
    generation: &spelter_core::Generation,
) -> Result<Option<Value>> {
    let target = provider.physical_key(identity, &generation.inputs().props)?;
    Ok(inspect(
        provider,
        generation.inputs(),
        &target,
        generation.destination(),
    )
    .access)
}

pub(crate) fn inspect(
    provider: &dyn Provider,
    inputs: &Inputs<Seal>,
    target: &str,
    destination: Option<&str>,
) -> Description {
    let mut private_wiring = false;
    for grant in inputs.given.values() {
        grant.wiring.leaves(&mut |_| private_wiring = true);
    }
    provider.describe(&Inspection {
        props: &public(&inputs.props),
        target: Some(target),
        destination,
        private_wiring,
    })
}

/// A value supplied by a different stack or stage and the JSON pointer
/// where that public value is consumed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportUse {
    pub reference: External,
    pub pointer: String,
}

fn external_inputs(expr: &spelter_core::Expr) -> BTreeSet<ImportUse> {
    let mut imports = BTreeSet::new();
    expr.visit_sources(|source, pointer, _| {
        if let Hole::External(reference) = source {
            imports.insert(ImportUse {
                reference: reference.clone(),
                pointer: pointer.to_string(),
            });
        }
    });
    imports
}

#[derive(Clone, Debug, Serialize)]
pub struct GraphNode {
    pub kind: String,
    #[serde(flatten)]
    pub provider: ProviderConfig,
    pub version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    pub lookup: bool,
    pub on_removal: spelter_core::OnRemoval,
    pub protect: bool,
    pub adopt: Option<bool>,
    pub sources: BTreeSet<SourceLocation>,
    pub imports: BTreeSet<ImportUse>,
    /// An actual grant or request, never just the capability's `may` label.
    pub access: AccessReport,
    pub label: Option<String>,
    pub artifacts: BTreeMap<String, String>,
    pub unpinned: Vec<String>,
}

/// An edge points from a dependent to its dependency. Empty inputs indicate
/// ordering or an explicit capability with no attribute reference.
#[derive(Clone, Debug, Serialize)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub inputs: Vec<InputLink>,
    pub bindings: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Graph {
    pub format: &'static str,
    pub stack: String,
    pub stage: String,
    pub resolved: bool,
    pub nodes: BTreeMap<String, GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// For each exported value, the resources that contribute to it.
    pub outputs: BTreeMap<String, Vec<InputLink>>,
    /// Cross-stage references in the stack outputs.
    pub imported_outputs: BTreeSet<ImportUse>,
    /// Named secret references in the stack outputs.
    pub secret_outputs: BTreeSet<SecretUse>,
}

#[derive(Debug, Serialize)]
pub struct Explanation<'a> {
    pub nodes: BTreeMap<&'a str, &'a GraphNode>,
    pub dependencies: Vec<&'a GraphEdge>,
    pub consumers: Vec<&'a GraphEdge>,
    pub affected: BTreeSet<&'a str>,
    pub outputs: BTreeSet<&'a str>,
}

pub(crate) struct Details {
    pub version: Option<u32>,
    pub target: Option<String>,
    pub destination: Option<String>,
    pub description: Description,
    pub access: AccessReport,
}

fn private(expr: &spelter_core::Expr) -> bool {
    let mut any = false;
    expr.visit_sources(|source, _, _| any |= matches!(source, Hole::Secret(_)));
    any
}

impl Graph {
    /// Inspect a declaration without planning or consulting state. Provider
    /// inspection receives symbolic expressions and cannot resolve credentials.
    pub fn declared(doc: &Document, providers: &Providers, sources: &Sources) -> Result<Self> {
        Self::assemble(doc, sources, false, |r| {
            let provider = providers.select(&r.kind, &r.provider);
            let description = provider
                .map(|p| {
                    p.describe(&Inspection {
                        props: &r.inputs.props.write(),
                        target: None,
                        destination: None,
                        private_wiring: r.inputs.given.values().any(|g| private(&g.wiring)),
                    })
                })
                .unwrap_or_default();
            Details {
                version: provider.map(|p| p.version()),
                target: None,
                destination: None,
                access: AccessReport {
                    joined: joined_in_permissions(r),
                    secrets: r.secret_inputs(),
                    bindings: r
                        .inputs
                        .given
                        .iter()
                        .map(|(field, g)| (field.clone(), g.allow.write()))
                        .collect(),
                    additional: description.access.clone(),
                },
                description,
            }
        })
    }

    pub(crate) fn assemble(
        doc: &Document,
        sources: &Sources,
        resolved: bool,
        details: impl Fn(&Resource) -> Details,
    ) -> Result<Self> {
        doc.check()?;
        let mut nodes = BTreeMap::new();
        let mut edges = Vec::new();
        for resource in &doc.resources {
            let info = details(resource);
            let external = external_inputs(&resource.inputs.to_tree());
            let mut inputs = BTreeMap::<String, Vec<InputLink>>::new();
            for link in drift::links(resource) {
                inputs
                    .entry(link.source.resource.clone())
                    .or_default()
                    .push(link);
            }
            for to in resource.upstream() {
                let bindings = resource
                    .inputs
                    .given
                    .iter()
                    .filter(|(_, g)| g.on.contains(&to))
                    .map(|(field, _)| field.clone())
                    .collect();
                edges.push(GraphEdge {
                    from: resource.id.clone(),
                    inputs: inputs.remove(&to).unwrap_or_default(),
                    to,
                    bindings,
                });
            }
            nodes.insert(
                resource.id.clone(),
                GraphNode {
                    kind: resource.kind.clone(),
                    provider: resource.provider.clone(),
                    version: info.version,
                    target: info.target,
                    destination: info.destination,
                    lookup: resource.lookup,
                    on_removal: resource.on_removal,
                    protect: resource.protect,
                    adopt: resource.adopt,
                    sources: sources.get(&resource.id).cloned().unwrap_or_default(),
                    imports: external,
                    label: info.description.label,
                    artifacts: info.description.artifacts,
                    unpinned: info.description.unpinned,
                    access: info.access,
                },
            );
        }
        edges.sort_by(|a, b| (&a.from, &a.to).cmp(&(&b.from, &b.to)));
        let outputs = doc
            .outputs
            .iter()
            .map(|(name, expr)| (name.clone(), drift::links_in(expr)))
            .collect();
        let exported = Tree::Map(doc.outputs.clone());
        Ok(Self {
            format: "spelter.graph.v1",
            stack: doc.stack.clone(),
            stage: doc.stage.clone(),
            resolved,
            nodes,
            edges,
            outputs,
            secret_outputs: exported.named_secrets(),
            imported_outputs: external_inputs(&exported),
        })
    }

    /// Select a resource or a scope. An optional attribute path narrows the
    /// first hop to consumers of that field. Later hops are conservative
    /// because only the provider knows how inputs affect its outputs.
    pub fn explain(&self, id: &str, field: &[String]) -> Result<Explanation<'_>> {
        let prefix = format!("{id}/");
        let nodes = self
            .nodes
            .iter()
            .filter(|(k, _)| *k == id || k.starts_with(&prefix))
            .map(|(k, node)| (k.as_str(), node))
            .collect::<BTreeMap<_, _>>();
        if nodes.is_empty() {
            return Err(Error::invalid(format!("no resource or scope named {id:?}")));
        }
        let matches = |link: &InputLink| {
            field.starts_with(&link.source.path) || link.source.path.starts_with(field)
        };
        let dependencies = self
            .edges
            .iter()
            .filter(|e| nodes.contains_key(e.from.as_str()))
            .collect();
        let consumers = self
            .edges
            .iter()
            .filter(|e| {
                nodes.contains_key(e.to.as_str())
                    && (field.is_empty() || e.inputs.iter().any(matches))
            })
            .collect::<Vec<_>>();
        let mut downstream = BTreeMap::<&str, Vec<&str>>::new();
        for edge in &self.edges {
            downstream.entry(&edge.to).or_default().push(&edge.from);
        }
        let mut affected = BTreeSet::new();
        let mut pending = consumers
            .iter()
            .map(|edge| edge.from.as_str())
            .collect::<Vec<_>>();
        while let Some(next) = pending.pop() {
            if affected.insert(next)
                && let Some(more) = downstream.get(next)
            {
                pending.extend(more);
            }
        }
        let outputs = self
            .outputs
            .iter()
            .filter(|(_, links)| {
                links.iter().any(|link| {
                    affected.contains(link.source.resource.as_str())
                        || (nodes.contains_key(link.source.resource.as_str()) && matches(link))
                })
            })
            .map(|(name, _)| name.as_str())
            .collect();
        Ok(Explanation {
            nodes,
            dependencies,
            consumers,
            affected,
            outputs,
        })
    }

    /// Graphviz input with quoted identifiers and no application-controlled
    /// HTML labels. A dependency arrow has the same direction as a JSON edge.
    pub fn dot(&self) -> String {
        use std::fmt::Write;
        let quote = |s: &str| Value::String(s.to_string()).to_string();
        let mut out = String::from(
            "digraph stack {\n  rankdir=LR;\n  node [shape=box, style=rounded];\n  edge [fontsize=10];\n",
        );
        for (id, node) in &self.nodes {
            let label = format!("{id}\n{}", node.label.as_deref().unwrap_or(&node.kind));
            let style = if node.lookup { ", style=dashed" } else { "" };
            let _ = writeln!(out, "  {} [label={}{style}];", quote(id), quote(&label));
        }
        for edge in &self.edges {
            let _ = write!(out, "  {} -> {}", quote(&edge.from), quote(&edge.to));
            if !edge.bindings.is_empty() {
                let fields = quote(&edge.bindings.join("\n"));
                let _ = write!(out, " [label={fields}, penwidth=1.5]");
            } else if edge.inputs.is_empty() {
                out.push_str(" [style=dotted]");
            } else {
                let paths = edge
                    .inputs
                    .iter()
                    .map(|link| link.source.path.join("."))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = write!(out, " [tooltip={}]", quote(&paths));
            }
            out.push_str(";\n");
        }
        out.push_str("}\n");
        out
    }

    /// Project only what runtime permissions can change. Instructions to
    /// delete, build, or mutate objects are checked separately by the approval.
    pub fn permissions(&self) -> Permissions {
        Permissions {
            format: policy::FORMAT.into(),
            stack: self.stack.clone(),
            stage: self.stage.clone(),
            resolved: self.resolved,
            secret_outputs: self.secret_outputs.clone(),
            imported_outputs: self.imported_outputs.clone(),
            resources: self
                .nodes
                .iter()
                .map(|(id, n)| {
                    (
                        id.clone(),
                        Permission {
                            kind: n.kind.clone(),
                            lookup: n.lookup,
                            imports: n.imports.clone(),
                            provider: n.provider.clone(),
                            version: n.version,
                            destination: n.destination.clone(),
                            target: n.target.clone(),
                            access: n.access.clone(),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// A conservative allowlist for a specific stage. New resources, changed
/// targets and modified provider statements require review. Removing a
/// resource or a whole binding is allowed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    pub format: String,
    pub stack: String,
    pub stage: String,
    pub resolved: bool,
    pub resources: BTreeMap<String, Permission>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub imported_outputs: BTreeSet<ImportUse>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub secret_outputs: BTreeSet<SecretUse>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permission {
    pub kind: String,
    #[serde(default)]
    pub lookup: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub imports: BTreeSet<ImportUse>,
    #[serde(flatten)]
    pub provider: ProviderConfig,
    pub version: Option<u32>,
    pub destination: Option<String>,
    pub target: Option<String>,
    pub access: AccessReport,
}
