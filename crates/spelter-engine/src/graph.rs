//! Schedule a binding cycle as one unit. Every member waits for all the
//! external prerequisites, and every consumer waits for all members.

use std::collections::{BTreeMap, BTreeSet};

use crate::{Engine, Providers};
use serde_json::Value;
use spelter_core::{Document, Error, Expr, Hole, Identity, Result, Row, Status};

pub(crate) struct Graph {
    pub upstream: Vec<Vec<usize>>,
    pub downstream: Vec<Vec<usize>>,
    groups: Vec<Vec<usize>>,
    component: Vec<usize>,
}

pub(crate) struct Reservation {
    pub instance: String,
    pub attrs: Value,
    pub peers: BTreeSet<String>,
}

pub(crate) type Reservations = BTreeMap<String, Reservation>;

impl Reservation {
    pub fn check(&self, id: &str, attrs: &Value) -> Result<()> {
        for (field, expected) in self.attrs.as_object().unwrap() {
            if attrs.get(field) != Some(expected) {
                return Err(Error::conflict(format!(
                    "{id} changed its reserved attribute {field}"
                )));
            }
        }
        Ok(())
    }
}

fn check_refs(expr: &Expr, peers: &BTreeSet<String>, reserved: &Reservations) -> Result<()> {
    let mut result = Ok(());
    expr.leaves(&mut |hole| {
        if result.is_err() {
            return;
        }
        result = match hole {
            Hole::Ref(r) if peers.contains(&r.resource) => {
                let found = r
                    .path
                    .iter()
                    .try_fold(&reserved[&r.resource].attrs, |value, key| value.get(key));
                if r.path.is_empty() || found.is_none() {
                    Err(Error::invalid(format!(
                        "circular binding requires a stable attribute of {}: {}",
                        r.resource,
                        r.path.join(".")
                    )))
                } else {
                    Ok(())
                }
            }
            Hole::Concat(args) => args.iter().try_for_each(|a| check_refs(a, peers, reserved)),
            Hole::Call(c) => c
                .args
                .iter()
                .try_for_each(|a| check_refs(a, peers, reserved)),
            _ => Ok(()),
        }
    });
    result
}

impl Graph {
    pub fn new(document: &Document) -> Result<Self> {
        Self::build(document, |r| r.upstream())
    }

    /// Recorded edges include computed inputs whose original expressions
    /// are no longer available. Only schedule producers in this repair.
    pub fn recorded(document: &Document, rows: &BTreeMap<String, Row>) -> Result<Self> {
        let ids: BTreeSet<_> = document.resources.iter().map(|r| &r.id).collect();
        Self::build(document, |r| {
            rows[&r.id]
                .current()
                .upstream()
                .iter()
                .filter(|id| ids.contains(*id))
                .cloned()
                .collect()
        })
    }

    fn build(
        document: &Document,
        dependencies: impl Fn(&spelter_core::Resource) -> BTreeSet<String>,
    ) -> Result<Self> {
        let n = document.resources.len();
        let indices: BTreeMap<_, _> = document
            .resources
            .iter()
            .enumerate()
            .map(|(i, r)| (&r.id, i))
            .collect();
        let mut edges = vec![vec![]; n];
        let mut reverse = vec![vec![]; n];
        for (i, r) in document.resources.iter().enumerate() {
            for id in dependencies(r) {
                let &j = indices.get(&id).ok_or_else(|| {
                    Error::invalid(format!("{} depends on undeclared {id}", r.id))
                })?;
                edges[i].push(j);
                reverse[j].push(i);
            }
        }
        let (groups, component) = components(&edges, &reverse);
        let mut upstream = vec![vec![]; n];
        let mut downstream = vec![vec![]; n];
        for group in &groups {
            let mut required = BTreeSet::new();
            for &i in group {
                for &j in &edges[i] {
                    if component[i] != component[j] {
                        required.extend(groups[component[j]].iter().copied());
                    }
                }
            }
            for &i in group {
                for &j in &required {
                    upstream[i].push(j);
                    downstream[j].push(i);
                }
            }
        }
        for targets in &mut downstream {
            targets.sort_unstable()
        }
        Ok(Graph {
            upstream,
            downstream,
            groups,
            component,
        })
    }

    pub fn group(&self, index: usize) -> &[usize] {
        &self.groups[self.component[index]]
    }

