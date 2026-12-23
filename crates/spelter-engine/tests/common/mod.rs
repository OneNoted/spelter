#![allow(dead_code)]

pub mod entropy;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::executor::block_on;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use spelter_core::{Data, Document, Error, Result, SecretRef, Tree};
use spelter_engine::{
    Apply, ApproveAll, Approver, AsRecorded, Delete, Deployment, Effect, Engine, Event, Evidence,
    Identity, Mark, Marks, MemoryState, Observe, Observed, Opaque, Options, Partial, Plan,
    PlanRequest, Planned, Program, Provider, Providers, Reporter, Row, Runtime, StateStore,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    pub uid: u64,
    pub region: String,
    pub size: u64,
    pub label: String,
    pub token: Option<String>,
    pub owner: Option<String>,
    pub writer: Option<String>,
    pub holds: Option<String>,
    pub with: Vec<String>,
    pub kind: Option<String>,
}

#[derive(Default)]
pub struct CloudState {
    pub namespace: String,
    pub widgets: BTreeMap<String, Stored>,
    pub log: Vec<String>,
    pub fail: Vec<String>,
    pub not_ready: HashMap<String, u32>,
    pub exists_passes: Vec<Option<u64>>,
    pub foresees_nothing: bool,
    pub forecasts_stale: bool,
    pub short_answer: bool,
    pub forecasts_secret: bool,
    pub delete_first: bool,
    pub refuse_delete: bool,
    pub applied_with_attrs: Vec<String>,
    pub updates_with_prior: Vec<String>,
    pub in_flight: usize,
    pub most_in_flight: usize,
    pub why: Option<String>,
    pub asked: usize,
    pub extra: BTreeMap<String, Vec<String>>,
    pub takes: BTreeMap<String, Vec<String>>,
    pub waits: BTreeMap<String, Vec<String>>,
    pub destination: Option<String>,
    pub uids: u64,
    pub irreplaceable: bool,
    pub planned_adopting: Vec<String>,
    pub planned_with_prior: Vec<String>,
    pub replace_while_deleting: Option<(String, String)>,
    pub held: BTreeMap<String, String>,
    pub acts: BTreeMap<String, Vec<String>>,
    pub takes_unseen: BTreeMap<String, Vec<String>>,
    pub own_loss: BTreeMap<String, String>,
    pub reasons: Vec<(String, spelter_core::DeleteReason)>,
    pub by_hand: BTreeMap<String, Vec<spelter_core::ByHand>>,
    pub ours: std::collections::BTreeSet<String>,
}

#[derive(Clone, Default)]
pub struct Cloud(pub Arc<Mutex<CloudState>>);

impl Cloud {
    pub fn state(&self) -> std::sync::MutexGuard<'_, CloudState> {
        self.0.lock().unwrap()
    }

    pub fn log(&self) -> Vec<String> {
        self.state().log.clone()
    }

    pub fn clear_log(&self) {
        self.state().log.clear();
    }

    pub fn names(&self) -> Vec<String> {
        self.state().widgets.keys().cloned().collect()
    }

    pub fn get(&self, name: &str) -> Option<Stored> {
        self.state().widgets.get(name).cloned()
    }

    pub fn fail(&self, ids: &[&str]) {
        self.state().fail = ids.iter().map(|id| id.to_string()).collect();
    }

    pub fn insert_foreign(&self, name: &str) {
        let mut state = self.state();
        let uid = state.widgets.get(name).map_or(0, |widget| widget.uid);
        state.widgets.insert(
            name.to_string(),
            Stored {
                uid,
                region: "eu".to_string(),
                size: 1,
                label: "made by hand".to_string(),
                token: None,
                owner: None,
                writer: None,
                holds: None,
                with: Vec::new(),
                kind: None,
            },
        );
    }

    pub fn replace_by_hand(&self, name: &str) {
        self.insert_foreign(name);
        let mut state = self.state();
        state.uids += 1;
        let uid = state.uids;
        state.widgets.get_mut(name).unwrap().uid = uid;
    }

    pub fn insert_released(&self, name: &str, stack: &str) {
        self.insert_foreign(name);
        let mut state = self.state();
        let widget = state.widgets.get_mut(name).unwrap();
        widget.owner = Some(format!("{stack} (released)"));
        widget.writer = Some("let-go".to_owned());
    }

    pub fn insert_held(&self, name: &str, stack: &str, writer: &str) {
        self.insert_foreign(name);
        let mut state = self.state();
        let widget = state.widgets.get_mut(name).unwrap();
        widget.owner = Some(stack.to_owned());
        widget.writer = Some(writer.to_owned());
    }
}

