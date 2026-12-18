//! Offline inspection. All three commands share the public graph projection.
use std::io::{self, Write};
use std::path::Path;

use crate::{AccessReport, App, Error, Graph, GraphNode, Options, Permissions, Result, SavedPlan};

use super::{print_json, read_saved, write_report};

pub(super) async fn load(app: &App, options: &Options, file: Option<&Path>) -> Result<Graph> {
    match file {
        Some(file) => read_saved(file, app, options)?.graph(),
        None => app.graph(options).await,
    }
}

pub(super) fn check(
    saved: &SavedPlan,
    path: Option<&Path>,
    proof: bool,
    json: bool,
) -> Result<Option<crate::PolicyVerdict>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let policy: Permissions = serde_json::from_slice(&std::fs::read(path)?)?;
    let requested = saved.permissions()?;
    let verdict = requested.compare(&policy);
    if let Err(error) = verdict.check_with(crate::advice::rust) {
        if json {
            print_json(&serde_json::json!({
                "approval": saved.digest(), "policy": true, "policy_verdict": verdict, "proof": false
            }))?;
        }
        return Err(error);
    }
    if proof {
        requested.prove_with(&policy, crate::advice::rust)?;
    }
    Ok(Some(verdict))
}

fn origin(
    out: &mut dyn Write,
    config: &crate::ProviderConfig,
    destination: Option<&str>,
    lookup: bool,
) -> io::Result<()> {
    if config.local || config.name.is_some() {
        let local = if config.local { "local " } else { "" };
        let name = config.name.as_deref().unwrap_or("default");
        writeln!(out, "  provider  {local}{name}")?;
    }
    if let Some(address) = destination {
        writeln!(out, "  destination  {address}")?;
    }
    if lookup {
        writeln!(out, "  read-only lookup")?;
    }
    Ok(())
}

fn imports(
    out: &mut dyn Write,
    imports: &std::collections::BTreeSet<crate::ImportUse>,
) -> io::Result<()> {
    for usage in imports {
        let crate::External {
            stack,
            stage,
            source,
        } = &usage.reference;
        let key = match source {
            crate::ImportSource::Output(name) => format!("output {name:?}"),
            crate::ImportSource::Resource { id, kind } => format!("{kind} {id:?}"),
        };
        writeln!(out, "  import {stack}/{stage} {key} → {}", usage.pointer)?;
    }
    Ok(())
}

fn node(out: &mut dyn Write, id: &str, n: &GraphNode) -> io::Result<()> {
    writeln!(out, "{id}  {}", n.label.as_deref().unwrap_or(&n.kind))?;
    origin(out, &n.provider, n.destination.as_deref(), n.lookup)?;
    imports(out, &n.imports)?;
    if let Some(target) = &n.target {
        writeln!(out, "  target  {target}")?;
    }
    for source in n.sources.iter().filter(|s| s.binding.is_none()) {
        writeln!(out, "  {}:{}:{}", source.file, source.line, source.column)?;
    }
    for name in &n.unpinned {
        writeln!(out, "  {name}  unpinned")?;
    }
    for (name, digest) in &n.artifacts {
        writeln!(out, "  {name}  {digest}")?;
    }
    Ok(())
}

fn access(out: &mut dyn Write, a: &AccessReport, lookup: bool) -> io::Result<()> {
    for (field, allow) in &a.bindings {
        writeln!(out, "  {field}  {allow}")?;
    }
    for secret in &a.secrets {
        match a.joined.get(&secret.pointer) {
            Some(text) => writeln!(
                out,
                "  secret {:?} → {} in {text:?}",
                secret.name, secret.pointer
            )?,
            None => writeln!(out, "  secret {:?} → {}", secret.name, secret.pointer)?,
        }
    }
    match &a.additional {
        None => writeln!(out, "  provider permissions unreported")?,
        Some(value) if value.as_object().is_some_and(|o| o.is_empty()) => {
            if !lookup && a.bindings.is_empty() && a.secrets.is_empty() {
                writeln!(out, "  no runtime grants")?;
            }
        }
        Some(value) => writeln!(out, "  provider  {value}")?,
    }
    Ok(())
}

