use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use spelter_core::{
    ACTION, BoxFuture, ByHand, Call, Data, Document, Error, ErrorKind, Exemption, Expr, Hidden,
    Hole, Identity, InputLink, Inputs, Observe, Partial, Program, Ref, Resource, Result, ResultExt,
    Row, SecretRef, Status, Tree, Verdict,
};

use crate::engine::{Generations, Standing, generations};
use crate::plan::{Action, Plan};
use crate::resolve::Attrs;
use crate::seal::{Location, at_paths};
use crate::selection::Selection;
use crate::{Approver, Engine};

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
    /// Unchanged itself, and written again because one that it uses was.
    Rewritten,
}

/// Holds no props or observed values.
#[derive(Debug, Serialize)]
pub struct DriftReport {
    pub resources: BTreeMap<String, Drift>,
    /// What somebody added or changed outside Spelter and no repair undoes.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub by_hand: BTreeMap<String, Vec<ByHand>>,
}

impl DriftReport {
    /// Whether something differs that a repair looks at, as opposed to what is
    /// only in `by_hand`.
    pub fn repairs(&self) -> bool {
        let differs = |drift: &Drift| drift.needs_repair() || *drift == Drift::Unowned;
        self.resources.values().any(differs)
    }

    /// One line for each finding in `by_hand`, with how to undo it.
    pub fn sentences(&self) -> impl Iterator<Item = (&str, String)> {
        self.by_hand.iter().flat_map(|(id, found)| {
            let sentence = crate::engine::by_hand::sentence;
            found
                .iter()
                .map(move |found| (id.as_str(), sentence(found)))
        })
    }

    /// 1 is reserved for a failed check or repair.
    pub fn exit_code(&self) -> u8 {
        let mut by_hand = self.by_hand.values().flatten();
        if self.repairs() || by_hand.any(|found| matches!(found, ByHand::Found { .. })) {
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

pub(crate) fn select(attrs: Option<&Value>, path: &[String]) -> Value {
    let found = attrs.and_then(|attrs| path.iter().try_fold(attrs, |v, key| v.get(key)));
    found.cloned().unwrap_or_default()
}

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

    pub async fn drift(&self, stack: &str, stage: &str) -> Result<DriftReport> {
        let runtime = self.existing_runtime(stack, stage).await?;
        let (rows, _) = self.scoped(&runtime).read_stage(stack, stage).await?;
        crate::in_pass(self.inspect_rows(stack, stage, &rows)).await
    }

    async fn inspect_rows(
        &self,
        stack: &str,
        stage: &str,
        rows: &BTreeMap<String, Row>,
    ) -> Result<DriftReport> {
        let generations = &generations(rows.values(), None);
        let observed = async {
            let mut resources = BTreeMap::new();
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
                    self.current_drift((stack, stage), row, generations)
                        .await?
                        .drift
                };
                resources.insert(row.id().to_owned(), status);
            }
            Ok(resources)
        };
        let by_hand = self.by_hand((stack, stage), rows, |_| true);
        let (resources, by_hand) = futures_util::future::try_join(observed, by_hand).await?;
        let by_hand = crate::engine::by_hand::findings(by_hand);
        Ok(DriftReport { resources, by_hand })
    }

    /// Restores the last deployed inputs once `approver` has seen the plan. It
    /// deletes nothing and changes no permission.
    pub async fn repair(
        &self,
        stack: &str,
        stage: &str,
        approver: &dyn Approver,
    ) -> Result<DriftReport> {
        let lock = self.state.lock(stack, stage).await?;
        lock.run(async |writer| {
            let runtime = self.existing_runtime(stack, stage).await?;
            self.scoped(&runtime)
                .repair_locked(writer, (stack, stage), approver)
                .await
        })
        .await
    }

