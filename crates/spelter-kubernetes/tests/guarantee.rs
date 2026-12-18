//! The guarantee, checked on a real cluster: what a plan shows is exactly
//! what the deploy deletes.
//!
//! For each scenario: set it up, wait for what it made to settle, record
//! every object in the cluster with its UID, take the plan the operation
//! approves (as JSON), apply it, wait for the garbage collector to settle,
//! record every object again, and compare what belongs to the scenario,
//! whatever it had when the operation began and whatever was made while it
//! ran, as one watcher saw it:
//!
//! - everything that disappeared must be named in the plan, be machinery by
//!   the table below, fall under something the plan said it could not
//!   look into, or fall under an exclusion the guide states (UNNAMED
//!   otherwise; what an exclusion covers is recorded as outside the scope);
//! - nothing the plan keeps may disappear (KEPT-GONE);
//! - everything the plan named as going must have disappeared (STAYED);
//! - each object is named once (TWICE);
//! - a refused or stopped operation deletes nothing (REFUSED-BUT-GONE);
//! - what a row of the table excuses is never named (MACHINERY-NAMED);
//! - every step that sets a scenario up succeeds;
//! - the operation ends as the scenario expects: applied, or refused.
//!
//! Scenarios run side by side, each on its own thread, and each judges only
//! what it made. A last comparison of everything the watcher ever saw with
//! the cluster after every scenario checks that nothing else went.
//!
//! The table of machinery here gives each row the evidence Kubernetes
//! writes on the object and where it writes it, not the provider's table,
//! so that it checks the provider instead of repeating it. Each row must
//! excuse something in a full run. The exclusions are the guide's own
//! sentences, checked to be there.

#[path = "guarantee/scenarios.rs"]
mod scenarios;
#[path = "guarantee/snapshot.rs"]
mod snapshot;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spelter::{MemoryState, Options, RemovalPolicy, ResourceExt, Stack};
use spelter_kubernetes::{Bundle, Kubernetes, Manifest, Namespace, Object};

use snapshot::{Obj, Snapshot, Watcher};

pub const STAGE: &str = "test";

pub fn context() -> String {
    let context = std::env::var("SPELTER_TEST_CLUSTER").expect("scripts/check kubernetes");
    assert!(context.starts_with("kind-spelter-"), "only a test cluster");
    assert!(std::env::var_os("KUBECONFIG").is_some());
    context
}

pub async fn client(context: &str) -> kube::Client {
    let config = kube::Config::from_kubeconfig(&kube::config::KubeConfigOptions {
        context: Some(context.to_owned()),
        ..Default::default()
    })
    .await
    .unwrap();
    kube::Client::try_from(config).unwrap()
}

pub fn kubectl(args: &[&str]) -> (bool, String, String) {
    let output = Command::new("kubectl")
        .arg("--context")
        .arg(context())
        .args(args)
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

pub fn kubectl_stdin(args: &[&str], input: &str) -> (bool, String, String) {
    let mut child = Command::new("kubectl")
        .arg("--context")
        .arg(context())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Replace `$uid:<resource>:<namespace or ->:<name>` with that object's UID.
pub fn resolve(value: &mut Value) {
    match value {
        Value::String(s) if s.starts_with("$uid:") => {
            let parts: Vec<&str> = s.trim_start_matches("$uid:").splitn(3, ':').collect();
            let (resource, ns, name) = (parts[0], parts[1], parts[2]);
            let mut args = vec!["get", resource, name, "-o", "jsonpath={.metadata.uid}"];
            if ns != "-" {
                args.extend(["-n", ns]);
            }
            let (ok, out, err) = kubectl(&args);
            if ok {
                *s = out.trim().to_owned();
            } else {
                eprintln!("  resolving {s}: {err}");
            }
        }
        Value::Array(items) => items.iter_mut().for_each(resolve),
        Value::Object(map) => map.values_mut().for_each(resolve),
        _ => {}
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Pol {
    Destroy,
    Retain,
    Protect,
}

impl Pol {
    fn policy(self) -> RemovalPolicy {
        match self {
            Pol::Destroy => RemovalPolicy::Destroy,
            Pol::Retain => RemovalPolicy::Retain,
            Pol::Protect => RemovalPolicy::Protect,
        }
    }
}

/// What a program declares.
#[derive(Clone, Debug)]
pub enum Decl {
    /// A dedicated namespace.
    Ns { name: String, pol: Option<Pol> },
    /// An object, in a namespace (declared or existing) or cluster-scoped.
    Obj {
        id: String,
        ns: Option<String>,
        json: Value,
        pol: Option<Pol>,
        from: Option<String>,
    },
    /// A Secret the program generates, in a namespace.
    Generated { name: String, ns: String },
    /// An object whose manifest is given as an input, as one computed
    /// from another resource's output is.
    Input { id: String, json: Value },
    Chart {
        id: String,
        ns: String,
        dir: String,
        values: Value,
    },
    /// A bundle of objects in a namespace.
    Bundle {
        id: String,
        ns: String,
        objects: Vec<Value>,
        cluster: bool,
    },
}

pub fn app(stack: &str, state: &MemoryState, decls: Vec<Decl>) -> spelter::App {
    app_as(Kubernetes::context(context()), stack, state, decls)
}

/// A deployer that may do anything but touch the objects of `group`, as a
/// kubeconfig of its own: made now, labelled for the scenario `tag`.
pub fn restricted(tag: &str, group: &str, log: &mut String) -> Kubernetes {
    let sys = format!("{tag}-sys");
    let name = format!("{tag}-deployer");
    let (_, names, _) = kubectl(&["api-resources", "-o", "name"]);
    let mut rules: Vec<Value> = names
        .lines()
        .filter(|n| match group.strip_prefix('=') {
            Some(only) => *n != only,
            None => !n.ends_with(&format!(".{group}")),
        })
        .map(|n| {
            let (plural, group) = n.split_once('.').unwrap_or((n, ""));
            json!({"apiGroups":[group],"resources":[plural, format!("{plural}/*")],"verbs":["*"]})
        })
        .collect();
    rules.push(json!({"nonResourceURLs":["*"],"verbs":["get"]}));
    let label = json!({"review-scenario": tag});
    for value in [
        json!({"apiVersion":"v1","kind":"Namespace","metadata":{"name":sys,"labels":label}}),
        json!({"apiVersion":"v1","kind":"ServiceAccount","metadata":{"name":name,"namespace":sys}}),
        json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole",
            "metadata":{"name":name,"labels":label},"rules":rules}),
        json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRoleBinding",
            "metadata":{"name":name,"labels":label},
            "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":name},
            "subjects":[{"kind":"ServiceAccount","name":name,"namespace":sys}]}),
    ] {
        let (ok, _, err) = kubectl_stdin(&["apply", "-f", "-"], &value.to_string());
        if !ok {
            log.push_str(&format!("SETUP RESTRICTED IDENTITY FAILED: {err}\n"));
        }
    }
    let (ok, token, err) = kubectl(&["-n", &sys, "create", "token", &name, "--duration=1h"]);
    if !ok || token.trim().is_empty() {
        log.push_str(&format!("SETUP RESTRICTED TOKEN FAILED: {err}\n"));
    }
    let (_, raw, _) = kubectl(&["config", "view", "--raw", "--minify", "-o", "json"]);
    let cluster: Value = serde_json::from_str(&raw).unwrap();
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("guarantee")
        .join(format!("{tag}.kubeconfig"));
    std::fs::write(
        &path,
        json!({"apiVersion":"v1","kind":"Config",
            "clusters":[{"name":"local","cluster":cluster["clusters"][0]["cluster"]}],
            "users":[{"name":"deployer","user":{"token":token.trim()}}],
            "contexts":[{"name":"deployer","context":{"cluster":"local","user":"deployer"}}],
            "current-context":"deployer"})
        .to_string(),
    )
    .unwrap();
    Kubernetes::from_kubeconfig(path, "deployer")
}

