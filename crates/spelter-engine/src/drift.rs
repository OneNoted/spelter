use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use spelter_core::{
    ACTION, BoxFuture, Call, Data, Document, Error, ErrorKind, Exemption, Expr, Hidden, Hole,
    Identity, InputLink, Inputs, Observe, Partial, Program, Ref, Resource, Result, ResultExt, Row,
    SecretRef, Status, Tree, Verdict,
};

use crate::Engine;
use crate::engine::{Generations, Standing, generations};
use crate::plan::{Action, Plan};
use crate::resolve::Attrs;
use crate::selection::Selection;

/// How one recorded resource compares to the provider's observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Drift {
    Unchanged,
    Missing,
    /// The recorded object is gone and another stands in its place.
    Replaced,
    Changed,
    Unowned,
    Interrupted,
    Skipped,
    Repaired,
}

/// No props or observed values are exposed in a drift report.
#[derive(Debug, Serialize)]
pub struct DriftReport {
    pub resources: BTreeMap<String, Drift>,
}

impl DriftReport {
    /// 1 is reserved for a failed check or repair.
    pub fn exit_code(&self) -> u8 {
        if self
            .resources
            .values()
            .any(|d| d.needs_repair() || *d == Drift::Unowned)
        {
            2
        } else if self.resources.values().any(|d| *d == Drift::Interrupted) {
            3
        } else {
            0
        }
    }
}

impl Drift {
    fn needs_repair(self) -> bool {
        matches!(self, Self::Missing | Self::Replaced | Self::Changed)
    }
}

pub(crate) fn links(resource: &Resource) -> Vec<InputLink> {
    links_in(&resource.inputs.to_tree())
}

pub(crate) fn links_in(expr: &Expr) -> Vec<InputLink> {
    let mut links = Vec::new();
    expr.visit_sources(|source, pointer, computed| {
        if let Hole::Ref(source) = source {
            links.push(InputLink {
                pointer: pointer.to_owned(),
                source: source.clone(),
                computed,
            });
        }
    });
    links
}

pub(crate) fn identity<'a>(stack: &'a str, stage: &'a str, row: &'a Row) -> Identity<'a> {
    Identity {
        stack,
        stage,
        id: row.id(),
        instance: row.current().instance(),
        naming_id: row.current().naming_id(),
    }
}

fn classify(row: &Row, standing: &Standing) -> Drift {
    match standing {
        Standing::Gone { occupant: None } => Drift::Missing,
        Standing::Gone { occupant: Some(_) } => Drift::Replaced,
        Standing::Recorded(found) if found.verdict != Verdict::Ours => Drift::Unowned,
        Standing::Recorded(found) if Some(&found.attrs) != row.current().attrs() => Drift::Changed,
        Standing::Recorded(_) => Drift::Unchanged,
    }
}

/// The inputs `current` recorded, where state holds every value. A secret
/// is held only as a fingerprint, and one sealed under the first scheme
/// reads back as null, so a generation that records a secret use or text a
/// secret was joined into is refused even where its inputs show none.
fn recover(
    current: &spelter_core::Generation,
    id: &str,
    advise: fn(&crate::Advice) -> String,
) -> Result<Inputs<Hole>> {
    let refused = || {
        Error::invalid(format!(
            "{id} requires a secret that state only fingerprints. {}",
            advise(&crate::Advice::Force { supply: true })
        ))
    };
    if !current.secret_inputs().is_empty() || !current.permission_text().is_empty() {
        return Err(refused());
    }
    current.inputs().try_map(&mut |_| Err(refused()))
}

/// The attribute `path` selects from `attrs`, or null.
pub(crate) fn select(attrs: Option<&Value>, path: &[String]) -> Value {
    let found = attrs.and_then(|attrs| path.iter().try_fold(attrs, |v, key| v.get(key)));
    found.cloned().unwrap_or_default()
}

/// What checking one recorded resource found: its drift, and the verdict
/// on its object when there is one.
#[derive(Clone, Debug)]
pub(crate) struct Checked {
    pub(crate) drift: Drift,
    pub(crate) verdict: Option<Verdict>,
}