fn evidence(live: &Stored, identity: &Identity<'_>) -> Evidence {
    let released = format!("{} (released)", identity.stack);
    let stack = match live.owner.as_deref() {
        Some(owner) if owner == released => Some(identity.stack.to_owned()),
        Some(owner) if owner.ends_with(" (released)") => None,
        owner => owner.map(str::to_owned),
    };
    Evidence {
        mark: Mark {
            instance: stack
                .as_ref()
                .map(|_| live.writer.clone().unwrap_or_default()),
            stack,
            written_by_spelter: true,
            ..Mark::default()
        },
        writes: Marks {
            stack: true,
            instance: true,
            ..Marks::NONE
        },
        ..Evidence::default()
    }
}

struct Pause(bool);

impl Future for Pause {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            context.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

fn text<L>(tree: Option<&Tree<L>>) -> Option<String> {
    tree.and_then(Tree::as_str).map(str::to_string)
}

fn name_of<L>(props: &Tree<L>, identity: &Identity<'_>) -> String {
    text(props.get("name")).unwrap_or_else(|| identity.physical_name())
}

fn attrs(name: &str, live: &Stored) -> Value {
    let mut attrs =
        json!({ "name": name, "arn": format!("arn:test:widget/{name}"), "size": live.size });
    if live.uid != 0 {
        attrs["uid"] = json!(live.uid);
    }
    attrs
}

fn unknown() -> Partial {
    Tree::Leaf(Opaque::Unknown)
}

impl Provider for Cloud {
    fn recreate_missing(&self) -> bool {
        !self.state().irreplaceable
    }

    fn destination(&self) -> BoxFuture<'_, Result<Option<String>>> {
        let destination = self.state().destination.clone();
        Box::pin(async move { Ok(destination) })
    }

    fn describe(&self, request: &spelter_core::Inspection<'_>) -> spelter_core::Description {
        let mut description = spelter_core::Description::default();
        if let Some(code) = request.props.get("code").and_then(Value::as_str) {
            description
                .artifacts
                .insert("code".into(), format!("sha256:{code}"));
        }
        description
    }

    fn physical_key(&self, identity: Identity<'_>, props: &spelter_core::Sealed) -> Result<String> {
        Ok(format!(
            "{}{}",
            self.state().namespace,
            name_of(props, &identity)
        ))
    }

    fn holds(&self, _: Identity<'_>, props: &spelter_core::Sealed) -> Result<Option<String>> {
        Ok(text(props.get("holds")))
    }

