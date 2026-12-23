use std::collections::{BTreeMap, BTreeSet};

use crate::{Engine, Providers};
use serde_json::Value;
use spelter_core::{Document, Error, Expr, Hole, Identity, Ref, Resource, Result, Row, Status};

pub(crate) struct Graph {
    pub upstream: Vec<Vec<usize>>,
    pub downstream: Vec<Vec<usize>>,
    groups: Vec<Vec<usize>>,
    component: Vec<usize>,
    circles: BTreeMap<usize, Circle>,
}

#[derive(Default)]
struct Circle {
    early: BTreeSet<String>,
    late: BTreeSet<usize>,
    open: BTreeMap<String, BTreeSet<String>>,
    awaited: bool,
}

pub(crate) struct Reservation {
    pub instance: String,
    pub attrs: Value,
    pub early: BTreeSet<String>,
    pub late: bool,
    pub open: BTreeMap<String, BTreeSet<String>>,
    pub awaited: bool,
}

pub(crate) type Reservations = BTreeMap<String, Reservation>;

impl Reservation {
    pub fn check(&self, id: &str, attrs: &Value) -> Result<()> {
        for (field, expected) in self.attrs.as_object().into_iter().flatten() {
            if attrs.get(field) != Some(expected) {
                return Err(Error::conflict(format!(
                    "{id} changed its reserved attribute {field}"
                )));
            }
        }
        Ok(())
    }
}

fn references<'a>(expr: &'a Expr, found: &mut Vec<&'a Ref>) {
    expr.leaves(&mut |hole| match hole {
        Hole::Ref(reference) => found.push(reference),
        Hole::Concat(parts) => parts.iter().for_each(|part| references(part, found)),
        Hole::Call(call) => call.args.iter().for_each(|part| references(part, found)),
        _ => {}
    });
}

pub(crate) fn taken(resource: &Resource) -> Vec<&Ref> {
    let mut found = Vec::new();
    references(&resource.inputs.props, &mut found);
    for given in resource.inputs.given.values() {
        references(&given.allow, &mut found);
        references(&given.wiring, &mut found);
    }
    found
}

pub(crate) fn foretold(stable: &Value, path: &[String]) -> bool {
    let found = path.iter().try_fold(stable, |value, key| value.get(key));
    !path.is_empty() && found.is_some()
}

pub(crate) fn foreknown(
    providers: &Providers,
    kind: &str,
    config: &spelter_core::ProviderConfig,
) -> Value {
    let anyone = Identity {
        stack: "stack",
        stage: "stage",
        id: "Id",
        instance: "00000000000000000000000000000000",
        naming_id: None,
    };
    stable(providers, kind, config, anyone)
}

fn names(stable: &Value) -> Vec<&String> {
    stable
        .as_object()
        .map(|fields| fields.keys().collect())
        .unwrap_or_default()
}