impl Engine<'_> {
    pub(crate) async fn current_drift(
        &self,
        (stack, stage): (&str, &str),
        row: &Row,
        generations: &Generations,
    ) -> Result<Checked> {
        let provider = self.provider_of(row, row.current().provider())?;
        let request = Observe {
            identity: identity(stack, stage, row),
            props: &row.current().inputs().props,
            attrs: row.current().attrs(),
        };
        let observed = self
            .patiently(row.id(), || provider.observe(request))
            .await
            .with_context(|| format!("checking {}", row.id()))?;
        let standing = self.providers.standing(observed, request, generations)?;
        let drift = classify(row, &standing);
        let verdict = match standing {
            Standing::Recorded(found)
            | Standing::Gone {
                occupant: Some(found),
            } => Some(found.verdict),
            Standing::Gone { occupant: None } => None,
        };
        Ok(Checked { drift, verdict })
    }

    /// Why the object state records for `id` may be forgotten past the
    /// checks that keep it: drift reports it unowned, or replaced, or
    /// missing where its kind cannot be made again. It
    /// reads that one object through the row's recorded provider
    /// configuration and writes nothing.
    pub async fn exemption(
        &self,
        (stack, stage): (&str, &str),
        rows: &BTreeMap<String, Row>,
        id: &str,
    ) -> Result<Option<Exemption>> {
        let row = rows
            .get(id)
            .ok_or_else(|| Error::invalid("no such resource in state"))?;
        self.pinned(row).await?;
        let provider = self.provider_of(row, row.current().provider())?;
        if row.kind() == ACTION || provider.observation() == spelter_core::Observation::StateOnly {
            return Ok(None);
        }
        let generations = generations(rows.values(), None);
        let checked = crate::in_pass(self.current_drift((stack, stage), row, &generations));
        Ok(match checked.await?.drift {
            Drift::Unowned => Some(Exemption::NoLongerOurs),
            Drift::Replaced => Some(Exemption::Replaced),
            Drift::Missing if !provider.recreate_missing() => Some(Exemption::Gone),
            _ => None,
        })
    }

    /// Check only resources recorded in this stage. No provider writes.
    pub async fn drift(&self, stack: &str, stage: &str) -> Result<DriftReport> {
        let runtime = self.existing_runtime(stack, stage).await?;
        let (rows, _) = self.scoped(&runtime).read_stage(stack, stage).await?;
        crate::in_pass(self.inspect_rows(stack, stage, &rows)).await
    }

    /// The drift of every row.
    async fn inspect_rows(
        &self,
        stack: &str,
        stage: &str,
        rows: &BTreeMap<String, Row>,
    ) -> Result<DriftReport> {
        let mut resources = BTreeMap::new();
        let generations = generations(rows.values(), None);
        for row in rows.values() {
            let status = if row.status() != Status::Live || !row.retired().is_empty() {
                Drift::Interrupted
            } else if row.kind() == ACTION
                || self
                    .provider_of(row, row.current().provider())?
                    .observation()
                    == spelter_core::Observation::StateOnly
            {
                Drift::Skipped
            } else {
                self.current_drift((stack, stage), row, &generations)
                    .await?
                    .drift
            };
            resources.insert(row.id().to_owned(), status);
        }
        Ok(DriftReport { resources })
    }

    /// Reconcile missing or changed resources with the last *confirmed*
    /// inputs. Never evaluate new declarations, rerun actions, or rewrite
    /// stack outputs. Interrupted rows must be recovered by a deploy.
    pub async fn repair(&self, stack: &str, stage: &str) -> Result<DriftReport> {
        let lock = self.state.lock(stack, stage).await?;
        lock.run(async |writer| {
            let runtime = self.existing_runtime(stack, stage).await?;
            self.scoped(&runtime)
                .repair_locked(writer, stack, stage)
                .await
        })
        .await
    }

    /// Rebuild a declaration of the drifted rows and of the rows that read
    /// them from what state recorded, and deploy it with the program
    /// replaced by state: the planner reads every other row as recorded.
    async fn repair_locked(
        &self,
        writer: &dyn spelter_core::StateWriter,
        stack: &str,
        stage: &str,
    ) -> Result<DriftReport> {
        let (rows, _) = self.read_stage(stack, stage).await?;
        let mut report = crate::in_pass(self.inspect_rows(stack, stage, &rows)).await?;
        if report.resources.values().any(|d| *d == Drift::Interrupted) {
            return Ok(report);
        }
        let mut pending: BTreeSet<&String> = report
            .resources
            .iter()
            .filter(|(_, drift)| drift.needs_repair() || **drift == Drift::Unowned)
            .map(|(id, _)| id)
            .collect();
        let mut consumers = BTreeMap::<&String, BTreeSet<&String>>::new();
        for (id, row) in &rows {
            if report.resources[id] != Drift::Skipped {
                for link in row.links() {
                    consumers
                        .entry(&link.source.resource)
                        .or_default()
                        .insert(id);
                }
            }
        }
        let mut visit: Vec<_> = pending.iter().copied().collect();
        while let Some(source) = visit.pop() {
            for &id in consumers.get(source).into_iter().flatten() {
                if pending.insert(id) {
                    visit.push(id);
                }
            }
        }
        let mut document = Document::empty(stack, stage);
        let mut computed = Vec::new();
        for &id in &pending {
            let row = &rows[id];
            let provider = self.provider_of(row, row.current().provider())?;
            if row.current().encrypted_attrs().is_some() || provider.generates_secrets() {
                return Err(Error::conflict(format!(
                    "{id} has private attributes. {}",
                    (self.options.advise)(&crate::Advice::Force { supply: false })
                )));
            }
            if provider.version() != row.current().version() {
                return Err(Error::conflict(format!(
                    "{id} needs a provider upgrade. Run deploy"
                )));
            }
            document
                .resources
                .push(self.rebuild(row, &rows, &mut computed)?);
        }
        if document.resources.is_empty() {
            return Ok(report);
        }
        let repair = Repair(Arc::new(Recorded { rows, computed }));
        let engine = Engine {
            program: &repair,
            options: crate::Options {
                selection: Some(Selection::of(&document)),
                adopt: false,
                force: true,
                repair: Some(repair.clone()),
                ..self.options.clone()
            },
            ..*self
        };
        let plan =
            engine
                .plan_pinned(&document, None)
                .await
                .map_err(|error| match error.kind() {
                    ErrorKind::Invalid => Error::conflict(error.to_string()),
                    _ => error,
                })?;
        engine.unreviewed(&plan)?;
        let deployment = engine
            .run_plan(writer, plan, &crate::ApprovePlanned)
            .await?;
        for (id, action) in deployment.changes {
            if action != Action::Noop {
                report.resources.insert(id, Drift::Repaired);
            }
        }
        Ok(report)
    }

    /// The declaration `row` records: its inputs as deployed, with each
    /// value another resource supplied read from that resource again, and
    /// each value the program computed from one answered by `computed`.
    fn rebuild(
        &self,
        row: &Row,
        rows: &BTreeMap<String, Row>,
        computed: &mut Vec<Computed>,
    ) -> Result<Resource> {
        let id = row.id();
        let mut inputs = recover(row.current(), id, self.options.advise)?;
        let mut at = BTreeMap::<&str, Vec<&InputLink>>::new();
        for link in row.links() {
            at.entry(&link.pointer).or_default().push(link);
        }
        for (pointer, links) in at {
            let missing = || Error::invalid(format!("missing deployed input {id}{pointer}"));
            let slot = slot(&mut inputs, pointer).ok_or_else(missing)?;
            let refs = links
                .iter()
                .map(|link| Tree::Leaf(Hole::Ref(link.source.clone())));
            let hole = if links[0].computed {
                let closure = u32::try_from(computed.len()).map_err(|_| missing())?;
                computed.push(Computed {
                    at: format!("{id}{pointer}"),
                    sources: (links.iter())
                        .map(|link| {
                            (
                                link.source.resource.clone(),
                                expected(row, rows, &link.source),
                            )
                        })
                        .collect(),
                    value: slot.as_plain().unwrap_or_default(),
                });
                Hole::Call(Call {
                    closure,
                    args: refs.collect(),
                })
            } else {
                Hole::Ref(links[0].source.clone())
            };
            *slot = Tree::Leaf(hole);
        }
        Ok(Resource {
            id: id.to_owned(),
            kind: row.kind().to_owned(),
            provider: row.current().provider().clone(),
            on_removal: row.on_removal(),
            protect: row.protect(),
            adopt: None,
            lookup: false,
            former: Vec::new(),
            inputs,
        })
    }

    /// Refuse a repair whose plan a person would have to review: one that
    /// deletes what an update takes with it, or changes what the provider is
    /// asked to permit. A repair asks nobody. It takes over no object: it
    /// plans with adoption off, and only a generation state never confirmed
    /// takes an object without it.
    fn unreviewed(&self, plan: &Plan) -> Result<()> {
        let asked = |report: &Option<crate::AccessReport>| report.as_ref()?.additional.clone();
        for change in &plan.changes {
            let earlier = (change.removals.iter())
                .map(|removal| removal.target.clone().unwrap_or(removal.instance.clone()));
            let going: BTreeSet<String> = change
                .going()
                .map(|going| going.to_string())
                .chain(earlier)
                .collect();
            let going = Vec::from_iter(going);
            let refusal = if !going.is_empty() {
                Error::conflict(format!(
                    "repairing it would delete {}. Run deploy to review that",
                    going.join(", ")
                ))
            } else if (change.access.as_ref())
                .is_some_and(|a| !a.unresolved && asked(&a.before) != asked(&a.after))
            {
                Error::conflict("repair needs different permissions. Review a new plan")
            } else {
                continue;
            };
            return Err(refusal.context(change.id.clone()));
        }
        Ok(())
    }
}