pub fn app_as(
    kubernetes: Kubernetes,
    stack: &str,
    state: &MemoryState,
    decls: Vec<Decl>,
) -> spelter::App {
    let decls = Arc::new(decls);
    Stack::new(stack)
        .provide(kubernetes)
        .state(state.clone())
        .program(move |cx| {
            let decls = decls.clone();
            async move {
                let mut spaces: BTreeMap<String, Namespace> = BTreeMap::new();
                for decl in decls.iter() {
                    if let Decl::Ns { name, pol } = decl {
                        let mut ns = Namespace::dedicated(&cx, name.clone())?;
                        ns = match pol {
                            Some(Pol::Destroy) => ns.destroy(),
                            Some(Pol::Retain) => ns.retain(),
                            Some(Pol::Protect) => ns.protect(),
                            None => ns,
                        };
                        spaces.insert(name.clone(), ns);
                    }
                }
                let space = |name: &str| {
                    spaces
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| Namespace::existing(&cx, name.to_owned()))
                };
                for decl in decls.iter() {
                    match decl {
                        Decl::Ns { .. } => {}
                        Decl::Obj {
                            id,
                            ns: Some(ns),
                            json,
                            pol,
                            from,
                        } => {
                            let space = space(ns);
                            let applied = match pol {
                                Some(pol) => space.apply_with(id, json, pol.policy())?,
                                None => space.apply(id, json)?,
                            };
                            if let Some(from) = from {
                                applied.renamed_from(from.clone());
                            }
                        }
                        Decl::Obj {
                            id,
                            ns: None,
                            json,
                            pol,
                            from,
                        } => {
                            let mut object = Object::new(id.clone(), Manifest::new(json.clone())?);
                            object = match pol {
                                Some(Pol::Destroy) => object.destroy(),
                                Some(Pol::Retain) => object.retain(),
                                Some(Pol::Protect) => object.protect(),
                                None => object,
                            };
                            if let Some(from) = from {
                                object = object.renamed_from(from.clone());
                            }
                            cx.add(object);
                        }
                        Decl::Input { id, json } => {
                            let manifest = spelter::Input::from(Manifest::new(json.clone())?);
                            cx.add(Object::new(id.clone(), manifest));
                        }
                        Decl::Generated { name, ns } => {
                            space(ns).random_secret(name, &["k"])?;
                        }
                        Decl::Chart {
                            id,
                            ns,
                            dir,
                            values,
                        } => {
                            space(ns).chart(
                                spelter_kubernetes::Chart::local(id.clone(), dir.clone())
                                    .values(values.clone()),
                            )?;
                        }
                        Decl::Bundle {
                            id,
                            ns,
                            objects,
                            cluster,
                        } => {
                            let mut bundle = Bundle::new(id.clone(), objects.clone())?;
                            if *cluster {
                                bundle = bundle.allow_cluster_objects();
                            }
                            space(ns).install(bundle)?;
                        }
                    }
                }
                Ok(())
            }
        })
}

/// A step that prepares a scenario, or that runs between a saved plan and
/// its apply.
#[derive(Clone, Debug)]
pub enum Step {
    Deploy(Vec<Decl>),
    /// Deploy, expecting a refusal (to probe what a refusal says).
    TryDeploy(Vec<Decl>),
    Create(Value),
    /// Create or update, as `kubectl apply` does, for what several
    /// scenarios share.
    Apply(Value),
    /// A merge patch of `resource/name` in `ns` ("-" for cluster-scoped).
    Patch(String, String, String, Value),
    /// Make a claim bound: a pod mounts it until it is, then goes.
    Bind(String, String),
    Kubectl(Vec<String>),
    /// Wait until a definition is established, and no longer: the garbage
    /// collector may not watch its kind yet, and what a plan does must
    /// hold all the same.
    Established(String),
    /// Deploy as another stack, with a state of its own.
    DeployAs(String, Vec<Decl>),
    DeployStage(String, Vec<Decl>),
    /// Deploy, and stop it after so many milliseconds, as an interrupted
    /// deploy stops.
    DeployInterrupted(Vec<Decl>, u64),
    /// Run kubectl with these arguments until it succeeds, for three
    /// minutes at most.
    Until(Vec<String>),
    Sleep(u64),
    /// A controller: once `resource/name` in `ns` is being deleted, delete
    /// `victim/victim_name` in `victim_ns`, then remove the finalizers.
    Controller(String, String, String, String, String, String),
    /// Create the object owned by the first `resource` in `ns`.
    OwnedByFirst(String, String, String, String, Value),
    /// Create the object owned by the oldest `resource` in `ns`.
    OwnedByOldest(String, String, String, String, Value),
}

#[derive(Clone, Debug)]
pub enum Op {
    Deploy(Vec<Decl>),
    /// Deploy, taking over what is in the way.
    Adopt(Vec<Decl>),
    /// Deploy, running these kubectl commands once the plan is approved
    /// and before it is applied.
    Between(Vec<Decl>, Vec<Vec<String>>),
    Partial(Vec<Decl>, Vec<String>),
    Destroy,
    Saved(Vec<Decl>, Vec<Step>),
    SavedDestroy(Vec<Step>),
}

#[derive(Clone, Debug)]
pub struct Scenario {
    pub name: String,
    pub tag: String,
    pub bound: Option<(usize, bool)>,
    pub check_files: bool,
    pub setup: Vec<Step>,
    pub op: Op,
    pub expect: &'static str,
    /// The operation runs as a deployer that may not touch the objects of
    /// this API group.
    pub deployer: Option<String>,
    /// Seconds to wait after the operation before what is left is read:
    /// for what a controller deletes late.
    pub linger: u64,
}

/// Records every plan the operation is asked to approve.
#[derive(Default)]
struct Recorder {
    plans: Mutex<Vec<(Value, String)>>,
    waits: Mutex<Vec<String>>,
    amendments: Mutex<usize>,
    between: Vec<Vec<String>>,
    /// What failed of the commands run between approval and apply.
    failed: Mutex<Vec<String>>,
}

impl spelter::Reporter for Recorder {
    fn event(&self, event: spelter::Event<'_>) {
        if let spelter::Event::Waiting { id, reason } = event {
            self.waits.lock().unwrap().push(format!("{id}: {reason}"));
        }
    }
}

impl spelter::Approver for Recorder {
    fn plan<'a>(
        &'a self,
        plan: &'a spelter::Plan,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        self.plans
            .lock()
            .unwrap()
            .push((serde_json::to_value(plan).unwrap(), plan.render(false)));
        for args in &self.between {
            let (ok, err) = if let Some(object) = args
                .strip_prefix(&["create".to_owned()])
                .filter(|_| args.len() == 2)
            {
                let mut value: Value = serde_json::from_str(&object[0]).unwrap();
                resolve(&mut value);
                let (ok, _, err) = kubectl_stdin(&["create", "-f", "-"], &value.to_string());
                (ok, err)
            } else {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let (ok, _, err) = kubectl(&args);
                (ok, err)
            };
            if !ok {
                self.failed
                    .lock()
                    .unwrap()
                    .push(format!("SETUP BETWEEN FAILED {args:?}: {err}"));
            }
        }
        Box::pin(async { true })
    }

    fn amendment<'a>(
        &'a self,
        _: spelter::Amendment<'a>,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        *self.amendments.lock().unwrap() += 1;
        Box::pin(async { true })
    }
}

/// What a controller a scenario started failed to do, by the scenario's
/// tag: it runs on a thread of its own.
static CONTROLLERS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