    fn by_hand<'a>(
        &'a self,
        request: Observe<'a>,
        ours: &'a std::collections::BTreeSet<String>,
    ) -> BoxFuture<'a, Result<Vec<spelter_core::ByHand>>> {
        let name = name_of(request.props, &request.identity);
        let mut cloud = self.state();
        cloud.ours.clone_from(ours);
        let found = cloud.by_hand.get(&name).cloned().unwrap_or_default();
        Box::pin(async move { Ok(found) })
    }

    fn contents<'a>(
        &'a self,
        target: spelter_core::Delete<'a>,
    ) -> BoxFuture<'a, Result<spelter_core::Contents>> {
        Box::pin(async move {
            let props = target.props;
            let mut contents = spelter_core::Contents::default();
            self.state().asked += 1;
            let own = name_of(props, &target.identity);
            self.state().reasons.push((own.clone(), target.reason));
            let loss = self.state().own_loss.get(&own).cloned();
            if let Some(loses) = loss {
                let namespace = self.state().namespace.clone();
                contents.objects.push(spelter_core::Inside {
                    loses: Some(loses),
                    ..spelter_core::Inside::at(format!("{namespace}{own}"))
                });
            }
            {
                let cloud = self.state();
                contents.waits = cloud
                    .waits
                    .get(&own)
                    .into_iter()
                    .flatten()
                    .map(|name| spelter_core::Inside::at(format!("{}{name}", cloud.namespace)))
                    .collect();
            }
            contents.acts = self.state().acts.get(&own).cloned().unwrap_or_default();
            if props.get("container") != Some(&Tree::Bool(true)) {
                return Ok(contents);
            }
            let far = props.get("far") == Some(&Tree::Bool(true));
            let prefix = format!("{own}/");
            let cloud = self.state();
            let extra = cloud.extra.get(&own).cloned().unwrap_or_default();
            contents.objects.extend(
                cloud
                    .widgets
                    .iter()
                    .filter(|(name, _)| name.starts_with(&prefix) || extra.contains(name))
                    .map(|(name, widget)| spelter_core::Inside {
                        address: format!("{}{name}", cloud.namespace),
                        destination: far.then(|| "far".to_owned()),
                        loses: widget.holds.clone(),
                        with: widget
                            .with
                            .iter()
                            .map(|with| format!("{}{with}", cloud.namespace))
                            .collect(),
                        kind: widget.kind.clone(),
                        held: cloud.held.get(name).cloned(),
                        acts: cloud.acts.get(name).cloned().unwrap_or_default(),
                    }),
            );
            contents.spared = text(props.get("spared"))
                .map(|what| spelter_core::Unseen {
                    what,
                    why: "this identity may not list them".to_owned(),
                })
                .into_iter()
                .collect();
            contents.unseen = text(props.get("unseen"))
                .map(|what| spelter_core::Unseen {
                    what,
                    why: cloud
                        .why
                        .clone()
                        .unwrap_or_else(|| "this identity may not list them".to_owned()),
                })
                .into_iter()
                .collect();
            Ok(contents)
        })
    }

    fn exists<'a>(
        &'a self,
        _destination: Option<&'a str>,
        addresses: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<bool>>> {
        Box::pin(async move {
            let mut cloud = self.state();
            cloud.exists_passes.push(spelter_engine::pass_id());
            Ok(addresses
                .iter()
                .skip(usize::from(cloud.short_answer))
                .map(|address| {
                    let name = address.strip_prefix(&cloud.namespace).unwrap_or(address);
                    cloud.widgets.contains_key(name)
                })
                .collect())
        })
    }

    fn observe<'a>(&'a self, request: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        Box::pin(async move {
            let name = name_of(request.props, &request.identity);
            let cloud = self.state();
            Ok(cloud.widgets.get(&name).map(|live| {
                let recorded = request.attrs.map(|recorded| {
                    recorded.get("uid").and_then(Value::as_u64).unwrap_or(0) == live.uid
                });
                Observed {
                    notes: Vec::new(),
                    attrs: attrs(&name, live),
                    evidence: Evidence {
                        recorded: match recorded {
                            None => AsRecorded::Unknown,
                            Some(true) => AsRecorded::Same,
                            Some(false) => AsRecorded::Different,
                        },
                        ..evidence(live, &request.identity)
                    },
                }
            }))
        })
    }

    fn plan<'a>(&'a self, request: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
        Box::pin(async move {
            let replaced = request.differences.iter().any(|difference| {
                difference.known
                    && matches!(difference.path.as_str(), "props.name" | "props.region")
            });
            if request.adopting {
                self.state()
                    .planned_adopting
                    .push(request.identity.id.to_owned());
            }
            if request.prior.is_some() {
                self.state()
                    .planned_with_prior
                    .push(request.identity.id.to_owned());
            }
            let cosmetic = !request.differences.is_empty()
                && request
                    .differences
                    .iter()
                    .all(|difference| matches!(difference.path.as_str(), "props.cosmetic"));
            let effect = if replaced {
                Effect::Replace {
                    delete_first: self.state().delete_first,
                }
            } else if cosmetic {
                Effect::None
            } else {
                Effect::Update
            };
            if self.state().forecasts_secret {
                return Ok(Planned {
                    effect,
                    attrs: Tree::Map(BTreeMap::from([(
                        "nested".into(),
                        Tree::List(vec![Tree::Leaf(Opaque::Secret(spelter_core::Hidden::new(
                            json!("generated-value"),
                        )))]),
                    )])),
                    notes: Vec::new(),
                    takes: Default::default(),
                });
            }
            if let Some(prior) = request.prior.filter(|_| self.state().forecasts_stale) {
                return Ok(Planned {
                    effect,
                    attrs: Tree::from(prior.attrs.clone()),
                    notes: Vec::new(),
                    takes: Default::default(),
                });
            }
            if self.state().foresees_nothing
                || request.inputs.props.get("unknown") == Some(&Tree::Bool(true))
            {
                return Ok(Planned {
                    effect,
                    attrs: unknown(),
                    notes: Vec::new(),
                    takes: Default::default(),
                });
            }
            let props = &request.inputs.props;
            let name = match props.get("name") {
                Some(Tree::Leaf(spelter_core::Veil::Unknown)) => unknown(),
                Some(Tree::String(name)) => Tree::from(name.as_str()),
                _ => Tree::from(request.identity.physical_name()),
            };
            let arn = match &name {
                Tree::String(name) => Tree::from(format!("arn:test:widget/{name}")),
                _ => unknown(),
            };
            let size = match props.get("size") {
                Some(Tree::Number(size)) => Tree::Number(size.clone()),
                Some(Tree::Leaf(spelter_core::Veil::Unknown)) => unknown(),
                _ => Tree::from(json!(1)),
            };
            Ok(Planned {
                effect,
                attrs: Tree::Map(BTreeMap::from([
                    ("name".to_string(), name),
                    ("arn".to_string(), arn),
                    ("size".to_string(), size),
                ])),
                notes: match props.get("note").or_else(|| {
                    if request.prior.is_none() {
                        props.get("creationNote")
                    } else {
                        None
                    }
                }) {
                    Some(Tree::String(note)) => vec![note.clone()],
                    _ => Vec::new(),
                },
                takes: match props.get("name") {
                    Some(Tree::String(name)) => {
                        let cloud = self.state();
                        spelter_core::Contents {
                            recheck: props.get("recheck") == Some(&Tree::Bool(true)),
                            objects: cloud
                                .takes
                                .get(name.as_str())
                                .into_iter()
                                .flatten()
                                .filter_map(|taken| {
                                    let widget = cloud.widgets.get(taken)?;
                                    Some(spelter_core::Inside {
                                        loses: widget.holds.clone(),
                                        with: widget.with.clone(),
                                        held: cloud.held.get(taken).cloned(),
                                        acts: cloud.acts.get(taken).cloned().unwrap_or_default(),
                                        destination: (props.get("far") == Some(&Tree::Bool(true)))
                                            .then(|| "far".to_owned()),
                                        ..spelter_core::Inside::at(format!(
                                            "{}{taken}",
                                            cloud.namespace
                                        ))
                                    })
                                })
                                .collect(),
                            unseen: cloud
                                .takes_unseen
                                .get(name.as_str())
                                .into_iter()
                                .flatten()
                                .map(|what| spelter_core::Unseen {
                                    what: what.clone(),
                                    why: "this identity may not list them".into(),
                                })
                                .collect(),
                            ..Default::default()
                        }
                    }
                    _ => Default::default(),
                },
            })
        })
    }

    fn apply<'a>(&'a self, request: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            let id = request.identity.id;
            {
                let mut cloud = self.state();
                cloud.in_flight += 1;
                cloud.most_in_flight = cloud.most_in_flight.max(cloud.in_flight);
            }
            Pause(false).await;
            let mut cloud = self.state();
            cloud.in_flight -= 1;
            if request.prior.is_some() {
                cloud.updates_with_prior.push(id.to_owned());
            }
            if request.attrs.is_some() {
                cloud.applied_with_attrs.push(id.to_owned());
            }
            if let Some(left) = cloud.not_ready.get_mut(id)
                && *left > 0
            {
                *left -= 1;
                return Err(Error::not_ready(format!("{id} is not ready yet")));
            }
            if cloud.fail.iter().any(|failing| failing == id) {
                return Err(Error::msg(format!("the pretend cloud refused {id}")));
            }
            let props = &request.inputs.props;
            let name = name_of(props, &request.identity);
            for taken in cloud.takes.get(&name).cloned().unwrap_or_default() {
                cloud.widgets.remove(&taken);
            }
            let token = match props.get("token") {
                Some(Tree::Leaf(hidden)) => hidden.expose().as_str().map(str::to_string),
                Some(Tree::String(_)) => {
                    return Err(Error::invalid("the token must be a secret"));
                }
                _ => None,
            };
            if request.prior.is_some()
                && cloud
                    .widgets
                    .get(&name)
                    .is_some_and(|live| live.token != token)
            {
                cloud.log.push(format!("rotate {id}"));
            }
            let size = match props.get("size") {
                Some(Tree::Number(size)) => size.as_u64().unwrap_or(1),
                _ => 1,
            };
            let desired = Stored {
                uid: cloud.widgets.get(&name).map_or(0, |live| live.uid),
                region: text(props.get("region")).unwrap_or_else(|| "eu".to_string()),
                size,
                label: text(props.get("label")).unwrap_or_default(),
                token,
                owner: Some(request.identity.stack.to_string()),
                writer: Some(request.identity.instance.to_string()),
                holds: text(props.get("holds")),
                with: Vec::new(),
                kind: None,
            };
            match cloud.widgets.get(&name) {
                None => cloud.log.push(format!("create {id}")),
                Some(live) if *live != desired => cloud.log.push(format!("update {id}")),
                Some(_) => cloud.log.push(format!("observe {id}")),
            }
            let made = attrs(&name, &desired);
            cloud.widgets.insert(name.clone(), desired);
            Ok(Tree::from(made))
        })
    }

    fn delete<'a>(&'a self, request: Delete<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let name = name_of(request.props, &request.identity);
            let mut cloud = self.state();
            if cloud.refuse_delete {
                return Err(spelter_core::Error::conflict("deletion interrupted"));
            }
            cloud.log.push(format!("delete {}", request.identity.id));
            if let Some((deleting, other)) = cloud.replace_while_deleting.clone()
                && deleting == request.identity.id
            {
                cloud.uids += 1;
                let uid = cloud.uids;
                if let Some(widget) = cloud.widgets.get_mut(&other) {
                    widget.uid = uid;
                    widget.owner = None;
                }
            }
            cloud.widgets.remove(&name);
            if request.props.get("container") == Some(&Tree::Bool(true)) {
                let prefix = format!("{name}/");
                let extra = cloud.extra.get(&name).cloned().unwrap_or_default();
                loop {
                    let going: Vec<String> = cloud
                        .widgets
                        .iter()
                        .filter(|(inside, widget)| {
                            (inside.starts_with(&prefix) || extra.contains(inside))
                                && widget
                                    .with
                                    .iter()
                                    .all(|with| !cloud.widgets.contains_key(with))
                        })
                        .map(|(inside, _)| inside.clone())
                        .collect();
                    if going.is_empty() {
                        break;
                    }
                    for inside in going {
                        cloud.widgets.remove(&inside);
                    }
                }
            }
            Ok(())
        })
    }
}