/// What a repair reads from state: the rows as they stood, and every input
/// the program computed from another resource. It answers for the program,
/// which a repair never runs.
#[derive(Clone, Debug)]
pub struct Repair(Arc<Recorded>);

#[derive(Debug)]
struct Recorded {
    rows: BTreeMap<String, Row>,
    computed: Vec<Computed>,
}

/// An input the program computed from attributes of other resources, at
/// `at`, and those attributes as state recorded them.
#[derive(Debug)]
struct Computed {
    at: String,
    sources: Vec<(String, Value)>,
    value: Value,
}

/// The attribute `source` names, as state recorded it.
pub(crate) fn recorded(rows: &BTreeMap<String, Row>, source: &Ref) -> Value {
    let row = rows.get(&source.resource);
    select(row.and_then(|row| row.current().attrs()), &source.path)
}

/// What `row` read from `source` when it was deployed: the value it
/// recorded for a direct link to that attribute, or else the attribute as
/// state recorded it. A computed input is refused only when its source
/// gives something else in the repair.
fn expected(row: &Row, rows: &BTreeMap<String, Row>, source: &Ref) -> Value {
    let direct = (row.links().iter()).find(|link| !link.computed && link.source == *source);
    let input = |link: &InputLink| {
        let inputs = &mut row.current().inputs().clone();
        slot(inputs, &link.pointer).and_then(|input| input.as_plain())
    };
    direct.map_or_else(
        || recorded(rows, source),
        |link| input(link).unwrap_or_default(),
    )
}