    async fn repair_locked(
        &self,
        writer: &dyn spelter_core::StateWriter,
        (stack, stage): (&str, &str),
        approver: &dyn Approver,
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
        while let Some(id) = rows.iter().find_map(|(id, row)| {
            let reads = |link: &InputLink| pending.contains(&link.source.resource);
            let consumer = report.resources[id] != Drift::Skipped && row.links().iter().any(reads);
            (consumer && !pending.contains(id)).then_some(id)
        }) {
            pending.insert(id);
        }
        let mut document = Document::empty(stack, stage);
        let mut computed = Vec::new();
        let mut secrets = BTreeMap::new();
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
            document.resources.push(
                self.rebuild(row, &rows, &mut computed, &mut secrets)
                    .await?,
            );
        }
        if document.resources.is_empty() {
            return Ok(report);
        }
        let repair = Repair(Arc::new(Recorded {
            rows,
            computed,
            secrets,
        }));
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
        let plan = engine
            .plan_pinned(&document, None)
            .await
            .map_err(|e| match e.kind() {
                ErrorKind::Invalid => Error::conflict(e.to_string()),
                _ => e,
            })?;
        engine.unreviewed(&plan)?;
        let deployment = engine.run_plan(writer, plan, approver).await?;
        for (id, action) in deployment.changes {
            if action != Action::Noop {
                let done = match report.resources.get(&id) {
                    Some(Drift::Unchanged) => Drift::Rewritten,
                    _ => Drift::Repaired,
                };
                report.resources.insert(id, done);
            }
        }
        Ok(report)
    }

    async fn rebuild(
        &self,
        row: &Row,
        rows: &BTreeMap<String, Row>,
        computed: &mut Vec<Computed>,
        secrets: &mut BTreeMap<String, Hidden>,
    ) -> Result<Resource> {
        let id = row.id();
        let mut inputs = self.recover(row, secrets).await?;
        let mut at = BTreeMap::<&str, Vec<&InputLink>>::new();
        for link in row.links() {
            at.entry(&link.pointer).or_default().push(link);
        }
        for (pointer, links) in at {
            let missing = || Error::invalid(format!("missing deployed input {id}{pointer}"));
            let slot = slot(&mut inputs, pointer).ok_or_else(missing)?;
            let hole = if links[0].computed {
                let closure = u32::try_from(computed.len()).map_err(|_| missing())?;
                let read = |link: &&InputLink| {
                    let source = &link.source;
                    (source.resource.clone(), expected(row, rows, source))
                };
                computed.push(Computed {
                    at: format!("{id}{pointer}"),
                    sources: links.iter().map(read).collect(),
                    value: slot.as_plain().unwrap_or_default(),
                });
                let args = links.iter().map(|link| Hole::Ref(link.source.clone()));
                Hole::Call(Call {
                    closure,
                    args: args.map(Tree::Leaf).collect(),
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

    async fn recover(
        &self,
        row: &Row,
        secrets: &mut BTreeMap<String, Hidden>,
    ) -> Result<Inputs<Hole>> {
        let (id, current) = (row.id(), row.current());
        let refused = |why: &str| {
            let advice = (self.options.advise)(&crate::Advice::Force { supply: true });
            Error::invalid(format!("{id} requires a secret {why}. {advice}"))
        };
        const HIDDEN: &str = "that state only fingerprints";
        if !current.permission_text().is_empty() {
            return Err(refused(HIDDEN));
        }
        let uses = current.secret_inputs();
        for name in uses.iter().map(|used| &used.name) {
            if !secrets.contains_key(name) {
                let read = self.program.secret(&SecretRef::Named(name.clone())).await;
                let read = read.map_err(|_| Error::invalid(self.unread(name)).context(id));
                secrets.insert(name.clone(), read?);
            }
        }
        let mut found = 0;
        let inputs = at_paths(&current.inputs().to_tree(), &mut |seal, path| {
            let pointer = pointer(path);
            let mut names = uses.iter().filter(|used| used.pointer == pointer);
            let (Some(used), None) = (names.next(), names.next()) else {
                return Err(refused(HIDDEN));
            };
            let location = Location::Inputs(id, current.instance());
            let now = (self.runtime).fingerprint(secrets[&used.name].expose(), location, path)?;
            if now != *seal {
                return Err(refused(&format!(
                    "that is not what {} holds now",
                    used.name
                )));
            }
            found += 1;
            Ok(Hole::Secret(SecretRef::Named(used.name.clone())))
        })?;
        if found != uses.len() {
            return Err(refused(HIDDEN));
        }
        Inputs::from_tree(inputs)
    }

    fn unreviewed(&self, plan: &Plan) -> Result<()> {
        let asked = |report: &Option<crate::AccessReport>| report.as_ref()?.additional.clone();
        for change in &plan.changes {
            let earlier = (change.removals.iter())
                .map(|removal| removal.target.clone().unwrap_or(removal.instance.clone()));
            let going = change.going().map(|going| going.to_string());
            let going = Vec::from_iter(going.chain(earlier).collect::<BTreeSet<_>>());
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

#[derive(Clone, Debug)]
pub struct Repair(Arc<Recorded>);

#[derive(Debug)]
struct Recorded {
    rows: BTreeMap<String, Row>,
    computed: Vec<Computed>,
    secrets: BTreeMap<String, Hidden>,
}

#[derive(Debug)]
struct Computed {
    at: String,
    sources: Vec<(String, Value)>,
    value: Value,
}

pub(crate) fn recorded(rows: &BTreeMap<String, Row>, source: &Ref) -> Value {
    let row = rows.get(&source.resource);
    select(row.and_then(|row| row.current().attrs()), &source.path)
}

fn expected(row: &Row, rows: &BTreeMap<String, Row>, source: &Ref) -> Value {
    let direct = (row.links().iter()).find(|link| !link.computed && link.source == *source);
    let Some(link) = direct else {
        return recorded(rows, source);
    };
    let input = slot(&mut row.current().inputs().clone(), &link.pointer).and_then(|v| v.as_plain());
    input.unwrap_or_default()
}

fn pointer(path: &[Value]) -> String {
    let key = |key: &Value| match key.as_str() {
        Some(key) => key.replace('~', "~0").replace('/', "~1"),
        None => key.to_string(),
    };
    path.iter().map(|part| format!("/{}", key(part))).collect()
}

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
            let whole = Ref {
                resource: source.resource.clone(),
                path: Vec::new(),
            };
            let entry = (attrs.entry(source.resource.clone()))
                .or_insert_with(|| Rc::new(Tree::from(recorded(&self.0.rows, &whole))));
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

    fn secret<'a>(&'a self, secret: &'a SecretRef) -> BoxFuture<'a, Result<Hidden>> {
        Box::pin(async move {
            let SecretRef::Named(name) = secret else {
                return Err(Error::msg("spelter bug: a repair holds no secret"));
            };
            let read = self.0.secrets.get(name).cloned();
            read.ok_or_else(|| Error::msg("spelter bug: a repair did not read this secret"))
        })
    }
}