impl Graph {
    pub fn new(document: &Document, providers: &Providers) -> Result<Self> {
        let resources = &document.resources;
        let n = resources.len();
        let indices: BTreeMap<_, _> = resources
            .iter()
            .enumerate()
            .map(|(i, r)| (&r.id, i))
            .collect();
        let mut edges = vec![vec![]; n];
        let mut reverse = vec![vec![]; n];
        for (i, r) in resources.iter().enumerate() {
            for id in r.upstream() {
                let Some(&j) = indices.get(&id) else {
                    continue;
                };
                edges[i].push(j);
                reverse[j].push(i);
            }
        }
        let (mut groups, component) = components(&edges, &reverse);
        let mut circles = BTreeMap::new();
        for group in groups.iter_mut().filter(|group| group.len() > 1) {
            circles.extend(ordered(group, &edges, resources, providers)?);
        }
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
                let late = circles.get(&i).map(|circle: &Circle| &circle.late);
                for &j in required.iter().chain(late.into_iter().flatten()) {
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
            circles,
        })
    }

    pub fn group(&self, index: usize) -> &[usize] {
        &self.groups[self.component[index]]
    }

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
    ) -> Result<Reservations> {
        let mut reserved = Reservations::new();
        for (&i, circle) in &self.circles {
            let r = &doc.resources[i];
            let prior = rows.get(&r.id);
            let instance = match prior {
                Some(row) => row.current().instance().to_owned(),
                None => engine.runtime.random_hex(16)?,
            };
            let identity = Identity {
                stack: &doc.stack,
                stage: &doc.stage,
                id: &r.id,
                instance: &instance,
                naming_id: prior.and_then(|row| row.current().naming_id()),
            };
            let attrs = stable(engine.providers, &r.kind, &r.provider, identity);
            let reservation = Reservation {
                instance,
                attrs,
                early: circle.early.clone(),
                late: !circle.late.is_empty(),
                open: circle.open.clone(),
                awaited: circle.awaited,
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
        Ok(reserved)
    }
}

fn ordered(
    group: &mut Vec<usize>,
    edges: &[Vec<usize>],
    resources: &[Resource],
    providers: &Providers,
) -> Result<BTreeMap<usize, Circle>> {
    group.sort_unstable();
    let stable: BTreeMap<usize, Value> = (group.iter())
        .map(|&i| {
            (
                i,
                foreknown(providers, &resources[i].kind, &resources[i].provider),
            )
        })
        .collect();
    let taken = |i: usize, j: usize| {
        let mut found = taken(&resources[i]);
        found.retain(|reference| reference.resource == resources[j].id);
        found
    };
    let mut circles: BTreeMap<usize, Circle> =
        group.iter().map(|&i| (i, Circle::default())).collect();
    for &i in group.iter() {
        for &j in edges[i].iter().filter(|j| stable.contains_key(j)) {
            let found = taken(i, j);
            if !found.is_empty() && found.iter().all(|r| foretold(&stable[&j], &r.path)) {
                circles
                    .get_mut(&i)
                    .unwrap()
                    .early
                    .insert(resources[j].id.clone());
                circles.get_mut(&j).unwrap().awaited = true;
            } else {
                let open = found.iter().filter(|r| !foretold(&stable[&j], &r.path));
                let open = open.map(|r| r.path.first().cloned()).collect::<Option<_>>();
                let circle = circles.get_mut(&i).unwrap();
                circle.late.insert(j);
                let id = resources[j].id.clone();
                circle.open.extend(open.map(|open| (id, open)));
            }
        }
    }
    let mut order: Vec<usize> = Vec::with_capacity(group.len());
    while let Some(next) = (group.iter().copied())
        .find(|i| !order.contains(i) && circles[i].late.iter().all(|j| order.contains(j)))
    {
        order.push(next);
    }
    if order.len() < group.len() {
        let mut circle = vec![*group.iter().find(|i| !order.contains(i)).unwrap()];
        let start = loop {
            let last = *circle.last().unwrap();
            let next = *circles[&last]
                .late
                .iter()
                .find(|j| !order.contains(j))
                .unwrap();
            if let Some(start) = circle.iter().position(|&i| i == next) {
                break start;
            }
            circle.push(next);
        };
        return Err(endless(&circle[start..], resources, &stable, &taken));
    }
    for (&i, circle) in circles.iter().filter(|(_, circle)| circle.awaited) {
        let mut found = Vec::new();
        references(&resources[i].inputs.props, &mut found);
        let waits = |r: &&&Ref| {
            let peer = circle.late.iter().find(|&&j| resources[j].id == r.resource);
            peer.is_some_and(|j| !foretold(&stable[j], &r.path))
        };
        if let Some(r) = found.iter().find(waits) {
            let id = &resources[i].id;
            let user = circles.iter().find(|(_, other)| other.early.contains(id));
            let user = user.map_or(id, |(&k, _)| &resources[k].id);
            return Err(Error::invalid(format!(
                "{user} uses the name of {id} before {id} is written, so state records {id} first, and its props cannot wait for {}. Give it to {id} through a binding, or take it out of the circle",
                [std::slice::from_ref(&r.resource), &r.path[..]]
                    .concat()
                    .join("."),
            )));
        }
    }
    *group = order;
    Ok(circles)
}

fn endless<'a>(
    circle: &[usize],
    resources: &'a [Resource],
    stable: &BTreeMap<usize, Value>,
    taken: &impl Fn(usize, usize) -> Vec<&'a Ref>,
) -> Error {
    let id = |i: usize| resources[i].id.as_str();
    let steps = circle.iter().zip(circle.iter().cycle().skip(1));
    let steps: Vec<_> = steps
        .map(|(&i, &j)| {
            let late = taken(i, j).into_iter();
            let late = late.filter(|r| !foretold(&stable[&j], &r.path));
            let late: BTreeSet<_> = late.map(|r| r.path.join(".")).collect();
            match late.first() {
                Some(path) if path.is_empty() => format!("{} needs {}", id(i), id(j)),
                Some(_) => {
                    let fields = Vec::from_iter(late).join(" and ");
                    format!("{} needs {}.{fields}", id(i), id(j))
                }
                None => format!("{} is bound to {}", id(i), id(j)),
            }
        })
        .collect();
    let known: Vec<_> = circle
        .iter()
        .filter(|i| !names(&stable[i]).is_empty())
        .flat_map(|&i| {
            names(&stable[&i])
                .into_iter()
                .map(move |field| format!("{}.{field}", id(i)))
        })
        .collect();
    let way_out = match known.is_empty() {
        true => {
            "None of them has a name that is known beforehand, so take one of these references out"
                .to_owned()
        }
        false => format!(
            "One of them has to use only what is known beforehand instead: {}",
            known.join(", ")
        ),
    };
    Error::invalid(format!(
        "these resources wait for each other, and none can be written first: {}. {way_out}",
        steps.join(", ")
    ))
}

pub(crate) fn stable(
    providers: &Providers,
    kind: &str,
    config: &spelter_core::ProviderConfig,
    identity: Identity<'_>,
) -> Value {
    let provider = providers.select(kind, config);
    let known = provider.and_then(|p| p.stable_identity(identity));
    known
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Default::default()))
}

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
