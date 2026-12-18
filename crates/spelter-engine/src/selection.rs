//! A partial deployment is a closed subgraph plus the dependency evidence
//! needed to protect its other consumers. Absence never means deletion.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use spelter_core::{Document, Error, Result, Row};

use crate::{Action, Advice, Change};

/// The part of a declaration authorized for a partial deployment. Construct
/// this together with its reduced document using [Selection::project].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    selected: BTreeMap<String, String>,
    outside: BTreeMap<String, BTreeSet<String>>,
}

impl Selection {
    /// Match resource IDs without expanding dependencies, for read-only
    /// queries such as listing state or reading a resource's logs.
    pub fn matching<'a>(
        ids: impl IntoIterator<Item = &'a str>,
        include: &[String],
        exclude: &[String],
    ) -> Result<BTreeSet<String>> {
        Self::matching_with(ids, include, exclude, Advice::plain)
    }

    /// [`Selection::matching`], naming the patterns in the words of
    /// `advise`.
    pub fn matching_with<'a>(
        ids: impl IntoIterator<Item = &'a str>,
        include: &[String],
        exclude: &[String],
        advise: fn(&Advice) -> String,
    ) -> Result<BTreeSet<String>> {
        let (matched, _) = roots(ids, include, exclude, advise)?;
        Ok(matched)
    }

    /// Resolve exact paths, unique leaf names or slash-aware globs. A hard
    /// exclusion cannot cut a required dependency, even in a cycle.
    pub fn project(
        doc: &mut Document,
        include: &[String],
        exclude: &[String],
    ) -> Result<Option<Self>> {
        Self::project_with(doc, include, exclude, Advice::plain)
    }

    /// [`Selection::project`], naming the patterns in the words of
    /// `advise`.
    pub fn project_with(
        doc: &mut Document,
        include: &[String],
        exclude: &[String],
        advise: fn(&Advice) -> String,
    ) -> Result<Option<Self>> {
        if include.is_empty() && exclude.is_empty() {
            return Ok(None);
        }
        doc.check()?;
        let nodes: BTreeMap<_, _> = doc.resources.iter().map(|r| (r.id.as_str(), r)).collect();
        let (mut ids, blocked) = roots(nodes.keys().copied(), include, exclude, advise)?;
        if ids.is_empty() {
            return Err(Error::invalid("resource selection is empty"));
        }

        let mut queue: VecDeque<_> = ids.iter().cloned().collect();
        let mut parents = BTreeMap::new();
        while let Some(id) = queue.pop_front() {
            for dep in nodes[id.as_str()].upstream() {
                if blocked.contains(&dep) {
                    let mut path = vec![dep, id];
                    while let Some(parent) = parents.get(path.last().unwrap()) {
                        path.push(String::clone(parent));
                    }
                    path.reverse();
                    return Err(Error::invalid(format!(
                        "{} blocks dependency {}",
                        advise(&Advice::Pattern { exclude: true }),
                        path.join(" -> ")
                    )));
                }
                if ids.insert(dep.clone()) {
                    parents.insert(dep.clone(), id.clone());
                    queue.push_back(dep);
                }
            }
        }

        let mut outside = BTreeMap::new();
        for r in doc.resources.iter().filter(|r| !ids.contains(&r.id)) {
            if let Some(old) = r.former.iter().find(|old| ids.contains(*old)) {
                return Err(Error::invalid(format!(
                    "the rename from {old} to {} crosses the selection. Deploy the full stack first",
                    r.id
                )));
            }
            let upstream = r.upstream();
            if !upstream.is_disjoint(&ids) {
                outside.insert(r.id.clone(), upstream);
            }
        }
        doc.resources.retain(|r| ids.contains(&r.id));
        doc.outputs.clear();
        Ok(Some(Self {
            selected: members(doc),
            outside,
        }))
    }

    pub(crate) fn check(&self, doc: &Document) -> Result<()> {
        if self.selected.is_empty()
            || self.selected != members(doc)
            || !doc.outputs.is_empty()
            || self.outside.keys().any(|id| self.contains(id))
        {
            return Err(Error::invalid("invalid partial deployment boundary"));
        }
        Ok(())
    }

    pub(crate) fn contains(&self, id: &str) -> bool {
        self.selected.contains_key(id)
    }

    pub(crate) fn kinds(&self, providers: &crate::Providers) -> BTreeSet<&str> {
        let mut kinds: BTreeSet<_> = self.selected.values().map(String::as_str).collect();
        kinds.extend(providers.aliases_for(&kinds));
        kinds
    }

    /// Check both current declarations and every outstanding generation.
    /// Following edges from the outside in catches transitive users and
    /// consumers no longer present in the program, before any write.
    pub(crate) fn protect(
        &self,
        doc: &Document,
        rows: &BTreeMap<String, Row>,
        changes: &[Change],
    ) -> Result<()> {
        let mut inputs = self.outside.clone();
        for row in rows.values() {
            let deps = inputs.entry(row.id().to_owned()).or_default();
            deps.extend(row.current().upstream().iter().cloned());
            deps.extend(
                row.current()
                    .inputs()
                    .given
                    .values()
                    .flat_map(|g| g.on.iter().cloned()),
            );
            deps.extend(row.links().iter().map(|link| link.source.resource.clone()));
            for old in row.retired() {
                deps.extend(old.upstream().iter().cloned());
            }
        }
        let desired: BTreeMap<_, _> = doc
            .resources
            .iter()
            .map(|r| (&r.id, r.upstream()))
            .collect();
        let mut consumers = BTreeMap::new();
        let mut queue = VecDeque::new();
        for id in inputs.keys().filter(|id| !self.contains(id)) {
            consumers.insert(id, id);
            queue.push_back(id);
        }
        while let Some(id) = queue.pop_front() {
            for dep in inputs.get(id).into_iter().chain(desired.get(id)).flatten() {
                if !consumers.contains_key(dep) {
                    consumers.insert(dep, consumers[id]);
                    queue.push_back(dep);
                }
            }
        }
        for (resource, change) in doc.resources.iter().zip(changes) {
            let id = &resource.id;
            let Some(consumer) = consumers.get(id) else {
                continue;
            };
            let detaches = inputs
                .get(id)
                .is_some_and(|prior| !prior.is_subset(&desired[id]));
            if change.action == Action::Replace || !change.removals.is_empty() || detaches {
                return Err(Error::conflict(format!(
                    "cannot replace, clean up or disconnect {id} while {consumer} is outside the selection. Include its consumers or deploy the full stack"
                )));
            }
        }
        Ok(())
    }
}