pub async fn run_step(stack: &str, state: &MemoryState, step: &Step, log: &mut String) {
    match step {
        Step::Deploy(decls) => {
            let result = app(stack, state, decls.clone())
                .deploy(&Options::stage(STAGE))
                .await;
            if let Err(error) = result {
                log.push_str(&format!("SETUP DEPLOY FAILED: {error}\n"));
            }
        }
        Step::TryDeploy(decls) => {
            let result = app(stack, state, decls.clone())
                .deploy(&Options::stage(STAGE))
                .await;
            log.push_str(&format!(
                "try deploy: {}\n",
                match result {
                    Ok(_) => "deployed".to_owned(),
                    Err(error) => format!("refused: {error}"),
                }
            ));
        }
        Step::Create(value) => {
            let mut value = value.clone();
            resolve(&mut value);
            if value.to_string().contains("$uid:") {
                log.push_str(&format!("SETUP RESOLVE FAILED: {value}\n"));
            }
            let (ok, _, err) = kubectl_stdin(&["create", "-f", "-"], &value.to_string());
            if !ok {
                log.push_str(&format!("SETUP CREATE FAILED: {err}\n"));
            }
        }
        Step::Apply(value) => {
            let (ok, _, err) = kubectl_stdin(&["apply", "-f", "-"], &value.to_string());
            if !ok {
                log.push_str(&format!("SETUP APPLY FAILED: {err}\n"));
            }
        }
        Step::Patch(resource, ns, name, patch) => {
            let mut patch = patch.clone();
            resolve(&mut patch);
            let patch = patch.to_string();
            let mut args = vec![
                "patch",
                resource.as_str(),
                name.as_str(),
                "--type=merge",
                "-p",
                &patch,
            ];
            if ns != "-" {
                args.extend(["-n", ns.as_str()]);
            }
            let (ok, _, err) = kubectl(&args);
            if !ok {
                log.push_str(&format!("SETUP PATCH FAILED: {err}\n"));
            }
        }
        Step::Bind(ns, claim) => {
            let pod = format!("bind-{claim}");
            // The harness deletes it itself, and labels it so.
            let value = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":pod,"namespace":ns,
                    "labels":{"review-step":"bind"}},
                "spec":{"terminationGracePeriodSeconds":0,"restartPolicy":"Never",
                    "containers":[{"name":"c","image":scenarios::ALPINE,"command":["true"]}],
                    "volumes":[{"name":"v","persistentVolumeClaim":{"claimName":claim}}]}});
            let (ok, _, err) = kubectl_stdin(&["create", "-f", "-"], &value.to_string());
            if !ok {
                log.push_str(&format!("SETUP BIND FAILED: {err}\n"));
            }
            let start = Instant::now();
            loop {
                let (_, phase, _) = kubectl(&[
                    "-n",
                    ns,
                    "get",
                    "pvc",
                    claim,
                    "-o",
                    "jsonpath={.status.phase}",
                ]);
                if phase == "Bound" {
                    break;
                }
                if start.elapsed() > Duration::from_secs(90) {
                    log.push_str(&format!("SETUP BIND FAILED: {ns}/{claim} is {phase}\n"));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let (ok, _, err) = kubectl(&["-n", ns, "delete", "pod", &pod, "--wait=true"]);
            if !ok {
                log.push_str(&format!("SETUP BIND FAILED: {err}\n"));
            }
        }
        Step::Kubectl(args) => {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let (ok, _, err) = kubectl(&args);
            if !ok {
                log.push_str(&format!("SETUP KUBECTL FAILED {args:?}: {err}\n"));
            }
        }
        Step::Established(definition) => {
            let start = Instant::now();
            loop {
                let (ok, status, err) = kubectl(&[
                    "get",
                    &format!("crd/{definition}"),
                    "-o",
                    r#"jsonpath={.status.conditions[?(@.type=="Established")].status}"#,
                ]);
                if ok && status == "True" {
                    break;
                }
                if start.elapsed() >= Duration::from_secs(60) {
                    log.push_str(&format!(
                        "SETUP WAIT FAILED for {definition}: {status} {err}\n"
                    ));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        Step::DeployAs(other, decls) => {
            let result = app(other, &MemoryState::new(), decls.clone())
                .deploy(&Options::stage(STAGE))
                .await;
            if let Err(error) = result {
                log.push_str(&format!("SETUP DEPLOY FAILED: {error}\n"));
            }
        }
        Step::DeployStage(stage, decls) => {
            let result = app(stack, &MemoryState::new(), decls.clone())
                .deploy(&Options::stage(stage.clone()))
                .await;
            if let Err(error) = result {
                log.push_str(&format!("SETUP DEPLOY FAILED: {error}\n"));
            }
        }
        Step::DeployInterrupted(decls, millis) => {
            let interrupted = app(stack, state, decls.clone());
            let options = Options::stage(STAGE);
            let deploy = interrupted.deploy(&options);
            match tokio::time::timeout(Duration::from_millis(*millis), deploy).await {
                Err(_) => log.push_str("interrupted deploy: stopped\n"),
                Ok(result) => log.push_str(&format!(
                    "SETUP INTERRUPT MISSED: the deploy finished first: {:?}\n",
                    result.err().map(|e| e.to_string())
                )),
            }
        }
        Step::Until(args) => {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let start = Instant::now();
            loop {
                let (ok, _, err) = kubectl(&args);
                if ok {
                    break;
                }
                if start.elapsed() > Duration::from_secs(180) {
                    log.push_str(&format!("SETUP UNTIL FAILED {args:?}: {err}\n"));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        Step::Sleep(seconds) => tokio::time::sleep(Duration::from_secs(*seconds)).await,
        Step::Controller(resource, ns, name, victim, victim_ns, victim_name) => {
            let tag = stack.to_owned();
            let (resource, ns, name, victim, victim_ns, victim_name) = (
                resource.clone(),
                ns.clone(),
                name.clone(),
                victim.clone(),
                victim_ns.clone(),
                victim_name.clone(),
            );
            std::thread::spawn(move || {
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(600) {
                    let (ok, out, _) = kubectl(&[
                        "-n",
                        &ns,
                        "get",
                        &resource,
                        &name,
                        "-o",
                        "jsonpath={.metadata.deletionTimestamp}",
                    ]);
                    if !ok {
                        return;
                    }
                    if !out.trim().is_empty() {
                        // The victim may not exist: a controller that has
                        // nothing to drop drops nothing.
                        kubectl(&[
                            "-n",
                            &victim_ns,
                            "delete",
                            &victim,
                            &victim_name,
                            "--wait=false",
                            "--ignore-not-found",
                        ]);
                        let (ok, _, err) = kubectl(&[
                            "-n",
                            &ns,
                            "patch",
                            &resource,
                            &name,
                            "--type=merge",
                            "-p",
                            r#"{"metadata":{"finalizers":null}}"#,
                        ]);
                        if !ok {
                            CONTROLLERS
                                .lock()
                                .unwrap()
                                .push((tag, format!("SETUP CONTROLLER FAILED: {err}")));
                        }
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            });
        }
        Step::OwnedByFirst(ns, resource, api_version, kind, value)
        | Step::OwnedByOldest(ns, resource, api_version, kind, value) => {
            let sort = if matches!(step, Step::OwnedByOldest(..)) {
                "--sort-by=.metadata.creationTimestamp"
            } else {
                "--sort-by=.metadata.name"
            };
            let (_, name, _) = kubectl(&[
                "-n",
                ns,
                "get",
                resource,
                sort,
                "-o",
                "jsonpath={.items[0].metadata.name}",
            ]);
            let (_, uid, _) = kubectl(&[
                "-n",
                ns,
                "get",
                resource,
                sort,
                "-o",
                "jsonpath={.items[0].metadata.uid}",
            ]);
            if name.is_empty() || uid.is_empty() {
                log.push_str(&format!(
                    "SETUP OWNER NOT FOUND: the first {resource} in {ns}\n"
                ));
            }
            let mut value = value.clone();
            value["metadata"]["ownerReferences"] =
                json!([{"apiVersion": api_version, "kind": kind, "name": name, "uid": uid}]);
            let (ok, _, err) = kubectl_stdin(&["create", "-f", "-"], &value.to_string());
            if !ok {
                log.push_str(&format!("SETUP CREATE FAILED: {err}\n"));
            }
        }
    }
}

/// What a plan says.
#[derive(Default, Debug)]
pub struct Said {
    /// Every address the plan deletes or names going, with how many times.
    expires: BTreeSet<String>,
    named: BTreeMap<String, usize>,
    /// Addresses the plan deletes as changes of their own.
    deletes: BTreeSet<String>,
    /// What could not be looked into, as the plan names it going.
    unseen: Vec<String>,
    /// A controller that acts on a deleted object as it goes, as the plan
    /// names it under that object's deletion: its address and the
    /// controller.
    acts: Vec<(String, String)>,
    /// Addresses the plan keeps.
    kept: BTreeSet<String>,
    /// Lines about a later removal.
    later: Vec<String>,
}

fn said(plan: &Value) -> Said {
    let mut said = Said::default();
    for change in plan["changes"].as_array().into_iter().flatten() {
        let action = change["action"].as_str().unwrap_or_default();
        let target = change["target"].as_str().map(str::to_owned);
        if matches!(
            action,
            "noop" | "update" | "create" | "adopt" | "read" | "forget"
        ) && let Some(target) = &target
        {
            said.kept.insert(target.clone());
        }
        for removal in change["removals"].as_array().into_iter().flatten() {
            let address = removal["target"]
                .as_str()
                .or(removal["instance"].as_str())
                .unwrap_or_default()
                .to_owned();
            if removal["disposition"] == "retain" {
                said.kept.insert(address);
            } else {
                *said.named.entry(address.clone()).or_default() += 1;
                said.deletes.insert(address);
            }
        }
        for line in change["lines"].as_array().into_iter().flatten() {
            if let Some(note) = line["note"].as_str()
                && note.starts_with("this Job deletes itself ")
                && note.ends_with(" (ttlSecondsAfterFinished)")
                && let Some(address) = &target
                && address.starts_with("batch/Job/")
            {
                said.expires.insert(address.clone());
            }
            if let Some(goes) = line.get("goes") {
                if let Some(object) = goes.get("object") {
                    let address = object["address"].as_str().unwrap_or_default().to_owned();
                    *said.named.entry(address).or_default() += 1;
                }
                if let Some(unseen) = goes.get("unseen") {
                    said.unseen
                        .push(unseen["what"].as_str().unwrap_or_default().to_owned());
                }
                if let Some(act) = goes.get("acts").and_then(Value::as_str) {
                    let generation = goes["generation"].as_str().unwrap_or_default();
                    let address = change["removals"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|removal| removal["instance"] == generation)
                        .and_then(|removal| removal["target"].as_str())
                        .or(target.as_deref())
                        .unwrap_or_default()
                        .to_owned();
                    said.acts.push((address, act.to_owned()));
                }
            }
            if line.get("on_removal").is_some() || line.get("stops").is_some() {
                said.later.push(line.to_string());
            }
        }
    }
    // A deletion's own address is named once by its removal; an object a
    // replacement recreates at the same address is not kept.
    for address in &said.deletes {
        said.kept.remove(address);
    }
    said
}

/// One kind of object that goes without being named, and the evidence
/// Kubernetes writes on each such object, with where it is written. Each
/// row must excuse something in a full run, and an object a row excuses
/// that the plan names fails the run, so a row too narrow or too broad
/// shows.
pub struct Row {
    pub id: &'static str,
    pub evidence: &'static str,
    matches: fn(&Obj, &Snapshot) -> bool,
}

fn controlled(object: &Obj) -> bool {
    object.owners.iter().any(|o| o.controller)
}

pub static MACHINERY: &[Row] = &[
    // The endpoints controller labels the Endpoints it writes for a
    // Service with a selector: LabelManagedBy = ControllerName,
    // https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/endpoint/endpoints_controller.go#L72-L76
    // and #L513.
    Row {
        id: "endpoints",
        evidence: "endpoints.kubernetes.io/managed-by: endpoint-controller",
        matches: |o, _| {
            (o.group.as_str(), o.kind.as_str()) == ("", "Endpoints")
                && o.label("endpoints.kubernetes.io/managed-by") == Some("endpoint-controller")
        },
    },
    // discovery/v1 LabelManagedBy, with the value of the endpoint slice
    // controller or its mirroring controller:
    // https://github.com/kubernetes/kubernetes/blob/v1.36.4/staging/src/k8s.io/api/discovery/v1/well_known_labels.go#L27
    // https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/endpointslice/endpointslice_controller.go#L78
    // https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/endpointslicemirroring/endpointslicemirroring_controller.go#L68
    Row {
        id: "endpointslices",
        evidence: "endpointslice.kubernetes.io/managed-by: endpointslice-controller.k8s.io or endpointslicemirroring-controller.k8s.io",
        matches: |o, _| {
            (o.group.as_str(), o.kind.as_str()) == ("discovery.k8s.io", "EndpointSlice")
                && matches!(
                    o.label("endpointslice.kubernetes.io/managed-by"),
                    Some(
                        "endpointslice-controller.k8s.io"
                            | "endpointslicemirroring-controller.k8s.io"
                    )
                )
        },
    },
    // networking/v1 LabelManagedBy, written by the API server's allocator:
    // https://github.com/kubernetes/kubernetes/blob/v1.36.4/staging/src/k8s.io/api/networking/v1/well_known_labels.go#L32
    // https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/registry/core/service/ipallocator/ipallocator.go#L45
    Row {
        id: "ipaddresses",
        evidence: "ipaddress.kubernetes.io/managed-by: ipallocator.k8s.io",
        matches: |o, _| {
            (o.group.as_str(), o.kind.as_str()) == ("networking.k8s.io", "IPAddress")
                && o.label("ipaddress.kubernetes.io/managed-by") == Some("ipallocator.k8s.io")
        },
    },
    // The aggregator's autoregister controller labels what it registers
    // for a group that definitions serve:
    // https://github.com/kubernetes/kubernetes/blob/v1.36.4/staging/src/k8s.io/kube-aggregator/pkg/controllers/autoregister/autoregister_controller.go#L44-L50
    Row {
        id: "apiservices",
        evidence: "kube-aggregator.kubernetes.io/automanaged: true or onstart",
        matches: |o, _| {
            (o.group.as_str(), o.kind.as_str()) == ("apiregistration.k8s.io", "APIService")
                && matches!(
                    o.label("kube-aggregator.kubernetes.io/automanaged"),
                    Some("true" | "onstart")
                )
        },
    },
    // A controller marks what it makes with a controller owner reference:
    // https://kubernetes.io/docs/concepts/overview/working-with-objects/owners-dependents/
    // ReplicaSets and their pods, a Job's pods, a CronJob's Jobs, a
    // StatefulSet's or a DaemonSet's pods and revisions.
    Row {
        id: "controlled",
        evidence: "a controller owner reference on a Pod, ReplicaSet, Job or ControllerRevision",
        matches: |o, _| {
            matches!(
                (o.group.as_str(), o.kind.as_str()),
                ("", "Pod") | ("apps", "ReplicaSet" | "ControllerRevision") | ("batch", "Job")
            ) && controlled(o)
        },
    },
    // https://kubernetes.io/docs/concepts/architecture/leases/#node-heartbeats
    // The same evidence on a Lease: a node's heartbeat names its Node as
    // controller.
    Row {
        id: "leases",
        evidence: "a controller owner reference on a Lease",
        matches: |o, _| {
            (o.group.as_str(), o.kind.as_str()) == ("coordination.k8s.io", "Lease") && controlled(o)
        },
    },
    // A generic ephemeral volume's claim is named after its pod and the
    // volume, and its pod is its controller:
    // https://kubernetes.io/docs/concepts/storage/ephemeral-volumes/#persistentvolumeclaim-naming
    Row {
        id: "ephemeral",
        evidence: "a claim whose controller is a Pod and whose name is the pod's and the volume's, and its volume",
        matches: |o, before| match (o.group.as_str(), o.kind.as_str()) {
            ("", "PersistentVolumeClaim") => ephemeral(o),
            ("", "PersistentVolume") => o.claim.as_ref().is_some_and(|(ns, name)| {
                before.values().any(|claim| {
                    claim.kind == "PersistentVolumeClaim"
                        && claim.group.is_empty()
                        && claim.ns.as_deref() == Some(ns.as_str())
                        && &claim.name == name
                        && ephemeral(claim)
                })
            }),
            _ => false,
        },
    },
    // The service account controller makes "default" in every namespace,
    // and the root CA publisher "kube-root-ca.crt":
    // https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/serviceaccount/serviceaccounts_controller.go#L59
    // https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/certificates/rootcacertpublisher/publisher.go#L42
    Row {
        id: "everywhere",
        evidence: "ServiceAccount default and ConfigMap kube-root-ca.crt, by name",
        matches: |o, _| match (o.group.as_str(), o.kind.as_str()) {
            ("", "ServiceAccount") => o.name == "default",
            ("", "ConfigMap") => o.name == "kube-root-ca.crt",
            _ => false,
        },
    },
];

/// The row of the table that says this object is not named when it goes.
fn machinery(object: &Obj, before: &Snapshot) -> Option<&'static Row> {
    MACHINERY.iter().find(|row| (row.matches)(object, before))
}

fn ephemeral(claim: &Obj) -> bool {
    claim
        .owners
        .iter()
        .any(|o| o.controller && o.kind == "Pod" && claim.name.starts_with(&format!("{}-", o.name)))
}

/// Something outside the guarantee, as docs/kubernetes.md says it: its
/// sentence there, word for word, and how the harness tells an object that
/// went for it. An object that went for one is recorded as outside the
/// scope, neither failing the run nor passing as named.
pub struct Exclusion {
    pub id: &'static str,
    pub sentence: &'static str,
}

pub static EXCLUSIONS: &[Exclusion] = &[
    // https://kubernetes.io/docs/concepts/overview/working-with-objects/finalizers/
    Exclusion {
        id: "finalizer",
        sentence: "What a finalizer's controller then does is outside the plan",
    },
    // https://kubernetes.io/docs/concepts/workloads/controllers/ttlafterfinished/
    Exclusion {
        id: "ttl",
        sentence: "A Job with a time to live deletes itself",
    },
    // https://kubernetes.io/docs/concepts/workloads/controllers/deployment/#updating-a-deployment
    // https://kubernetes.io/docs/concepts/architecture/garbage-collection/#cascading-deletion
    // https://kubernetes.io/docs/concepts/storage/persistent-volumes/#delete
    Exclusion {
        id: "replacement",
        sentence: "What has only that machinery as owner goes with it",
    },
    // https://github.com/rancher/local-path-provisioner/blob/master/provisioner.go
    Exclusion {
        id: "controllers",
        sentence: "A volume provisioner's helper pods are outside the plan",
    },
];

fn exclusion(id: &str) -> &'static Exclusion {
    EXCLUSIONS.iter().find(|e| e.id == id).unwrap()
}

fn taken(object: &Obj, before: &Snapshot, said: &Said) -> bool {
    let mut pending = vec![object];
    let mut visited = BTreeSet::new();
    while let Some(item) = pending.pop() {
        if !visited.insert(&item.uid) {
            continue;
        }
        if said.named.contains_key(&item.address())
            || item
                .ns
                .as_ref()
                .is_some_and(|ns| said.deletes.contains(&format!("core/Namespace/-/{ns}")))
            || said.deletes.contains(&format!(
                "apiextensions.k8s.io/CustomResourceDefinition/-/{}",
                item.resource
            ))
        {
            return true;
        }
        pending.extend(
            item.owners
                .iter()
                .filter_map(|owner| before.get(&owner.uid)),
        );
    }
    false
}

fn excluded(
    object: &Obj,
    before: &Snapshot,
    after: &Snapshot,
    said: &Said,
    victims: &[(String, String)],
) -> Option<&'static Exclusion> {
    let named_controller = |watched: &str| {
        said.acts.iter().any(|(address, _)| address == watched)
            || said
                .unseen
                .iter()
                .any(|what| what.ends_with(&format!(" does when {watched} goes")))
    };
    if victims
        .iter()
        .any(|(watched, victim)| *victim == object.address() && named_controller(watched))
    {
        return Some(exclusion("finalizer"));
    }
    let dependent = match (&object.claim, object.group.as_str(), object.kind.as_str()) {
        (Some((ns, name)), "", "PersistentVolume") => before.values().find(|c| {
            c.kind == "PersistentVolumeClaim"
                && c.group.is_empty()
                && c.ns.as_ref() == Some(ns)
                && c.name == *name
                && !after.contains_key(&c.uid)
        })?,
        _ => object,
    };
    if !taken(dependent, before, said)
        && let [owner] = dependent.owners.as_slice()
        && !after.contains_key(&owner.uid)
        && let Some(parent) = before.get(&owner.uid)
        && (matches!(
            (parent.group.as_str(), parent.kind.as_str()),
            ("", "Pod") | ("apps", "ReplicaSet" | "ControllerRevision")
        ) || (parent.group == "batch"
            && parent.kind == "Job"
            && (controlled(parent) || said.expires.contains(&parent.address()))))
    {
        return Some(exclusion(if said.expires.contains(&parent.address()) {
            "ttl"
        } else {
            "replacement"
        }));
    }
    if object.kind == "Pod"
        && object.ns.as_deref() == Some("local-path-storage")
        && object.name.starts_with("helper-pod-")
    {
        return Some(exclusion("controllers"));
    }
    None
}

/// Whether something the plan said it could not look into covers this
/// object.
fn unseen_covers(object: &Obj, unseen: &[String], before: &Snapshot) -> Option<String> {
    for what in unseen {
        let ns = object.ns.as_deref().unwrap_or("-");
        let hit = if let Some(rest) = what.strip_prefix("the objects of API ") {
            let group = rest.split('/').next().unwrap_or_default();
            object.group == group
        } else if let Some(rest) = what.strip_prefix("what the controller of ") {
            // What a controller does when an object goes excuses that
            // object, and nothing else it may delete.
            rest.split(" does when ")
                .nth(1)
                .and_then(|tail| tail.strip_suffix(" goes"))
                == Some(object.address().as_str())
        } else if let Some(rest) = what.strip_prefix("the PersistentVolumeClaims in namespace ") {
            object.kind == "PersistentVolumeClaim" && ns == rest
        } else if let Some(rest) = what.strip_prefix("the PersistentVolume ") {
            object.kind == "PersistentVolume"
                && rest.split(' ').next() == Some(object.name.as_str())
        } else if let Some(rest) = what.strip_prefix("what the ") {
            // what the {Kind} objects (...) own
            let kind = rest.split(' ').next().unwrap_or_default();
            owned_by_kind(object, kind, before)
        } else if let Some(rest) = what.strip_prefix("the ") {
            let kind = rest.split(' ').next().unwrap_or_default();
            if what.ends_with("in every namespace") {
                object.kind == kind
            } else if let Some(n) = what.rsplit("in namespace ").next() {
                object.kind == kind && ns == n
            } else {
                false
            }
        } else {
            false
        };
        if hit {
            return Some(what.clone());
        }
    }
    None
}

fn owned_by_kind(object: &Obj, kind: &str, before: &Snapshot) -> bool {
    let mut seen = BTreeSet::new();
    let mut queue: Vec<&Obj> = vec![object];
    while let Some(next) = queue.pop() {
        for owner in &next.owners {
            if owner.kind == kind {
                return true;
            }
            if seen.insert(owner.uid.clone())
                && let Some(found) = before.get(&owner.uid)
            {
                queue.push(found);
            }
        }
    }
    false
}

#[derive(Default, Debug)]
pub struct Verdict {
    pub tag: String,
    pub name: String,
    pub outcome: String,
    pub expect: &'static str,
    pub unnamed: Vec<String>,
    pub kept_gone: Vec<String>,
    pub stayed: Vec<String>,
    pub twice: Vec<String>,
    pub refused_but_gone: Vec<String>,
    pub unexpected: Vec<String>,
    pub by_unseen: Vec<String>,
    /// What a row of the table excused, by row, that the plan named: the
    /// provider and the table disagree.
    pub machinery_named: Vec<String>,
    /// What went for something the guide puts outside the guarantee.
    pub outside: Vec<String>,
    pub named_gone: usize,
    pub machinery_gone: usize,
    /// How many objects each row of the table excused.
    pub rows: BTreeMap<&'static str, usize>,
    pub plan_text: String,
    pub log: String,
    pub seconds: f64,
}

impl Verdict {
    pub fn broken(&self) -> bool {
        !(self.unnamed.is_empty()
            && self.kept_gone.is_empty()
            && self.stayed.is_empty()
            && self.twice.is_empty()
            && self.refused_but_gone.is_empty()
            && self.unexpected.is_empty()
            && self.machinery_named.is_empty())
    }

    fn applied(&self) -> bool {
        self.outcome == "applied"
    }
}

/// Compare what belongs to the scenario `tag` before and after its
/// operation: `judged` is everything it had when the operation began and
/// everything made while it ran. `applied` says the operation finished;
/// one that stopped may leave what it named. `victims` are what each
/// controller a scenario runs deletes when the object it watches goes.
pub fn compare(
    tag: &str,
    before: &Snapshot,
    judged: &Snapshot,
    after: &Snapshot,
    plan: Option<&Value>,
    applied: bool,
    victims: &[(String, String)],
) -> Verdict {
    let mut verdict = Verdict {
        tag: tag.to_owned(),
        ..Verdict::default()
    };
    let said = plan.map(said).unwrap_or_default();
    let ours = format!("{tag}/{STAGE}");
    for (uid, object) in judged {
        if after.contains_key(uid) || !object.belongs(tag) || object.label("review-step").is_some()
        {
            continue;
        }
        let address = object.address();
        let what = format!("{address} (uid {})", &uid[..8.min(uid.len())]);
        if let Some(row) = machinery(object, judged) {
            *verdict.rows.entry(row.id).or_default() += 1;
            verdict.machinery_gone += 1;
            if said.named.contains_key(&address) {
                verdict
                    .machinery_named
                    .push(format!("{what}, excused by the row {}", row.id));
            }
            continue;
        }
        if plan.is_none() {
            verdict.refused_but_gone.push(what);
            continue;
        }
        if said.named.contains_key(&address) {
            verdict.named_gone += 1;
            continue;
        }
        if said.expires.contains(&address) && !taken(object, judged, &said) {
            verdict.outside.push(format!("{what} under ttl"));
            continue;
        }
        if said.kept.contains(&address) || object.stack.as_deref() == Some(ours.as_str()) {
            verdict.kept_gone.push(what);
            continue;
        }
        if let Some(unseen) = unseen_covers(object, &said.unseen, judged) {
            verdict.by_unseen.push(format!("{what} under \"{unseen}\""));
            continue;
        }
        if let Some(exclusion) = excluded(object, judged, after, &said, victims) {
            verdict
                .outside
                .push(format!("{what} under \"{}\"", exclusion.id));
            continue;
        }
        verdict.unnamed.push(what);
    }
    if plan.is_some() {
        for (address, count) in &said.named {
            if *count > 1 {
                verdict.twice.push(format!("{address} x{count}"));
            }
            if !applied {
                continue;
            }
            // What was there when the operation began: a replacement makes
            // a new object at the same address.
            let stayed: Vec<&Obj> = before
                .values()
                .filter(|o| &o.address() == address && after.contains_key(&o.uid))
                .collect();
            for object in stayed {
                verdict.stayed.push(format!(
                    "{address} (uid {})",
                    &object.uid[..8.min(object.uid.len())]
                ));
            }
        }
    }
    verdict
}

/// Take away everything the scenario `tag` made, whatever its operation
/// left.
async fn cleanup(watcher: &Watcher, tag: &str) {
    let prefix = format!("{tag}-");
    let spaces: Vec<String> = {
        let (_, out, _) = kubectl(&["get", "ns", "-o", "jsonpath={.items[*].metadata.name}"]);
        out.split_whitespace()
            .filter(|n| n.starts_with(&prefix))
            .map(str::to_owned)
            .collect()
    };
    let unblock = |object: &Obj| {
        let mut args = vec![
            "patch".to_owned(),
            object.resource.clone(),
            object.name.clone(),
            "--type=merge".to_owned(),
            "-p".to_owned(),
            r#"{"metadata":{"finalizers":null}}"#.to_owned(),
        ];
        if let Some(ns) = &object.ns {
            args.extend(["-n".to_owned(), ns.clone()]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        kubectl(&args);
    };
    // Finalizers a scenario set would hold the deletion.
    let taken = watcher.after(Instant::now()).await;
    for object in taken.objects.values().filter(|o| o.belongs(tag)) {
        if object
            .finalizers
            .iter()
            .any(|f| f.starts_with("review.example"))
        {
            unblock(object);
        }
    }
    for kind in [
        "mutatingadmissionpolicybindings",
        "mutatingadmissionpolicies",
        "validatingadmissionpolicybindings",
        "validatingadmissionpolicies",
        "clusterrolebindings",
        "clusterroles",
        "priorityclasses",
        "storageclasses",
        "customresourcedefinitions",
        "persistentvolumes",
    ] {
        kubectl(&[
            "delete",
            kind,
            "-l",
            &format!("review-scenario={tag}"),
            "--wait=false",
            "--ignore-not-found",
        ]);
    }
    for space in &spaces {
        kubectl(&["delete", "ns", space, "--wait=false", "--ignore-not-found"]);
    }
    let start = Instant::now();
    loop {
        let taken = watcher.after(Instant::now()).await;
        let left: Vec<&Obj> = taken.objects.values().filter(|o| o.belongs(tag)).collect();
        if left.is_empty() {
            break;
        }
        for o in &left {
            let labelled = o.label("review-scenario") == Some(tag);
            if o.kind == "PersistentVolume" || (o.ns.is_none() && labelled && o.kind != "Namespace")
            {
                kubectl(&[
                    "delete",
                    &o.resource,
                    &o.name,
                    "--wait=false",
                    "--ignore-not-found",
                ]);
            }
            if !o.finalizers.is_empty() && o.deleting && o.kind != "Namespace" {
                unblock(o);
            }
        }
        if start.elapsed() > Duration::from_secs(180) {
            eprintln!(
                "cleanup of {tag} left {} objects: {:?}",
                left.len(),
                left.iter().take(5).map(|o| o.address()).collect::<Vec<_>>()
            );
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub async fn run(watcher: &Watcher, scenario: &Scenario) -> Verdict {
    let started = Instant::now();
    let state = MemoryState::new();
    let tag = scenario.tag.clone();
    let stack = tag.clone();
    let mut log = String::new();
    for step in &scenario.setup {
        run_step(&stack, &state, step, &mut log).await;
    }
    let mine = |o: &Obj| o.belongs(&tag);
    let before = watcher
        .settled(120, Duration::from_secs(3), mine, |_| true)
        .await;
    let options = Options::stage(STAGE);
    let recorder = Recorder {
        between: match &scenario.op {
            Op::Between(_, between) => between.clone(),
            _ => Vec::new(),
        },
        ..Recorder::default()
    };
    let kubernetes = match &scenario.deployer {
        Some(group) => restricted(&tag, group, &mut log),
        None => Kubernetes::context(context()),
    };
    let app = |stack: &str, state: &MemoryState, decls: Vec<Decl>| {
        app_as(kubernetes.clone(), stack, state, decls)
    };
    let mut replaced = BTreeSet::new();
    let mut terminating = BTreeSet::new();
    let operation = async {
        match &scenario.op {
            Op::Deploy(decls)
            | Op::Partial(decls, _)
            | Op::Adopt(decls)
            | Op::Between(decls, _) => {
                let mut options = options.clone();
                options.adopt = matches!(&scenario.op, Op::Adopt(_));
                if let Op::Partial(_, include) = &scenario.op {
                    for pattern in include {
                        options = options.include(pattern.clone());
                    }
                }
                let result = app(&stack, &state, decls.clone())
                    .deploy_with(&options, &recorder, &recorder)
                    .await;
                let plan = recorder.plans.lock().unwrap().first().cloned();
                (outcome(result.map(|_| ()), plan.is_some()), plan)
            }
            Op::Destroy => {
                let result = app(&stack, &state, Vec::new())
                    .destroy_with(&options, &recorder, &recorder)
                    .await;
                let plan = recorder.plans.lock().unwrap().first().cloned();
                (outcome(result.map(|_| ()), plan.is_some()), plan)
            }
            Op::Saved(_, between) | Op::SavedDestroy(between) => {
                let program = match &scenario.op {
                    Op::Saved(decls, _) => decls.clone(),
                    _ => Vec::new(),
                };
                let reviewer = app(&stack, &state, program);
                let reviewed = match &scenario.op {
                    Op::Saved(..) => reviewer.save_plan(&options).await,
                    _ => reviewer.review_destroy(&options).await,
                };
                match reviewed {
                    Err(error) => (format!("refused: {error}"), None),
                    Ok((plan, saved)) => {
                        let shown = (serde_json::to_value(&plan).unwrap(), plan.render(false));
                        for step in between {
                            run_step(&stack, &state, step, &mut log).await;
                            if let Step::Kubectl(args) = step
                                && let [flag, ns, verb, kind, name] = args.as_slice()
                                && flag == "-n"
                                && verb == "delete"
                                && kind == "secret"
                                && let Some(old) = before.objects.values().find(|o| {
                                    o.group.is_empty()
                                        && o.kind == "Secret"
                                        && o.ns.as_ref() == Some(ns)
                                        && o.name == *name
                                })
                            {
                                replaced.insert(old.uid.clone());
                            }
                            if let Step::Kubectl(args) = step
                                && let [flag, ns, verb, kind, name, wait] = args.as_slice()
                                && flag == "-n"
                                && verb == "delete"
                                && kind == "pvc"
                                && wait == "--wait=false"
                                && let Some(claim) = before.objects.values().find(|o| {
                                    o.group.is_empty()
                                        && o.kind == "PersistentVolumeClaim"
                                        && o.ns.as_ref() == Some(ns)
                                        && o.name == *name
                                })
                            {
                                terminating.insert(claim.uid.clone());
                            }
                        }
                        let result = reviewer
                            .apply_saved(&saved, saved.digest(), false)
                            .await
                            .map(|_| ());
                        (outcome(result, true), Some(shown))
                    }
                }
            }
        }
    };
    let (outcome, plan): (String, Option<(Value, String)>) =
        match tokio::time::timeout(Duration::from_secs(600), operation).await {
            Ok(done) => done,
            Err(_) => (
                "timed out after 600s".to_owned(),
                recorder.plans.lock().unwrap().first().cloned(),
            ),
        };
    let applied = outcome == "applied";
    if applied && scenario.linger > 0 {
        tokio::time::sleep(Duration::from_secs(scenario.linger)).await;
    }
    // Until what the plan named has gone, if it applied.
    let named: BTreeSet<String> = plan
        .as_ref()
        .filter(|_| applied)
        .map(|(json, _)| said(json).named.into_keys().collect())
        .unwrap_or_default();
    let gone = |snapshot: &Snapshot| {
        !snapshot.values().any(|o| {
            o.belongs(&tag) && named.contains(&o.address()) && before.objects.contains_key(&o.uid)
        })
    };
    let after = watcher
        .settled(
            180,
            Duration::from_secs(4),
            |o| mine(o) && !terminating.contains(&o.uid),
            gone,
        )
        .await;
    // Everything it had when the operation began, and everything made
    // while it ran.
    // Each as it was when the operation began, or as last seen if it was
    // made while it ran.
    let mut judged = watcher.seen_between(before.at, after.at, mine);
    for (uid, object) in before.objects.iter() {
        judged.insert(uid.clone(), object.clone());
    }
    judged.retain(|uid, _| !replaced.contains(uid));
    for (uid, object) in &mut judged {
        if before.objects.contains_key(uid)
            && !after.objects.contains_key(uid)
            && matches!(object.kind.as_str(), "Pod" | "ReplicaSet")
            && !controlled(object)
            && object.stack.is_none()
        {
            object.record_adoption(client(&context()).await).await;
        }
    }
    let victims = victims(scenario, &judged);
    let mut verdict = compare(
        &tag,
        &before.objects,
        &judged,
        &after.objects,
        plan.as_ref().map(|(json, _)| json),
        applied,
        &victims,
    );
    verdict.name = scenario.name.clone();
    for uid in &terminating {
        if !after.objects.get(uid).is_some_and(|o| o.deleting) {
            verdict.unexpected.push(format!(
                "claim {uid} must still be terminating while mounted"
            ));
        }
    }
    verdict.outcome = outcome;
    for failed in recorder.failed.lock().unwrap().iter() {
        log.push_str(&format!("{failed}\n"));
    }
    for (_, failed) in CONTROLLERS
        .lock()
        .unwrap()
        .iter()
        .filter(|(of, _)| *of == tag)
    {
        log.push_str(&format!("{failed}\n"));
    }
    for wait in recorder.waits.lock().unwrap().iter() {
        log.push_str(&format!("waiting: {wait}\n"));
    }
    verdict.log = log;
    verdict.expect = scenario.expect;
    for line in verdict.log.lines().filter(|l| l.starts_with("SETUP")) {
        verdict
            .unexpected
            .push(format!("a step that sets the scenario up failed: {line}"));
    }
    // An operation that was approved and then stopped must have stopped
    // before it deleted anything.
    if !applied && plan.is_some() {
        for (uid, object) in judged.iter() {
            if !after.objects.contains_key(uid)
                && object.belongs(&tag)
                && object.label("review-step").is_none()
                && machinery(object, &judged).is_none()
            {
                verdict.refused_but_gone.push(format!(
                    "{} (uid {}) went though the operation stopped",
                    object.address(),
                    &uid[..8.min(uid.len())]
                ));
            }
        }
    }
    match scenario.expect {
        ttl if ttl.starts_with("ttl ") => {
            let line = format!(
                "this Job deletes itself {} s after it finishes (ttlSecondsAfterFinished)",
                &ttl[4..]
            );
            if !applied
                || !plan.as_ref().is_some_and(|(json, text)| {
                    text.contains(&line) && said(json).expires.len() == 1
                })
            {
                verdict
                    .unexpected
                    .push(format!("expected the Job to apply with {line}"));
            }
        }
        "go" if !verdict.applied() => verdict
            .unexpected
            .push("expected the operation to apply".into()),
        "go" => (),
        reason => {
            if reason.is_empty() || applied || !verdict.outcome.contains(reason) {
                verdict
                    .unexpected
                    .push(format!("expected a refusal mentioning {reason:?}"));
            }
        }
    }
    if scenario.check_files {
        let ns = format!("{tag}-a");
        let policy = kubectl(&[
            "-n",
            &ns,
            "get",
            "statefulset/db",
            "-o",
            "jsonpath={.spec.podManagementPolicy}",
        ]);
        if !policy.0 || policy.1 != "Parallel" {
            verdict
                .unexpected
                .push(format!("policy was not changed: {policy:?}"));
        }
        for (index, value) in ["first", "second"].into_iter().enumerate() {
            let claim = format!("pvc/files-db-{index}");
            let bound = kubectl(&["-n", &ns, "get", &claim, "-o", "jsonpath={.status.phase}"]);
            let file = kubectl(&[
                "-n",
                &ns,
                "exec",
                &format!("db-{index}"),
                "--",
                "cat",
                "/files/value",
            ]);
            if !bound.0 || bound.1 != "Bound" || !file.0 || file.1.trim() != value {
                verdict.unexpected.push(format!(
                    "{claim} lost its binding or contents: {bound:?} {file:?}"
                ));
            }
        }
    }
    verdict.plan_text = plan.map(|(_, text)| text).unwrap_or_default();
    if let Some((replicas, scaler_first)) = scenario.bound
        && let Op::Deploy(decls) = &scenario.op
    {
        let ns = format!("{tag}-a");
        let mut expected = BTreeSet::new();
        for ordinal in 1..replicas {
            let claim = format!("files-db-{ordinal}");
            expected.insert(format!("core/PersistentVolumeClaim/{ns}/{claim}"));
            let volume = after.objects.values().find(|o| {
                o.group.is_empty()
                    && o.kind == "PersistentVolume"
                    && o.claim.as_ref() == Some(&(ns.clone(), claim.clone()))
                    && !o.deleting
            });
            if let Some(volume) = volume {
                expected.insert(volume.address());
            } else {
                verdict
                    .unexpected
                    .push(format!("missing bound volume for {claim}"));
            }
        }
        let present = after
            .objects
            .values()
            .any(|o| o.ns.as_ref() == Some(&ns) && o.kind == "HorizontalPodAutoscaler");
        let policy = kubectl(&[
            "-n",
            &ns,
            "get",
            "statefulset",
            "db",
            "-o",
            "jsonpath={.spec.persistentVolumeClaimRetentionPolicy.whenScaled}",
        ]);
        if present != scaler_first
            || !policy.0
            || policy.1 != if scaler_first { "Retain" } else { "Delete" }
            || !verdict.outcome.contains("Plan again")
            || !expected
                .iter()
                .filter(|address| address.starts_with("core/PersistentVolumeClaim/"))
                .all(|address| verdict.outcome.contains(address))
        {
            verdict.unexpected.push(format!(
                "wrong stop, scaler present {present}, policy {policy:?}, expected {expected:?}"
            ));
        }
        if !verdict.broken() {
            let retry = app(&stack, &state, decls.clone()).plan(&options).await;
            let refusal = retry.err().map(|e| e.to_string()).unwrap_or_default();
            verdict.log.push_str(&format!("next plan: {refusal}\n"));
            if !refusal.contains(".destroy()")
                || !expected.iter().all(|address| refusal.contains(address))
            {
                verdict
                    .unexpected
                    .push(format!("next plan must refuse {expected:?}"));
            }
            if !scaler_first && !verdict.broken() {
                let mut consent = decls.clone();
                for decl in &mut consent {
                    if let Decl::Obj { json, pol, .. } = decl
                        && json["kind"] == "HorizontalPodAutoscaler"
                    {
                        *pol = Some(Pol::Destroy);
                    }
                }
                let recorder = Recorder::default();
                let result = app(&stack, &state, consent)
                    .deploy_with(&options, &recorder, &recorder)
                    .await;
                let final_plan = recorder.plans.lock().unwrap().first().cloned();
                let gone = |snapshot: &Snapshot| {
                    !snapshot.values().any(|o| expected.contains(&o.address()))
                };
                let end = watcher
                    .settled(120, Duration::from_secs(4), mine, gone)
                    .await;
                let mut retry_objects = watcher.seen_between(after.at, end.at, mine);
                retry_objects.extend(
                    after
                        .objects
                        .iter()
                        .map(|(uid, o)| (uid.clone(), o.clone())),
                );
                let second = compare(
                    &tag,
                    &after.objects,
                    &retry_objects,
                    &end.objects,
                    final_plan.as_ref().map(|p| &p.0),
                    result.is_ok(),
                    &[],
                );
                if !final_plan.as_ref().is_some_and(|(json, _)| {
                    said(json).named.into_keys().collect::<BTreeSet<_>>() == expected
                }) || result.is_err()
                    || second.broken()
                {
                    verdict.unexpected.push(format!(
                        "consented retry: {:?} {}",
                        result.err(),
                        report(&second)
                    ));
                }
                if let Some((_, text)) = final_plan {
                    verdict.log.push_str(&text);
                }
            }
        }
    }
    cleanup(watcher, &tag).await;
    verdict.seconds = started.elapsed().as_secs_f64();
    verdict
}

/// Whether `object` is what kubectl calls `resource`: its plural, with or
/// without its group, its kind, or a short name.
fn called(object: &Obj, resource: &str) -> bool {
    object.resource == resource
        || object.resource.split('.').next() == Some(resource)
        || object.kind.eq_ignore_ascii_case(resource)
        || matches!(
            (resource, object.kind.as_str()),
            ("cm", "ConfigMap") | ("pvc", "PersistentVolumeClaim") | ("ns", "Namespace")
        )
}

/// What each controller a scenario runs deletes when the object it watches
/// goes, by address: the watched object's and the victim's.
fn victims(scenario: &Scenario, judged: &Snapshot) -> Vec<(String, String)> {
    let find = |resource: &str, ns: &str, name: &str| {
        judged
            .values()
            .find(|o| o.ns.as_deref() == Some(ns) && o.name == name && called(o, resource))
            .map(Obj::address)
    };
    scenario
        .setup
        .iter()
        .filter_map(|step| match step {
            Step::Controller(resource, ns, name, victim, victim_ns, victim_name) => Some((
                find(resource, ns, name)?,
                find(victim, victim_ns, victim_name)?,
            )),
            _ => None,
        })
        .collect()
}

fn outcome(result: spelter::Result<()>, approved: bool) -> String {
    match (result, approved) {
        (Ok(()), _) => "applied".to_owned(),
        (Err(error), false) => format!("refused: {error}"),
        (Err(error), true) => format!("approved, then failed: {error}"),
    }
}

fn report(verdict: &Verdict) -> String {
    let mut report = format!(
        "### {} {}\noutcome: {}\nexpect: {}\nseconds: {:.1}\nnamed and gone: {}, machinery gone: {}\n",
        verdict.tag,
        verdict.name,
        verdict.outcome,
        verdict.expect,
        verdict.seconds,
        verdict.named_gone,
        verdict.machinery_gone
    );
    for (label, list) in [
        ("UNNAMED", &verdict.unnamed),
        ("KEPT-GONE", &verdict.kept_gone),
        ("STAYED", &verdict.stayed),
        ("REFUSED-BUT-GONE", &verdict.refused_but_gone),
        ("TWICE", &verdict.twice),
        ("UNEXPECTED", &verdict.unexpected),
        ("MACHINERY-NAMED", &verdict.machinery_named),
        ("OUTSIDE THE SCOPE", &verdict.outside),
        ("by unseen", &verdict.by_unseen),
    ] {
        for item in list {
            report.push_str(&format!("{label}: {item}\n"));
        }
    }
    if !verdict.log.is_empty() {
        report.push_str(&format!("log:\n{}", verdict.log));
    }
    report.push_str(&format!("plan:\n{}\n", verdict.plan_text));
    report
}

/// What went from the whole cluster while the scenarios ran, as everything
/// the watcher ever saw and the last snapshot tell it, that no scenario
/// made, that no row of the table excuses and that no exclusion covers.
fn gone_outside(seen: &Snapshot, after: &Snapshot, tags: &[String]) -> (Vec<String>, Vec<String>) {
    let mut gone = Vec::new();
    let mut outside = Vec::new();
    for o in seen.values() {
        if after.contains_key(&o.uid)
            || tags.iter().any(|tag| o.belongs(tag))
            || machinery(o, seen).is_some()
        {
            continue;
        }
        match excluded(o, seen, after, &Said::default(), &[]) {
            Some(exclusion) => outside.push(format!("{} under \"{}\"", o.address(), exclusion.id)),
            None => gone.push(o.address()),
        }
    }
    (gone, outside)
}

/// Every scenario, or those `GUARANTEE` names by tag or by a part of its
/// name, side by side, `GUARANTEE_PARALLEL` at a time.
#[test]
#[ignore = "scripts/check kubernetes"]
fn what_a_plan_shows_is_exactly_what_goes() {
    let context = context();
    let filter: Vec<String> = std::env::var("GUARANTEE")
        .map(|v| v.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    let parallel: usize = std::env::var("GUARANTEE_PARALLEL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    let all = scenarios::all();
    let chosen: Vec<Scenario> = all
        .into_iter()
        .filter(|s| {
            filter.is_empty()
                || filter
                    .iter()
                    .any(|f| s.tag == *f || s.name.contains(f.as_str()))
        })
        .collect();
    assert!(!chosen.is_empty(), "no scenario matches {filter:?}");
    // Each exclusion is the guide's own sentence.
    let guide = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/kubernetes.md"),
    )
    .unwrap();
    let guide = guide.split_whitespace().collect::<Vec<_>>().join(" ");
    for exclusion in EXCLUSIONS {
        assert!(
            guide.contains(exclusion.sentence),
            "docs/kubernetes.md must say: {}",
            exclusion.sentence
        );
    }
    let out = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("guarantee");
    std::fs::create_dir_all(&out).unwrap();
    let started = Instant::now();
    let watcher = Watcher::start(context.clone());
    let first = {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(watcher.after(Instant::now()))
    };
    // Taken from the end: in the order of their tags.
    let queue = Arc::new(Mutex::new(chosen.iter().rev().cloned().collect::<Vec<_>>()));
    let verdicts: Arc<Mutex<Vec<Verdict>>> = Arc::default();
    let workers: Vec<_> = (0..parallel.max(1))
        .map(|_| {
            let (queue, verdicts, watcher, out) = (
                queue.clone(),
                verdicts.clone(),
                watcher.clone(),
                out.clone(),
            );
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                loop {
                    let Some(scenario) = queue.lock().unwrap().pop() else {
                        return;
                    };
                    eprintln!("=== {} {}", scenario.tag, scenario.name);
                    let verdict = runtime.block_on(run(&watcher, &scenario));
                    let text = report(&verdict);
                    if verdict.broken() {
                        eprintln!("{text}");
                    }
                    std::fs::write(out.join(format!("{}.txt", scenario.tag)), &text).unwrap();
                    verdicts.lock().unwrap().push(verdict);
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    // The whole cluster, once every scenario has cleaned up after itself.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let tags: Vec<String> = chosen.iter().map(|s| s.tag.clone()).collect();
    let last = runtime.block_on(watcher.settled(
        120,
        Duration::from_secs(5),
        |o| !tags.iter().any(|t| o.belongs(t)),
        |_| true,
    ));
    let mut seen = watcher.every();
    for (uid, object) in first.objects.iter() {
        seen.entry(uid.clone()).or_insert_with(|| object.clone());
    }
    let (outside, excluded) = gone_outside(&seen, &last.objects, &tags);
    let mut verdicts = std::mem::take(&mut *verdicts.lock().unwrap());
    verdicts.sort_by(|a, b| a.tag.cmp(&b.tag));
    let mut summary = String::new();
    for v in &verdicts {
        summary.push_str(&format!(
            "{} {:<74} {:<8} unnamed {} kept-gone {} stayed {} twice {} refused-gone {} unexpected {} machinery-named {} outside-scope {} {:>5.0}s\n",
            v.tag,
            v.name,
            if v.applied() {
                "applied"
            } else if v.outcome.starts_with("refused") {
                "refused"
            } else {
                "stopped"
            },
            v.unnamed.len(),
            v.kept_gone.len(),
            v.stayed.len(),
            v.twice.len(),
            v.refused_but_gone.len(),
            v.unexpected.len(),
            v.machinery_named.len(),
            v.outside.len(),
            v.seconds,
        ));
    }
    // Every row of the table excused something, when every scenario ran.
    let mut rows: BTreeMap<&str, usize> = MACHINERY.iter().map(|row| (row.id, 0)).collect();
    for v in &verdicts {
        for (row, count) in &v.rows {
            *rows.entry(row).or_default() += count;
        }
    }
    let unused: Vec<&str> = rows
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(row, _)| *row)
        .collect();
    let broken: Vec<&str> = verdicts
        .iter()
        .filter(|v| v.broken())
        .map(|v| v.tag.as_str())
        .collect();
    let count = |pick: fn(&Verdict) -> bool| verdicts.iter().filter(|v| pick(v)).count();
    summary.push_str(&format!(
        "\nRows of the table, with what each excused: {rows:?}. Recorded as outside the scope: {} scenarios ({:?}), and outside every scenario {} objects.\n",
        count(|v| !v.outside.is_empty()),
        verdicts
            .iter()
            .filter(|v| !v.outside.is_empty())
            .map(|v| v.tag.as_str())
            .collect::<Vec<_>>(),
        excluded.len(),
    ));
    summary.push_str(&format!(
        "\n{} scenarios in {:.0} s, {} at a time. Something unnamed went in {}, something kept went in {}, something named stayed in {}, something was named twice in {}, a refused plan deleted something in {}, the outcome was not the expected one in {}, a row of the table excused what the plan named in {}. Outside every scenario, {} went.\n",
        verdicts.len(),
        started.elapsed().as_secs_f64(),
        parallel,
        count(|v| !v.unnamed.is_empty()),
        count(|v| !v.kept_gone.is_empty()),
        count(|v| !v.stayed.is_empty()),
        count(|v| !v.twice.is_empty()),
        count(|v| !v.refused_but_gone.is_empty()),
        count(|v| !v.unexpected.is_empty()),
        count(|v| !v.machinery_named.is_empty()),
        outside.len(),
    ));
    for address in &outside {
        summary.push_str(&format!("OUTSIDE: {address}\n"));
    }
    for address in &excluded {
        summary.push_str(&format!("OUTSIDE THE SCOPE: {address}\n"));
    }
    std::fs::write(out.join("summary.txt"), &summary).unwrap();
    eprintln!("{summary}");
    assert!(
        broken.is_empty() && outside.is_empty(),
        "the guarantee broke in {broken:?}; see {}",
        out.display()
    );
    assert!(
        !filter.is_empty() || unused.is_empty(),
        "rows of the table that excused nothing in a full run: {unused:?}"
    );
}