pub(super) fn graph(g: &Graph, json: bool, dot: bool) -> Result<()> {
    if json {
        return print_json(&serde_json::to_value(g)?);
    }
    if dot {
        return write_report(|out| write!(out, "{}", g.dot()));
    }
    write_report(|out| {
        writeln!(
            out,
            "{} / {}  {} resources",
            g.stack,
            g.stage,
            g.nodes.len()
        )?;
        imports(out, &g.imported_outputs)?;
        for (id, n) in &g.nodes {
            node(out, id, n)?;
            let upstream = g
                .edges
                .iter()
                .filter(|e| &e.from == id)
                .map(|e| e.to.as_str())
                .collect::<Vec<_>>();
            if !upstream.is_empty() {
                writeln!(out, "  needs  {}", upstream.join(", "))?;
            }
        }
        Ok(())
    })
}

pub(super) fn explain(g: &Graph, id: &str, field: Option<String>, json: bool) -> Result<()> {
    let path = field
        .as_deref()
        .map(|s| s.split('.').map(str::to_string).collect::<Vec<_>>())
        .unwrap_or_default();
    if path.iter().any(String::is_empty) {
        return Err(Error::invalid("use a non-empty attribute path"));
    }
    let info = g.explain(id, &path)?;
    if json {
        return print_json(&serde_json::to_value(info)?);
    }
    write_report(|out| {
        for (id, n) in info.nodes {
            node(out, id, n)?;
            let dependencies = || info.dependencies.iter().filter(|edge| edge.from == id);
            for source in &n.sources {
                let Some(field) = &source.binding else {
                    continue;
                };
                let targets = dependencies()
                    .filter(|edge| edge.bindings.contains(field))
                    .map(|edge| edge.to.as_str())
                    .collect::<Vec<_>>();
                let target = if targets.is_empty() {
                    String::new()
                } else {
                    format!(" → {}", targets.join(", "))
                };
                writeln!(
                    out,
                    "  {field}{target}  {}:{}:{}",
                    source.file, source.line, source.column
                )?;
            }
            for secret in &n.access.secrets {
                writeln!(out, "  secret {:?} → {}", secret.name, secret.pointer)?;
            }
            for edge in dependencies() {
                if edge.bindings.is_empty()
                    || edge
                        .bindings
                        .iter()
                        .any(|field| !n.sources.iter().any(|s| s.binding.as_ref() == Some(field)))
                {
                    writeln!(out, "  needs  {}", edge.to)?;
                }
            }
            if n.access.additional.is_none() && !n.lookup {
                writeln!(out, "  provider permissions unreported")?;
            }
        }
        for edge in info.consumers {
            writeln!(out, "  used by  {}", edge.from)?;
            for field in &edge.bindings {
                for source in g.nodes[&edge.from]
                    .sources
                    .iter()
                    .filter(|s| s.binding.as_ref() == Some(field))
                {
                    writeln!(
                        out,
                        "    {field}  {}:{}:{}",
                        source.file, source.line, source.column
                    )?;
                }
            }
            for input in &edge.inputs {
                if path.starts_with(&input.source.path) || input.source.path.starts_with(&path) {
                    writeln!(
                        out,
                        "    {}.{} → {}{}",
                        edge.to,
                        input.source.path.join("."),
                        edge.from,
                        input.pointer
                    )?;
                }
            }
        }
        if !info.affected.is_empty() {
            writeln!(
                out,
                "May affect  {}",
                info.affected.into_iter().collect::<Vec<_>>().join(", ")
            )?;
        }
        if !info.outputs.is_empty() {
            writeln!(
                out,
                "Outputs  {}",
                info.outputs.into_iter().collect::<Vec<_>>().join(", ")
            )?;
        }
        Ok(())
    })
}

fn declared_value(value: &serde_json::Value) -> Result<serde_json::Value> {
    use serde_json::Value;
    use spelter_core::{Expr, Hole, SecretRef, Tree, shown};
    fn text(expr: &Expr) -> String {
        match expr {
            Tree::Null => String::new(),
            Tree::Bool(value) => value.to_string(),
            Tree::Number(value) => value.to_string(),
            Tree::String(value) => shown::joined(value),
            Tree::Leaf(Hole::Ref(r)) => {
                shown::reference(&r.resource, r.path.iter().map(String::as_str))
            }
            Tree::Leaf(Hole::Secret(SecretRef::Named(name))) => shown::secret([name.as_str()]),
            Tree::Leaf(Hole::Secret(SecretRef::Held(_))) => shown::SECRET.to_owned(),
            Tree::Leaf(Hole::Concat(parts)) => parts.iter().map(text).collect(),
            Tree::Leaf(Hole::External(_) | Hole::Call(_)) => shown::COMPUTED.to_owned(),
            Tree::List(_) | Tree::Map(_) => shown::VALUE.to_owned(),
        }
    }
    fn show(expr: &Expr) -> Value {
        match expr {
            Tree::Map(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(key, value)| (key.clone(), show(value)))
                    .collect(),
            ),
            Tree::List(values) => Value::Array(values.iter().map(show).collect()),
            Tree::String(text) => Value::String(shown::literal(text)),
            Tree::Leaf(_) => Value::String(text(expr)),
            _ => expr.write(),
        }
    }
    Ok(show(&Expr::read(value)?))
}

