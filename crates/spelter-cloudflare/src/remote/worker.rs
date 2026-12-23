use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use reqwest::{
    Method,
    multipart::{Form, Part},
};
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{Artifact, Error, Evidence, Found, Identity, Mark, Result};

use super::api::Api;
use super::{Cloudflare, ScriptAttrs, Service, WorkerRecord, carries, owner_mark};
use crate::binding::{
    Allow, BUILD_VAR, Binding, ONLINE_VAR, QUEUES_VAR, SCHEMAS_VAR, Secrets, queue_handlers,
    tail_consumers,
};
use crate::worker::{Schemas, WorkerAttrs, WorkerProps};

pub(crate) fn script_name(identity: Identity<'_>) -> String {
    crate::local::name(identity)
}

pub(crate) fn owner_tag(identity: Identity<'_>) -> String {
    format!("{}{}", super::OWNER_TAG, identity.instance)
}

pub(crate) fn tags(of: Identity<'_>) -> Result<[String; 4]> {
    let marks = [of.instance, of.stack, of.stage, of.id];
    let tags: [String; 4] = std::array::from_fn(|i| format!("{}{}", super::MARKS[i], marks[i]));
    let names = ["instance", "stack name", "stage name", "ID"];
    match tags.iter().zip(names).find(|(tag, _)| tag.len() > 1024) {
        Some((tag, what)) => Err(Error::invalid(format!(
            "the Worker's {what} tag would be {} bytes, and Cloudflare allows at most 1024. Choose a shorter {what}",
            tag.len()
        ))),
        None => Ok(tags),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Whose {
    ThisStage(String),
    Spelter,
    NotSpelter,
}

impl Whose {
    pub(crate) async fn of(
        api: &super::api::Api,
        account: &str,
        script: &str,
        identity: Identity<'_>,
    ) -> Result<Whose> {
        let tags = super::tags_of(api, account, script).await?;
        let marked: Vec<&String> = (tags.iter())
            .filter(|t| super::MARKS.iter().any(|m| t.starts_with(m)))
            .collect();
        if let [owner] = marked[..]
            && let Some(instance) = owner.strip_prefix(super::OWNER_TAG)
        {
            let path = format!("/accounts/{account}/workers/workers/{script}/versions/latest");
            let version: Value = api.get(&path).await?;
            let text = |name: &str| {
                let bindings = version["bindings"].as_array().into_iter().flatten();
                let mut found = bindings.filter(|b| b["name"] == name && b["type"] == "plain_text");
                found.next().and_then(|binding| binding["text"].as_str())
            };
            let (Some(stage), Some(id)) = (text("SPELTER_STAGE"), text("SPELTER_FUNCTION")) else {
                return Ok(Whose::Spelter);
            };
            let named = script_name(Identity {
                id,
                instance,
                naming_id: None,
                ..identity
            });
            let ours = stage == identity.stage && named == script;
            return Ok(if ours {
                Whose::ThisStage(id.to_owned())
            } else {
                Whose::Spelter
            });
        }
        Ok(match super::owner_mark(&tags) {
            Mark {
                stack: Some(stack),
                stage: Some(stage),
                id: Some(id),
                instance: Some(_),
                ..
            } if stack == identity.stack && stage == identity.stage => Whose::ThisStage(id),
            _ if marked.is_empty() => Whose::NotSpelter,
            _ => Whose::Spelter,
        })
    }
}

/// The code of Cloudflare's refusal of a Worker's [exports](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/).
const UNRECONCILED: u64 = 100402;
const WRONG_SCHEDULE: u64 = 10100;

fn refused_flags(errors: &Value, flags: &[String]) -> Option<Error> {
    let words = |message: &str| -> Vec<String> {
        let words = message.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
        words.map(str::to_owned).collect()
    };
    let mut errors = errors.as_array()?.iter();
    let (named, said, code) = errors.find_map(|error| {
        let said = error["message"].as_str()?;
        let words = words(said);
        let named: Vec<&str> = (flags.iter())
            .filter(|flag| words.contains(flag))
            .map(String::as_str)
            .collect();
        (!named.is_empty()).then(|| (named, said, error["code"].as_u64().unwrap_or_default()))
    })?;
    let (noun, named) = match named[..] {
        [one] => ("flag", one.to_owned()),
        _ => ("flags", named.join(" and ")),
    };
    Some(Error::invalid(format!(
        "Cloudflare refused the compatibility {noun} {named} of this Worker (code {code}): {said}"
    )))
}

async fn unreconciled(
    api: &super::api::Api,
    account: &str,
    identity: Identity<'_>,
    errors: &[Value],
) -> Result<Error> {
    let mut said = Vec::new();
    for (scenario, class, scripts) in crate::durable::reasons(errors) {
        let (mut ours, mut theirs) = (Vec::new(), Vec::new());
        for script in scripts {
            match Whose::of(api, account, &script, identity).await? {
                Whose::ThisStage(id) => ours.push(id),
                _ => theirs.push(script),
            }
        }
        said.push(crate::durable::unreconciled(
            &scenario, &class, &ours, &theirs,
        ));
    }
    if said.is_empty() {
        said.push(format!("Cloudflare refused the Durable Object classes of this Worker and gave no reason (code {UNRECONCILED})"));
    }
    Ok(Error::conflict(said.join("; ")))
}

fn service(identity: Identity<'_>, account: &str) -> Service {
    Service {
        account_id: account.to_owned(),
        name: script_name(identity),
        owner: owner_tag(identity),
    }
}

pub(crate) fn service_name(name: &str, props: &WorkerProps) -> Option<String> {
    props
        .events
        .iter()
        .any(|event| event == "fetch")
        .then(|| name.to_owned())
}

pub(crate) fn metadata(
    identity: Identity<'_>,
    (props, prior): (&WorkerProps, Option<&WorkerProps>),
    allow: Vec<Allow>,
    secrets: &Secrets,
    schemas: Option<&str>,
) -> Result<Value> {
    let (bindings, deliveries) = crate::local::bindings(allow)?;
    let mut all: BTreeMap<String, Value> = BTreeMap::new();
    for (name, binding) in bindings {
        let mut value = json!(binding);
        value["name"] = json!(name);
        if let Binding::Workflow {
            workflow_name,
            script_name: host,
            ..
        } = &binding
        {
            let host = host.clone().unwrap_or_else(|| script_name(identity));
            value["workflow_name"] = json!(crate::workflows::named(&host, workflow_name));
        }
        all.insert(name, value);
    }
    for name in secrets.keys() {
        all.insert(
            name.clone(),
            json!({"name": name, "type": crate::values::SECRET_TEXT}),
        );
    }
    let queues = queue_handlers(&deliveries);
    let calls = |binding: &Value| {
        binding["type"] == "durable_object_namespace"
            || (binding["type"] == "service" && binding.get("entrypoint").is_some())
    };
    let objects =
        !props.classes.is_empty() || !props.entrypoints.is_empty() || (all.values()).any(calls);
    let online = serde_json::to_string(&props.online)?;
    for (name, text) in [
        ("SPELTER_FUNCTION", Some(identity.id)),
        ("SPELTER_STAGE", Some(identity.stage)),
        (QUEUES_VAR, queues.as_deref()),
        (BUILD_VAR, objects.then_some(props.module.digest.as_str())),
        (ONLINE_VAR, (!props.online.is_empty()).then_some(&*online)),
        (SCHEMAS_VAR, schemas),
    ] {
        let Some(text) = text else { continue };
        all.insert(
            name.to_owned(),
            json!(crate::Allowed {
                name: name.to_owned(),
                binding: Binding::PlainText {
                    text: text.to_owned()
                },
            }),
        );
    }
    let tails = tail_consumers(&deliveries);
    let mut metadata = json!({
        "main_module": "index.js",
        "compatibility_date": props.compatibility_date,
        "bindings": all.into_values().collect::<Vec<_>>(),
    });
    if !props.compatibility_flags.is_empty() {
        metadata["compatibility_flags"] = json!(props.compatibility_flags);
    }
    if !tails.is_empty() {
        let tails = tails.iter().map(|service| json!({"service": service}));
        metadata["tail_consumers"] = tails.collect();
    }
    super::limits_and_logs(&mut metadata, props.cpu_ms, props.subrequests, props.logs);
    if props.assets.is_some() {
        metadata["assets"] = json!({"config": props.asset_handling.clone().unwrap_or_default()});
    }
    if let Some(placement) = &props.placement {
        metadata["placement"] = placement.upload();
    }
    if !props.containers.is_empty() {
        let classes = (props.containers.iter()).map(|class| json!({"class_name": class}));
        metadata["containers"] = classes.collect();
    }
    exported(&mut metadata, props, prior);
    Ok(metadata)
}

fn exported(metadata: &mut Value, props: &WorkerProps, prior: Option<&WorkerProps>) {
    if let Some(exports) = crate::durable::exports(props, prior) {
        metadata["exports"] = exports;
    }
    if crate::durable::exports_classes(props) {
        metadata["main_module"] = json!(crate::durable::MAIN);
    }
}

/// What stands in for the program's own module. An object that started from it would
/// keep it for as long as somebody calls it, so none starts.
const EMPTY: &str = r#"import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";
const said = "this Worker is being deployed";
export default { fetch: () => new Response(said, { status: 503 }) };
export const durable = () => class extends DurableObject {
  constructor(ctx, env) { super(ctx, env); throw new Error(said); }
};
export const entrypoint = () => class extends WorkerEntrypoint {};
export const workflow = (_, Workflow) => class extends Workflow {};
"#;

fn modules(module: &Artifact, props: &WorkerProps) -> Result<Form> {
    let mut form = Form::new();
    for (path, bytes) in module.read_dir()? {
        let name = path
            .to_str()
            .ok_or_else(|| Error::invalid("a module path is not UTF-8"))?
            .replace('\\', "/");
        let mime = match Path::new(&name).extension().and_then(|e| e.to_str()) {
            Some("js") => "application/javascript+module",
            Some("wasm") => "application/wasm",
            _ => {
                return Err(Error::invalid(format!(
                    "unexpected file {name} in the Worker module"
                )));
            }
        };
        form = form.part(
            name.clone(),
            Part::bytes(bytes).file_name(name).mime_str(mime)?,
        );
    }
    with_classes(form, props)
}

fn with_classes(mut form: Form, props: &WorkerProps) -> Result<Form> {
    if crate::durable::exports_classes(props) {
        let main = crate::durable::main_module("./index.js", props);
        let part = Part::text(main).file_name(crate::durable::MAIN);
        form = form.part(
            crate::durable::MAIN,
            part.mime_str("application/javascript+module")?,
        );
    }
    Ok(form)
}

pub(crate) fn digest(metadata: &Value, props: &WorkerProps) -> String {
    let mut parts = vec![
        metadata.clone(),
        json!(props.module.digest),
        json!(props.crons),
    ];
    parts.extend(props.assets.as_ref().map(|assets| json!(assets.digest)));
    parts.extend((!props.workflows.is_empty()).then(|| json!(props.workflows)));
    parts.extend((!props.entrypoints.is_empty()).then(|| json!(props.entrypoints)));
    Artifact::content_digest(Value::Array(parts).to_string())
}

pub(crate) fn check_files(files: &Artifact) -> Result<()> {
    super::assets::Assets::read(files).map(drop)
}

/// A secret binding carries its text, as `wrangler deploy --secrets-file`
/// sends it and the upload reference lists it,
/// <https://developers.cloudflare.com/api/workers/legacy/scripts/methods/update/>.
fn with_secrets(mut metadata: Value, secrets: &Secrets) -> Value {
    if let Some(bindings) = metadata["bindings"].as_array_mut() {
        for binding in bindings {
            if let Some(secret) = binding["name"].as_str().and_then(|name| secrets.get(name))
                && binding["type"] == crate::values::SECRET_TEXT
            {
                binding["text"] = json!(secret.expose());
            }
        }
    }
    metadata
}

/// Whether a binding is tied to another Worker. Cloudflare then keeps the one that
/// was there at the upload, also when it is made again.
fn names_another(metadata: &Value) -> bool {
    let bindings = metadata["bindings"].as_array();
    (bindings.into_iter().flatten())
        .any(|b| b.get("service").is_some() || b.get("script_name").is_some())
}

/// The last finished deploy, and the digest it left.
type Last<'a> = Option<(&'a WorkerProps, &'a str)>;

/// The steps of the live upload, which a deploy that failed after it may have
/// made. One from before uploads carried them is the last deploy's or has none.
fn ran(live: Option<&ScriptAttrs>, worker: &WorkerRecord, last: Last<'_>) -> Schemas {
    let written = worker.schemas.as_deref().and_then(crate::durable::read);
    written.unwrap_or_else(|| {
        let live = live.and_then(|live| live.digest.as_deref());
        let last = last.filter(|(_, digest)| live == Some(*digest));
        last.map(|(props, _)| props.schemas.clone())
            .unwrap_or_default()
    })
}

impl Cloudflare {
    pub(crate) async fn schemas_ran(
        &self,
        identity: Identity<'_>,
        last: Last<'_>,
    ) -> Result<Schemas> {
        let service = service(identity, &self.account_id()?);
        Ok(match service.read(self.api().await?).await? {
            Some((live, _, worker)) if carries(&service.owner, &owner_mark(&worker.tags)) => {
                ran(Some(&live), &worker, last)
            }
            _ => Schemas::new(),
        })
    }

    pub(crate) async fn worker_url(&self, name: &str, public: bool) -> Result<Option<String>> {
        if !public {
            return Ok(None);
        }
        let account = self.account_id()?;
        let subdomain = super::account_subdomain(self.api().await?, &account).await?;
        Ok(Some(format!("https://{name}.{subdomain}.workers.dev")))
    }

    pub(crate) async fn worker_observe(
        &self,
        identity: Identity<'_>,
        props: &WorkerProps,
    ) -> Result<Option<Found<WorkerAttrs>>> {
        let account = self.account_id()?;
        let service = service(identity, &account);
        let api = self.api().await?;
        let Some((script, evidence, worker)) = service.read(api).await? else {
            return Ok(None);
        };
        let attrs = WorkerAttrs {
            url: self
                .worker_url(&service.name, props.public && script.workers_dev)
                .await?,
            digest: script.digest.unwrap_or_default(),
            owner: service.owner,
            service: service_name(&service.name, props),
            version: script.version,
            account_id: Some(account),
            config: None,
            public: script.workers_dev,
            tailed_by: crate::tail::recorded(worker.tailed_by()),
            fixtures: None,
            name: service.name,
        };
        Ok(Some(Found::new(attrs, evidence)))
    }

    pub(crate) async fn worker_apply(
        &self,
        identity: Identity<'_>,
        (props, last): (&WorkerProps, Last<'_>),
        allow: Vec<Allow>,
        secrets: &Secrets,
        (given_changed, unfinished): (bool, bool),
        may_write: impl Fn(&Evidence) -> bool,
    ) -> Result<WorkerAttrs> {
        self.require_general_deploy()?;
        let account = self.account_id()?;
        let api = self.api().await?;
        let service = service(identity, &account);
        let (current, carried) = service.current(api, &may_write).await?;
        let had = ran(current.as_ref(), &carried, last);
        if let Some(edited) = crate::durable::edited(props, &had) {
            return Err(edited);
        }
        let schemas = crate::durable::written(&crate::durable::most(props, &had));
        let prior = last.map(|(prior, _)| prior);
        let mut metadata = metadata(identity, (props, prior), allow, secrets, schemas.as_deref())?;
        let digest = digest(&metadata, props);
        let consumers: Vec<String> = (metadata["tail_consumers"].as_array().into_iter().flatten())
            .filter_map(|consumer| consumer["service"].as_str().map(str::to_owned))
            .collect();
        let tails_differ = carried.tailed_by() != consumers;
        let (marked, retag) = service.tags(carried.tags, tags(identity)?)?;
        metadata["tags"] = json!(marked);
        metadata["annotations"] = json!({"workers/message": format!("spelter:{digest}")});
        let upload = async |create: bool| {
            let mut metadata = with_secrets(metadata.clone(), secrets);
            if let Some(updates) = &props.object_updates {
                metadata["code_update_strategy"] = json!(updates);
            }
            let form = modules(&props.module, props)?;
            let assets = props.assets.as_ref().map(super::assets::Assets::read);
            if let Some(assets) = assets.transpose()? {
                if create {
                    service.create(api, &marked).await?;
                }
                let version = current.as_ref().and_then(|w| w.version.as_ref());
                let (jwt, _) = service
                    .upload_assets(api, assets, &may_write, version)
                    .await?;
                metadata["assets"]["jwt"] = json!(jwt);
            }
            let form = form.part(
                "metadata",
                Part::text(metadata.to_string()).mime_str("application/json")?,
            );
            let request = api.request(Method::PUT, &service.path()).multipart(form);
            let flags = &props.compatibility_flags;
            let refused = |errors: &Value| {
                errors[0]["code"] == UNRECONCILED || refused_flags(errors, flags).is_some()
            };
            match api.send_or_errors(request, refused).await? {
                Ok(_) => Ok(()),
                Err(errors) => match refused_flags(&json!(errors), flags) {
                    Some(refusal) => Err(refusal),
                    None => Err(unreconciled(api, &account, identity, &errors).await?),
                },
            }
        };
        let stale = current
            .as_ref()
            .is_none_or(|a| a.digest.as_ref() != Some(&digest))
            || tails_differ
            || (unfinished && (!consumers.is_empty() || names_another(&metadata)))
            || (given_changed && !secrets.is_empty());
        self.delete_undeclared(&service.name, &props.workflows)
            .await?;
        if stale {
            upload(current.is_none()).await?;
        }
        self.register_workflows(&service.name, &props.workflows)
            .await?;
        let forgot = service.forget_secrets(api, &metadata["bindings"]).await?;
        if forgot {
            upload(false).await?;
        }
        let deployed = service
            .managed(api, &may_write)
            .await?
            .filter(|a| a.digest.as_ref() == Some(&digest))
            .ok_or_else(|| {
                Error::not_ready("waiting for Cloudflare to report the deployed Worker")
            })?;
        if retag && !stale && !forgot {
            service.tag(api, &marked).await?;
        }
        if deployed.workers_dev != props.public || deployed.preview_urls {
            service.set_route(api, props.public).await?;
        }
        #[derive(Deserialize)]
        struct Schedules {
            #[serde(default)]
            schedules: Vec<Schedule>,
        }
        #[derive(Deserialize)]
        struct Schedule {
            cron: String,
        }
        let schedules = format!("{}/schedules", service.path());
        let current: Schedules = api.get(&schedules).await?;
        let mut current: Vec<String> = current.schedules.into_iter().map(|s| s.cron).collect();
        let mut wanted = props.crons.clone();
        current.sort();
        wanted.sort();
        if current != wanted {
            let body: Vec<Value> = props
                .crons
                .iter()
                .map(|cron| json!({"cron": cron}))
                .collect();
            let request = api.request(Method::PUT, &schedules).json(&body);
            let wrong = |errors: &Value| errors[0]["code"] == WRONG_SCHEDULE;
            if let Err(errors) = api.send_or_errors(request, wrong).await? {
                let said = errors[0]["message"].as_str().unwrap_or("no reason given");
                return Err(Error::invalid(format!(
                    "Cloudflare refused the schedules of this Worker: {said}. Its code is live, and its schedules stay as they were. Correct .cron(), such as cron!(\"0 5 * * *\") for 05:00 UTC each day, and deploy again"
                )));
            }
        }
        Ok(WorkerAttrs {
            url: self.worker_url(&service.name, props.public).await?,
            service: service_name(&service.name, props),
            owner: service.owner,
            name: service.name,
            digest,
            version: deployed.version,
            account_id: Some(account),
            config: None,
            public: props.public,
            tailed_by: crate::tail::recorded(consumers),
            fixtures: None,
        })
    }

    /// Cloudflare refuses a binding to a Worker that has no code, or does not export
    /// the class. So one that others bind before it is written goes up empty.
    pub(crate) async fn worker_stand_in(
        &self,
        identity: Identity<'_>,
        props: &WorkerProps,
    ) -> Result<()> {
        self.require_general_deploy()?;
        let (account, api) = (self.account_id()?, self.api().await?);
        let service = service(identity, &account);
        let marks = tags(identity)?;
        match service.read(api).await? {
            None => drop(service.create(api, &marks).await?),
            Some((script, _, worker)) => {
                if !carries(&service.owner, &owner_mark(&worker.tags)) {
                    return Err(Error::conflict(format!(
                        "somebody else has a Worker of the name {} by now",
                        service.name
                    )));
                }
                if script.version.is_some() {
                    return Ok(());
                }
            }
        }
        let mut metadata = json!({
            "main_module": "index.js",
            "compatibility_date": props.compatibility_date,
            "bindings": [],
            "tags": marks,
        });
        exported(&mut metadata, props, None);
        let index = Part::text(EMPTY).file_name("index.js");
        let form = Form::new().part("index.js", index.mime_str("application/javascript+module")?);
        let metadata = Part::text(metadata.to_string()).mime_str("application/json")?;
        let form = with_classes(form, props)?.part("metadata", metadata);
        let _: Value = api
            .send(api.request(Method::PUT, &service.path()).multipart(form))
            .await?;
        Ok(())
    }

    /// Cloudflare refuses to delete a script that still consumes a queue
    /// (code 10064, seen on the service on 2026-12-19), also with
    /// [`force`](https://developers.cloudflare.com/api/workers/legacy/scripts/methods/delete/).
    /// One that another Worker refers to goes only with it. Workers that refer to each
    /// other need it, and only when nobody else does and none consumes a queue.
    pub(crate) async fn worker_delete(
        &self,
        identity: Identity<'_>,
        circle: &[Identity<'_>],
        may_write: impl Fn(&Evidence) -> bool,
    ) -> Result<()> {
        self.require_general_deploy()?;
        let account = self.account_id()?;
        let api = self.api().await?;
        let service = service(identity, &account);
        if service.managed(api, may_write).await?.is_none() {
            return Ok(());
        }
        let request = api.request(Method::DELETE, &service.worker_path());
        let bound = |errors: &Value| STILL_BOUND.iter().any(|code| errors[0]["code"] == *code);
        let Err(_bound) = api.send_or_errors(request, bound).await? else {
            return Ok(());
        };
        if !circle.is_empty() {
            self.may_go(identity, circle).await?;
        }
        let users = service.users(api).await?;
        if users.is_empty() {
            return service.delete(api).await;
        }
        let going: BTreeSet<String> = circle.iter().map(|gone| script_name(*gone)).collect();
        if !users.is_subset(&going) {
            return Err(kept(identity, &[identity], &users));
        }
        let forced = format!("{}?force=true", service.worker_path());
        let _: Value = api.send(api.request(Method::DELETE, &forced)).await?;
        Ok(())
    }

    /// Of Workers that refer to each other none goes when one has to stay, for a
    /// Worker outside or for a queue. One alone is asked for as well when it has
    /// workflows, which are deleted before it.
    pub(crate) async fn may_go(
        &self,
        identity: Identity<'_>,
        circle: &[Identity<'_>],
    ) -> Result<()> {
        let name = script_name(identity);
        let alone = [identity];
        let circle = match circle {
            [] if self.workflows_of(&name, &[]).await?.is_empty() => return Ok(()),
            [] => &alone,
            all => all,
        };
        let (account, api) = (self.account_id()?, self.api().await?);
        let going: BTreeSet<String> = circle.iter().map(|gone| script_name(*gone)).collect();
        for gone in circle {
            let member = service(*gone, &account);
            let Some(worker) = member.worker(api).await? else {
                continue;
            };
            if !carries(&member.owner, &owner_mark(&worker.tags)) {
                return Err(Error::conflict(format!(
                    "{} ({}) has another owner by now, so {}",
                    gone.id,
                    member.name,
                    staying(circle)
                )));
            }
            let mut users = member.users(api).await?;
            users.retain(|user| !going.contains(user));
            if !users.is_empty() {
                return Err(kept(*gone, circle, &users));
            }
            if !(self.worker_contents(Some(&member.name)).await?.waits).is_empty() {
                return Err(Error::conflict(format!(
                    "{} ({}) still consumes a queue, so {}. Take the queue from it and run this again",
                    gone.id,
                    member.name,
                    staying(circle)
                )));
            }
        }
        Ok(())
    }
}

fn staying(circle: &[Identity<'_>]) -> String {
    let ids: BTreeSet<&str> = circle.iter().map(|gone| gone.id).collect();
    let ids: Vec<&str> = ids.into_iter().collect();
    match ids[..] {
        [_] => "it stays".to_owned(),
        [one, other] => format!("{one} and {other} both stay"),
        _ => format!("{} all stay", ids.join(", ")),
    }
}

fn kept(used: Identity<'_>, circle: &[Identity<'_>], users: &BTreeSet<String>) -> Error {
    let all: Vec<&str> = users.iter().map(String::as_str).collect();
    let (use_it, binding) = match all.len() {
        1 => ("uses", "its binding"),
        _ => ("use", "their bindings"),
    };
    Error::conflict(format!(
        "{} still {use_it} {} ({}), so {}. Remove {binding} and run this again",
        all.join(" and "),
        used.id,
        script_name(used),
        staying(circle)
    ))
}

/// A Worker that another one still binds, by a service, by an object, or as the
/// Worker its events go to.
const STILL_BOUND: [u64; 3] = [10142, 10064, 100109];

impl Service {
    /// The Workers that refer to this one.
    // https://github.com/cloudflare/workers-sdk/blob/main/packages/wrangler/src/delete.ts
    async fn users(&self, api: &Api) -> Result<BTreeSet<String>> {
        let references = format!("{}/references", self.path());
        let Some(references) = api.found(&references, &[]).await? else {
            return Ok(BTreeSet::new());
        };
        let tails = format!(
            "/accounts/{}/workers/tails/by-consumer/{}",
            self.account_id, self.name
        );
        let tails: Value = api.get(&tails).await?;
        let mut users = BTreeSet::new();
        let services = &references["services"];
        for list in [
            &services["incoming"],
            &references["durable_objects"],
            &references["dispatch_outbounds"],
        ] {
            let list = list.as_array().into_iter().flatten();
            users.extend(list.map(|user| named(&user["service"])));
        }
        if services["pages_function"] == true {
            users.insert("a Pages project".to_owned());
        }
        for domain in references["domains"].as_array().into_iter().flatten() {
            let host = domain["hostname"].as_str().unwrap_or("of its own");
            users.insert(format!("the domain {host}"));
        }
        for tail in tails.as_array().into_iter().flatten() {
            let producer = &tail["producer"];
            let script = producer.get("script").unwrap_or(&producer["service"]);
            users.insert(named(script));
        }
        users.remove(&self.name);
        Ok(users)
    }
}

fn named(user: &Value) -> String {
    user.as_str()
        .unwrap_or("a Worker without a name")
        .to_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_refused_flag_is_named_only_by_its_whole_name() {
        let flags = ["nodejs_compat".to_owned()];
        let refused = |message: &str| {
            let errors = serde_json::json!([{"code": 10021, "message": message}]);
            super::refused_flags(&errors, &flags).map(|error| error.to_string())
        };
        assert_eq!(
            refused("No such compatibility flag: nodejs_compat_v2"),
            None
        );
        assert_eq!(
            refused("No such compatibility flag: nodejs_compat").unwrap(),
            "Cloudflare refused the compatibility flag nodejs_compat of this Worker (code 10021): No such compatibility flag: nodejs_compat"
        );
    }
}