/// The value at `pointer`, a pointer into [`Inputs::to_tree`]. The written
/// form cannot be walked with it: a map with `$` keys is written one level
/// deeper.
fn slot<'a, L>(inputs: &'a mut Inputs<L>, pointer: &str) -> Option<&'a mut Tree<L>> {
    let mut keys =
        (pointer.split('/').skip(1)).map(|key| key.replace("~1", "/").replace("~0", "~"));
    let mut tree = match keys.next()?.as_str() {
        "props" => &mut inputs.props,
        "given" => {
            let given = inputs.given.get_mut(&keys.next()?)?;
            match keys.next()?.as_str() {
                "allow" => &mut given.allow,
                "wiring" => &mut given.wiring,
                _ => return None,
            }
        }
        _ => return None,
    };
    for key in keys {
        tree = match tree {
            Tree::Map(map) => map.get_mut(&key)?,
            Tree::List(items) => items.get_mut(key.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(tree)
}

fn place(tree: &mut Partial, path: &[String], value: Partial) {
    let Some((key, rest)) = path.split_first() else {
        *tree = value;
        return;
    };
    if !matches!(tree, Tree::Map(_)) {
        *tree = Tree::map();
    }
    if let Tree::Map(map) = tree {
        place(map.entry(key.clone()).or_insert(Tree::Null), rest, value);
    }
}

impl Repair {
    pub(crate) fn rows(&self) -> &BTreeMap<String, Row> {
        &self.0.rows
    }

    /// The attributes `resource` reads, as a repair shows them: each input
    /// keeps the value state recorded for it unless its source changed in
    /// this repair, and a source the repair does not touch is read from
    /// what state recorded.
    pub(crate) fn view(&self, resource: &Resource, attrs: &mut Attrs) {
        let Some(row) = self.0.rows.get(&resource.id) else {
            return;
        };
        for link in row.links() {
            let source = &link.source;
            let before = recorded(&self.0.rows, source);
            if (attrs.get(&source.resource)).is_some_and(|now| {
                crate::resolve::pick(now, &source.path).as_plain() != Some(before.clone())
            }) {
                continue;
            }
            let kept = expected(row, &self.0.rows, source);
            let entry = attrs.entry(source.resource.clone()).or_insert_with(|| {
                let base = self
                    .0
                    .rows
                    .get(&source.resource)
                    .and_then(|row| row.current().attrs());
                Rc::new(base.map_or_else(Tree::map, |attrs| Tree::from(attrs.clone())))
            });
            place(Rc::make_mut(entry), &source.path, Tree::from(kept));
        }
    }
}

impl Program for Repair {
    fn call<'a>(&'a self, closure: u32, args: Vec<Data>) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            let computed = (self.0.computed.get(closure as usize))
                .ok_or_else(|| Error::msg("spelter bug: a repair has no such computed input"))?;
            for ((source, before), arg) in computed.sources.iter().zip(&args) {
                if arg.expose() != *before {
                    return Err(Error::conflict(format!(
                        "{} depends on a changed attribute of {source}. Run deploy to recompute it",
                        computed.at
                    )));
                }
            }
            Ok(Data::from(computed.value.clone()))
        })
    }

    fn secret<'a>(&'a self, _: &'a SecretRef) -> BoxFuture<'a, Result<Hidden>> {
        Box::pin(async { Err(Error::msg("spelter bug: a repair reads no secret")) })
    }
}