    /// Add a single checkpoint between a cycle's external prerequisites and
    /// its members. Only cycles with unresolved inputs need this extra step.
    pub fn defer_cycle(&mut self, leader: usize) {
        let checkpoint = self.upstream.len();
        let peers = self.group(leader).to_vec();
        let prerequisites = self.upstream[leader].clone();
        for &dependency in &prerequisites {
            self.downstream[dependency].push(checkpoint);
        }
        for &peer in &peers {
            self.upstream[peer].push(checkpoint);
        }
        self.upstream.push(prerequisites);
        self.downstream.push(peers);
    }

    pub fn checkpoint(&self, index: usize) -> Option<&[usize]> {
        (index >= self.component.len()).then(|| self.downstream[index].as_slice())
    }

    pub fn reserve(
        &self,
        doc: &Document,
        rows: &BTreeMap<String, Row>,
        engine: &Engine<'_>,
        approval: Option<&crate::SavedPlan>,
    ) -> Result<Reservations> {
        let mut reserved = Reservations::new();
        for group in self.groups.iter().filter(|g| g.len() > 1) {
            let peers: BTreeSet<_> = group.iter().map(|&i| doc.resources[i].id.clone()).collect();
            for &i in group {
                let r = &doc.resources[i];
                let prior = rows.get(&r.id);
                let instance = match prior {
                    Some(row) => row.current().instance().to_owned(),
                    None => match approval.and_then(|saved| saved.instance(&r.id)) {
                        Some(instance) => instance.into(),
                        None => engine.runtime.random_hex(16)?,
                    },
                };
                let identity = Identity {
                    stack: &doc.stack,
                    stage: &doc.stage,
                    id: &r.id,
                    instance: &instance,
                    naming_id: prior.and_then(|row| row.current().naming_id()),
                };
                let attrs = stable(engine.providers, &r.kind, &r.provider, identity)?;
                let reservation = Reservation {
                    instance,
                    attrs,
                    peers: peers.clone(),
                };
                if let Some(row) = prior
                    && row.current().provider() == &r.provider
                    && row.status() == Status::Live
                    && let Some(value) = &row.current().attrs()
                {
                    reservation.check(&r.id, value)?;
                }
                reserved.insert(r.id.clone(), reservation);
            }
            for &i in group {
                let inputs = &doc.resources[i].inputs;
                check_refs(&inputs.props, &peers, &reserved)?;
                for grant in inputs.given.values() {
                    check_refs(&grant.allow, &peers, &reserved)?;
                    check_refs(&grant.wiring, &peers, &reserved)?;
                }
            }
        }
        Ok(reserved)
    }
}

pub(crate) fn stable(
    providers: &Providers,
    kind: &str,
    config: &spelter_core::ProviderConfig,
    identity: Identity<'_>,
) -> Result<Value> {
    providers
        .select(kind, config)
        .and_then(|p| p.stable_identity(identity))
        .filter(|v| v.as_object().is_some_and(|obj| !obj.is_empty()))
        .ok_or_else(|| {
            Error::invalid(format!(
                "{} ({kind}) cannot reserve a stable identity for a binding cycle",
                identity.id
            ))
        })
}

// Iterative Kosaraju avoids consuming the process stack on long chains.
pub(crate) fn components(
    edges: &[Vec<usize>],
    reverse: &[Vec<usize>],
) -> (Vec<Vec<usize>>, Vec<usize>) {
    let mut seen = vec![false; edges.len()];
    let mut order = Vec::new();
    for root in 0..edges.len() {
        let mut stack = vec![(root, false)];
        while let Some((i, exit)) = stack.pop() {
            if exit {
                order.push(i)
            } else if !seen[i] {
                seen[i] = true;
                stack.push((i, true));
                stack.extend(edges[i].iter().map(|&j| (j, false)));
            }
        }
    }
    let mut groups = Vec::new();
    let mut index = vec![usize::MAX; edges.len()];
    for root in order.into_iter().rev() {
        if index[root] != usize::MAX {
            continue;
        }
        let mut group = vec![];
        let mut stack = vec![root];
        while let Some(i) = stack.pop() {
            if index[i] == usize::MAX {
                index[i] = groups.len();
                group.push(i);
                stack.extend(reverse[i].iter().copied());
            }
        }
        groups.push(group);
    }
    (groups, index)
}