pub(super) fn permissions(g: &Graph, json: bool) -> Result<()> {
    let mut permissions = g.permissions();
    if !permissions.resolved {
        for resource in permissions.resources.values_mut() {
            for binding in resource
                .access
                .bindings
                .values_mut()
                .chain(resource.access.additional.iter_mut())
            {
                *binding = declared_value(binding)?;
            }
        }
    }
    if json {
        return print_json(&serde_json::to_value(permissions)?);
    }
    write_report(|out| {
        if !permissions.resolved {
            writeln!(
                out,
                "Declared access. Use permissions FILE to inspect a saved plan's resolved targets."
            )?;
        }
        imports(out, &permissions.imported_outputs)?;
        for secret in permissions.secret_outputs {
            writeln!(
                out,
                "Output {} uses secret {:?}",
                secret.pointer, secret.name
            )?;
        }
        for (id, p) in permissions.resources {
            writeln!(out, "{id}  {}", p.target.as_deref().unwrap_or(&p.kind))?;
            origin(out, &p.provider, p.destination.as_deref(), p.lookup)?;
            imports(out, &p.imports)?;
            access(out, &p.access, p.lookup)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use crate::{AccessReport, SecretUse};

    #[test]
    fn declared_expressions_are_distinct_from_maps_and_text() {
        use serde_json::json;
        let reference = json!({"$ref":["Notes","arn"]});
        let joined = json!({"$concat":["<", reference, "/*"]});
        let call = json!({"$call":{"closure":0,"args":[]}});
        let values = json!([
            reference, {"$literal":reference}, "<Notes.arn>",
            joined, {"$literal":{"$concat":["<",{"$literal":reference},"/*"]}}, call, {"$literal":call}, "<computed>"
        ]);
        assert_eq!(
            super::declared_value(&values).unwrap(),
            json!([
                "<Notes.arn>", reference, "<text <Notes.arn>>",
                "<<<Notes.arn>/*", {"$concat":["<text <>", reference, "/*"]},
                "<computed>", call, "<text <computed>>"
            ])
        );
    }

    #[test]
    fn declared_permissions_distinguish_secrets_from_literal_text() {
        use serde_json::json;
        let value = json!([{"$secret":"TOKEN"},"<secret TOKEN>",{"$secret":{"held":1}},{"$literal":{"$secret":"TOKEN"}},{"$concat":["abc",{"$secret":"KEY"}]}]);
        assert_eq!(
            super::declared_value(&value).unwrap(),
            json!(["<secret TOKEN>","<text <secret TOKEN>>","<secret>",{"$secret":"TOKEN"},"abc<secret KEY>"])
        );
    }

    /// The permission report names each secret where its value would be,
    /// and shows the text one is joined to beside it.
    #[test]
    fn the_permission_report_names_secrets_and_their_joined_text() {
        let report = AccessReport {
            bindings: [(
                "token".to_owned(),
                serde_json::json!([{"text": "<secret READ_TOKEN>", "other": "<secret WRITE_TOKEN>"}]),
            )]
            .into(),
            secrets: [
                SecretUse {
                    name: "READ_TOKEN".into(),
                    pointer: "/given/token/allow/0/text".into(),
                },
                SecretUse {
                    name: "WRITE_TOKEN".into(),
                    pointer: "/given/token/allow/0/other".into(),
                },
            ]
            .into(),
            joined: [(
                "/given/token/allow/0/text".to_owned(),
                "Bearer <secret READ_TOKEN>".to_owned(),
            )]
            .into(),
            additional: Some(serde_json::json!({})),
        };
        let mut out = Vec::new();
        super::access(&mut out, &report, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(r#"<secret WRITE_TOKEN>"#), "{text}");
        assert!(
            text.contains(
                r#"secret "READ_TOKEN" → /given/token/allow/0/text in "Bearer <secret READ_TOKEN>""#
            ),
            "{text}"
        );
        assert!(
            text.contains(r#"secret "WRITE_TOKEN" → /given/token/allow/0/other"#),
            "{text}"
        );
    }
}