pub struct Far(pub Cloud);

impl Provider for Far {
    fn destination(&self) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async { Ok(Some("far".to_owned())) })
    }

    fn physical_key(&self, identity: Identity<'_>, props: &spelter_core::Sealed) -> Result<String> {
        self.0.physical_key(identity, props)
    }

    fn observe<'a>(&'a self, request: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        self.0.observe(request)
    }

    fn plan<'a>(&'a self, request: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
        self.0.plan(request)
    }

    fn apply<'a>(&'a self, request: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        self.0.apply(request)
    }

    fn delete<'a>(&'a self, request: Delete<'a>) -> BoxFuture<'a, Result<()>> {
        self.0.delete(request)
    }
}

#[derive(Default)]
pub struct Functions(Mutex<BTreeMap<String, Value>>);

impl Provider for Functions {
    fn physical_key(&self, identity: Identity<'_>, _: &spelter_core::Sealed) -> Result<String> {
        Ok(identity.physical_name())
    }

    fn describe(&self, _: &spelter_core::Inspection<'_>) -> spelter_core::Description {
        spelter_core::Description {
            access: Some(json!({})),
            ..Default::default()
        }
    }

    fn stable_identity(&self, identity: Identity<'_>) -> Option<Value> {
        Some(json!({"name":identity.physical_name()}))
    }