fn members(doc: &Document) -> BTreeMap<String, String> {
    doc.resources
        .iter()
        .map(|r| (r.id.clone(), r.kind.clone()))
        .collect()
}

fn roots<'a>(
    ids: impl IntoIterator<Item = &'a str>,
    include: &[String],
    exclude: &[String],
    advise: fn(&Advice) -> String,
) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let nodes: BTreeSet<_> = ids.into_iter().collect();
    let mut ids = if include.is_empty() {
        nodes.iter().map(|id| id.to_string()).collect()
    } else {
        patterns(&nodes, false, include, advise)?
    };
    let blocked = patterns(&nodes, true, exclude, advise)?;
    ids.retain(|id| !blocked.contains(id));
    Ok((ids, blocked))
}

fn patterns(
    nodes: &BTreeSet<&str>,
    exclude: bool,
    patterns: &[String],
    advise: fn(&Advice) -> String,
) -> Result<BTreeSet<String>> {
    let flag = advise(&Advice::Pattern { exclude });
    let mut matched = BTreeSet::new();
    for pattern in patterns {
        if pattern.trim().is_empty() {
            return Err(Error::invalid(format!("{flag} must not be empty")));
        }
        if pattern.starts_with('!') {
            return Err(Error::invalid(advise(&Advice::Negated)));
        }
        if nodes.contains(pattern.as_str()) {
            matched.insert(pattern.clone());
            continue;
        }
        let glob = pattern.contains(['*', '?', '[', ']', '{', '}']);
        let matcher = globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| Error::invalid(format!("invalid {flag}: {e}")))?
            .compile_matcher();
        let matches: Vec<_> = nodes
            .iter()
            .copied()
            .filter(|id| {
                if glob {
                    matcher.is_match(id)
                } else {
                    id.rsplit('/').next() == Some(pattern)
                }
            })
            .collect();
        if matches.is_empty() {
            return Err(Error::invalid(format!(
                "{flag} {pattern:?} matched nothing. Available resources: {}",
                nodes.iter().copied().collect::<Vec<_>>().join(", ")
            )));
        }
        if !glob && matches.len() > 1 {
            return Err(Error::invalid(format!(
                "ambiguous {flag} {pattern:?}. Use a full path: {}",
                matches.join(", ")
            )));
        }
        matched.extend(matches.into_iter().map(String::from));
    }
    Ok(matched)
}