    fn observe<'a>(&'a self, req: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>> {
        Box::pin(async move {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(&req.identity.physical_name())
                .cloned()
                .map(|attrs| Observed {
                    notes: Vec::new(),
                    attrs,
                    evidence: Evidence {
                        named_for_instance: true,
                        ..Evidence::default()
                    },
                }))
        })
    }

    fn plan<'a>(&'a self, request: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>> {
        Box::pin(async move {
            Ok(Planned {
                effect: Effect::Update,
                attrs: Tree::Map(BTreeMap::from([
                    (
                        "name".to_string(),
                        Tree::from(request.identity.physical_name()),
                    ),
                    ("given".to_string(), unknown()),
                ])),
                notes: Vec::new(),
                takes: Default::default(),
            })
        })
    }

    fn apply<'a>(&'a self, request: Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            if matches!(request.inputs.props.get("fail"), Some(Tree::Bool(true))) {
                return Err(Error::msg("interrupted function deploy"));
            }
            let given: BTreeMap<&String, Value> = request
                .inputs
                .given
                .iter()
                .map(|(field, given)| {
                    (
                        field,
                        json!({ "allow": given.allow.redacted(), "wiring": given.wiring.redacted() }),
                    )
                })
                .collect();
            let attrs = json!({
                "name": request.identity.physical_name(),
                "given": given,
            });
            self.0
                .lock()
                .unwrap()
                .insert(request.identity.physical_name(), attrs.clone());
            Ok(Tree::from(attrs))
        })
    }

    fn delete<'a>(&'a self, req: Delete<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.0.lock().unwrap().remove(&req.identity.physical_name());
            Ok(())
        })
    }
}

#[derive(Default)]
pub struct Answers {
    pub secrets: Mutex<BTreeMap<String, String>>,
}

impl Program for Answers {
    fn call<'a>(&'a self, closure: u32, args: Vec<Data>) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            let number = args
                .first()
                .and_then(|arg| arg.expose().as_u64())
                .ok_or_else(|| Error::invalid("expected a number"))?;
            match closure {
                0 => Ok(Tree::from(json!(number + 1))),
                1 => Ok(Tree::from(json!(format!("size {number}")))),
                other => Err(Error::invalid(format!("no function {other}"))),
            }
        })
    }

    fn secret<'a>(&'a self, secret: &'a SecretRef) -> BoxFuture<'a, Result<spelter_core::Hidden>> {
        Box::pin(async move {
            let SecretRef::Named(name) = secret else {
                return Err(Error::invalid("this program holds no secrets"));
            };
            self.secrets
                .lock()
                .unwrap()
                .get(name)
                .map(|value| spelter_core::Hidden::new(json!(value)))
                .ok_or_else(|| {
                    Error::invalid(format!(
                        "the secret {name} is not set; export it or add it to .env"
                    ))
                })
        })
    }
}

#[derive(Default)]
pub struct Recorder(pub Mutex<Vec<String>>);

impl Reporter for Recorder {
    fn event(&self, event: Event<'_>) {
        let line = match event {
            Event::Started { id, action, .. } => format!("started {id} {action:?}"),
            Event::Finished { id, action, .. } => format!("finished {id} {action:?}"),
            Event::Waiting { id, reason } => format!("waiting {id}: {reason}"),
            Event::Failed { id, error, .. } => format!("failed {id}: {error}"),
            Event::Skipped { id, because, .. } => format!("skipped {id} because of {because}"),
        };
        self.0.lock().unwrap().push(line);
    }
}

pub struct World {
    pub cloud: Cloud,
    pub state: MemoryState,
    pub providers: Providers,
    pub answers: Answers,
    pub recorder: Recorder,
    pub runtime: Runtime,
    pub slept: Arc<Mutex<Vec<Duration>>>,
    pub options: Options,
}

impl World {
    pub fn new() -> World {
        World::on(Cloud::default(), MemoryState::new())
    }

    pub fn on(cloud: Cloud, state: MemoryState) -> World {
        let mut providers = Providers::new();
        providers.insert("Test.Widget", Some("test-cloud"), Arc::new(cloud.clone()));
        providers.insert(
            "Test.Func",
            Some("test-cloud"),
            Arc::new(Functions::default()),
        );
        let slept = Arc::new(Mutex::new(Vec::new()));
        let record = slept.clone();
        let runtime = Runtime::new(move |duration| {
            record.lock().unwrap().push(duration);
            Box::pin(async {})
        })
        .entropy(entropy::counter(1));
        World {
            cloud,
            state,
            providers,
            answers: Answers::default(),
            recorder: Recorder::default(),
            runtime,
            slept,
            options: Options::default(),
        }
    }

    pub fn keyed() -> Self {
        let mut world = Self::new();
        world.runtime = world.runtime.state_key([7; 32]);
        world
    }

    pub fn engine(&self) -> Engine<'_> {
        Engine {
            providers: &self.providers,
            state: &self.state,
            program: &self.answers,
            reporter: &self.recorder,
            runtime: &self.runtime,
            options: self.options.clone(),
        }
    }

    pub fn plan(&self, document: &Value) -> Result<Plan> {
        let document = Document::read(document)?;
        block_on(self.engine().plan(&document))
    }

    pub fn deploy(&self, document: &Value) -> Result<Deployment> {
        self.deploy_with(document, &ApproveAll)
    }

    pub fn deploy_with(&self, document: &Value, approver: &dyn Approver) -> Result<Deployment> {
        let document = Document::read(document)?;
        block_on(self.engine().deploy(&document, approver))
    }

    pub fn destroy(&self, stage: &str) -> Result<Deployment> {
        self.destroy_with(stage, &ApproveAll)
    }

    pub fn destroy_with(&self, stage: &str, approver: &dyn Approver) -> Result<Deployment> {
        block_on(self.engine().destroy("test", stage, approver))
    }

    pub fn rows(&self, stage: &str) -> Vec<Row> {
        block_on(self.state.list("test", stage)).unwrap()
    }

    pub fn row(&self, id: &str) -> Option<Row> {
        self.rows("unit").into_iter().find(|row| row.id() == id)
    }

    pub fn events(&self) -> Vec<String> {
        self.recorder.0.lock().unwrap().clone()
    }

    pub fn secret(&self, name: &str, value: &str) {
        self.answers
            .secrets
            .lock()
            .unwrap()
            .insert(name.to_string(), value.to_string());
    }
}

pub struct Meanwhile<F>(pub F, pub bool);

impl<F: Fn(&Plan) + Send + Sync> Approver for Meanwhile<F> {
    fn plan<'a>(&'a self, plan: &'a Plan) -> BoxFuture<'a, bool> {
        (self.0)(plan);
        Box::pin(async { true })
    }

    fn amendment<'a>(&'a self, _: spelter_engine::Amendment<'a>) -> BoxFuture<'a, bool> {
        let accepted = self.1;
        Box::pin(async move { accepted })
    }
}

pub fn document(resources: Value) -> Value {
    stage_document("unit", resources, json!({}))
}

pub fn document_with(resources: Value, outputs: Value) -> Value {
    stage_document("unit", resources, outputs)
}

pub fn stage_document(stage: &str, resources: Value, outputs: Value) -> Value {
    json!({
        "spelter": 1,
        "stack": "test",
        "stage": stage,
        "resources": resources,
        "outputs": outputs,
    })
}

pub fn widget(id: &str, props: Value) -> Value {
    json!({ "id": id, "type": "Test.Widget", "props": props })
}

pub fn reference(id: &str, attribute: &str) -> Value {
    json!({ "$ref": [id, attribute] })
}

pub fn output(deployment: &Deployment, name: &str) -> Value {
    deployment
        .outputs
        .get(name)
        .unwrap_or_else(|| panic!("no output named {name}"))
        .expose()
}

pub fn output_text(deployment: &Deployment, name: &str) -> String {
    output(deployment, name).as_str().unwrap().to_string()
}
