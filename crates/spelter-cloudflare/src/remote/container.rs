use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{Apply, Artifact, Changes, Error, ErrorKind, Forecast, Identity, Planning, Result};
use spelter_image::{Architecture, Engine, Image, Registry};

use super::api::Api;
use super::resources::{Remote, generated, pages};
use crate::container::{
    Application, ApplicationAttrs, ApplicationProps, EXECUTABLE, ImageSource, InstanceType,
};

const REGISTRY: &str = "registry.cloudflare.com";
const ALREADY_HAS_ONE: u64 = 1608;
const GONE: u64 = 1609;
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 120 });

#[derive(Clone, Deserialize)]
struct Runs {
    image: String,
    #[serde(default)]
    vcpu: Option<f64>,
    #[serde(default)]
    memory_mib: Option<u64>,
}

#[derive(Deserialize)]
struct Record {
    id: String,
    name: String,
    #[serde(default)]
    max_instances: Option<u32>,
    configuration: Runs,
    #[serde(default)]
    health: Value,
    #[serde(default)]
    durable_objects: Value,
}

impl Record {
    fn idle(&self) -> bool {
        let counts = self.health["instances"].as_object();
        counts.is_some_and(|counts| {
            let mut counts = counts.iter();
            counts.all(|(state, count)| ["stopped", "failed"].contains(&&**state) || *count == 0)
        })
    }
}

/// The rollout a deploy started or found, since when it waits for it, and
/// what it last said of it.
#[derive(Clone)]
pub(super) struct Watched {
    wanted: Wanted,
    rollout: String,
    internet: Option<bool>,
    since: Instant,
    said: String,
}

#[derive(Deserialize)]
struct Rollout {
    id: String,
    status: String,
    #[serde(default)]
    description: String,
    current_configuration: Runs,
    target_configuration: Runs,
    #[serde(default)]
    steps: Vec<Value>,
    #[serde(default)]
    progress: Value,
    #[serde(default)]
    health: Value,
}

/// A container keeps the access to the internet it was started with, and
/// Cloudflare does not say which. The rollout that starts them again says it in
/// its description.
fn described(internet: bool) -> &'static str {
    match internet {
        true => "spelter, internet open",
        false => "spelter, internet closed",
    }
}

impl Rollout {
    fn under_way(&self) -> bool {
        matches!(self.status.as_str(), "pending" | "progressing")
    }

    fn internet(&self) -> Option<bool> {
        let stands = self.under_way() || self.status == "completed";
        let mut both = [true, false].into_iter();
        both.find(|internet| stands && self.description == described(*internet))
    }

    fn standing(&self) -> String {
        let number = |field: &str| self.progress[field].as_u64().unwrap_or_default();
        let words = self.words();
        let colon = if words.is_empty() { "" } else { ": " };
        format!(
            "step {} of {}, {} of {} containers replaced{colon}{words}",
            number("current_step"),
            number("total_steps"),
            number("updated_instances"),
            number("total_instances"),
        )
    }

    fn words(&self) -> String {
        let reasons = self.steps.iter().filter_map(|step| step["reason"].as_str());
        let errors = self.health["errors"].as_array().into_iter().flatten();
        let errors = errors.map(|error| match error.as_str() {
            Some(error) => error.to_owned(),
            None => error.to_string(),
        });
        let mut words: Vec<_> = reasons.map(str::to_owned).chain(errors).collect();
        words.dedup();
        words.join("; ")
    }
}

impl InstanceType {
    fn sized(runs: &Runs) -> Option<Self> {
        let all = [
            Self::Lite,
            Self::Basic,
            Self::Standard1,
            Self::Standard2,
            Self::Standard3,
            Self::Standard4,
        ];
        let size = (runs.vcpu?, runs.memory_mib?);
        all.into_iter().find(|instance| instance.size() == size)
    }

    fn size(self) -> (f64, u64) {
        match self {
            Self::Lite => (0.0625, 256),
            Self::Basic => (0.25, 1024),
            Self::Standard1 => (0.5, 4096),
            Self::Standard2 => (1.0, 6144),
            Self::Standard3 => (2.0, 8192),
            Self::Standard4 => (4.0, 12288),
        }
    }
}

#[derive(Clone, PartialEq)]
struct Wanted {
    image: String,
    instance: InstanceType,
    max_instances: u32,
    internet: bool,
}

impl Wanted {
    fn new(name: &str, image: String, props: &ApplicationProps) -> Result<Self> {
        Ok(Wanted {
            image,
            instance: props.instance.unwrap_or_default(),
            max_instances: most(name, props)?,
            internet: props.internet,
        })
    }

    fn configuration(&self) -> Value {
        json!({"image": self.image, "instance_type": self.instance})
    }
}

fn most(name: &str, props: &ApplicationProps) -> Result<u32> {
    // https://developers.cloudflare.com/workers/wrangler/configuration/#containers
    match props.max_instances.unwrap_or(20) {
        0 => Err(Error::invalid(format!(
            "the container application {name} runs at most 0 containers; give it at least 1"
        ))),
        most => Ok(most),
    }
}

/// Whether containers run `image` in the size the props want.
fn runs_it(runs: &Runs, image: &str, props: &ApplicationProps) -> bool {
    let (vcpu, memory) = props.instance.unwrap_or_default().size();
    runs.image == image
        && runs.vcpu.is_none_or(|held| held == vcpu)
        && runs.memory_mib.is_none_or(|held| held == memory)
}

/// The [steps](https://developers.cloudflare.com/containers/platform-details/rollouts/) of a rollout, in percent. Cloudflare raises the first to one
/// container.
fn paces(max_instances: u32, record: &Record) -> &'static [u32] {
    if max_instances == 1 || record.idle() {
        &[100]
    } else {
        &[10, 100]
    }
}

/// Whether containers may run that were started with another access to the
/// internet than the props want, going by what the last rollout `found` and `before`
/// this change said of it.
fn restarts(
    props: &ApplicationProps,
    found: Option<bool>,
    before: Option<&ApplicationAttrs>,
    changes: &Changes,
) -> bool {
    match found {
        Some(internet) => internet != props.internet,
        None => changes.prop("internet") || before.is_some_and(|before| before.internet.is_some()),
    }
}

fn reference(account: &str, name: &str, digest: &str) -> String {
    format!("{REGISTRY}/{account}/{name}@{digest}")
}

/// The image to run, `None` when only a build can tell. While the files a
/// build sees are the ones of the last deploy, it is the image of that deploy.
fn known(
    account: &str,
    name: &str,
    props: &ApplicationProps,
    last: Option<(&ApplicationProps, &String)>,
    changes: &Changes,
) -> Option<String> {
    match &props.image {
        ImageSource::Executable { digest, .. } => Some(reference(account, name, digest)),
        ImageSource::Reference(image) => Some(image.clone()),
        ImageSource::Directory { .. } => last
            .filter(|(last, _)| matches!(last.image, ImageSource::Directory { .. }))
            .filter(|_| !changes.prop("files") && !changes.prop("script"))
            .map(|(_, image)| image.clone()),
    }
}

/// Whether the registry still has an image of ours.
async fn held(api: &Api, account: &str, image: &str) -> Result<bool> {
    let ours = image
        .strip_prefix(REGISTRY)
        .and_then(|image| image.split_once('@'));
    let Some((repository, digest)) = ours else {
        return Ok(false);
    };
    let registry = registry(api, account, &["pull"]).await?;
    registry
        .holds(repository.trim_start_matches('/'), digest)
        .await
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static ENGINES: Vec<std::ffi::OsString>;
}

async fn engine() -> Result<Engine> {
    #[cfg(test)]
    if let Ok(engines) = ENGINES.try_with(Clone::clone) {
        return Engine::find(&engines).await;
    }
    Engine::find(&["docker".into(), "podman".into()]).await
}

/// Puts the image into the registry unless it is there or Cloudflare pulls it
/// from elsewhere, and says its name.
async fn ready(
    api: &Api,
    account: &str,
    name: &str,
    request: &Apply<'_, Application>,
    known: Option<String>,
) -> Result<String> {
    let image = match (&request.props.image, known) {
        (ImageSource::Reference(image), _) => return Ok(image.clone()),
        (ImageSource::Executable { digest, executable }, _) => {
            Arc::new(pack(name, digest, executable)?)
        }
        (ImageSource::Directory { .. }, Some(known)) if held(api, account, &known).await? => {
            return Ok(known);
        }
        (ImageSource::Directory { path }, _) => built(api, name, path, request).await?,
    };
    let registry = registry(api, account, &["push", "pull"]).await?;
    let (repository, digest) = (format!("{account}/{name}"), &image.manifest.digest);
    registry.push(&repository, &tag(digest), &image).await?;
    Ok(reference(account, name, digest))
}

/// Builds from exactly the files that were planned, once in a deploy.
async fn built(
    api: &Api,
    name: &str,
    directory: &str,
    request: &Apply<'_, Application>,
) -> Result<Arc<Image>> {
    let planned = request.secrets.files.as_ref().ok_or_else(|| {
        Error::invalid(format!(
            "{name} names {directory} without the files planned"
        ))
    })?;
    let mut built = api.built.lock().await;
    if let Some(image) = built.get(planned.expose()) {
        return Ok(image.clone());
    }
    let engine = engine().await?;
    eprintln!("Building {directory} for {name} with {}", engine.name());
    let scratch = std::path::absolute(crate::local::root())?.join("containers");
    let from = crate::container::directory(directory)?;
    let image = Arc::new(engine.build(&from, planned.expose(), &scratch).await?);
    built.insert(planned.expose().clone(), image.clone());
    Ok(image)
}

/// The image of an executable, checked against its digest.
fn pack(name: &str, digest: &str, executable: &Artifact) -> Result<Image> {
    let executable = executable.read_file()?;
    spelter_image::inspect(&executable, Architecture::Amd64)?;
    let image = Image::pack(&executable, EXECUTABLE, None, Architecture::Amd64, true)?;
    if image.manifest.digest != digest {
        return Err(Error::conflict(format!(
            "the image of {name} is not the one its executable makes. Plan again"
        )));
    }
    Ok(image)
}

fn tag(digest: &str) -> String {
    digest.replacen(':', "-", 1)
}

/// The digest a tag of ours names. Any other tag is somebody else's.
fn tagged(tag: &str) -> Option<String> {
    let digest = tag.strip_prefix("sha256-")?;
    let hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    (digest.len() == 64 && digest.bytes().all(hex)).then(|| format!("sha256:{digest}"))
}

fn old(tags: Vec<String>, kept: &[&str]) -> Vec<String> {
    let kept = |digest: &str| {
        kept.iter()
            .any(|kept| kept.ends_with(&format!("@{digest}")))
    };
    let ours = tags.iter().filter_map(|tag| tagged(tag));
    ours.filter(|digest| !kept(digest)).collect()
}

fn applications(account: &str) -> String {
    format!("/accounts/{account}/containers/applications")
}

/// Sends a request of which every refusal is told in Cloudflare's own words.
async fn send(api: &Api, request: reqwest::RequestBuilder, doing: &str) -> Result<Value> {
    api.send_or_errors(request, |errors| errors[0]["code"].is_u64())
        .await?
        .map_err(|errors| {
            let (code, said) = (&errors[0]["code"], &errors[0]["message"]);
            Error::msg(format!(
                "Cloudflare refused to {doing}: {} (code {code})",
                said.as_str().unwrap_or_default()
            ))
        })
}

async fn registry(api: &Api, account: &str, permissions: &[&str]) -> Result<Registry> {
    #[derive(Deserialize)]
    struct Credentials {
        username: String,
        password: String,
    }
    let path = format!("/accounts/{account}/containers/registries/{REGISTRY}/credentials");
    let body = json!({"expiration_minutes": 15, "permissions": permissions});
    let request = api.request(Method::POST, &path).json(&body);
    let given = send(api, request, "give access to the image registry").await?;
    let given: Credentials = serde_json::from_value(given)?;
    api.registry(REGISTRY, given.username, given.password)
}

async fn record(api: &Api, account: &str, id: &str) -> Result<Option<Record>> {
    let path = format!("{}/{id}", applications(account));
    let found = api.found(&path, &[(404, GONE)]).await?;
    Ok(found.map(serde_json::from_value).transpose()?)
}

async fn remove(api: &Api, account: &str, id: &str) -> Result<()> {
    let path = format!("{}/{id}", applications(account));
    let request = api.request(Method::DELETE, &path);
    api.send_or_refused(request, GONE).await.map(drop)
}

/// Of an application, the latest first.
async fn rollouts(api: &Api, account: &str, id: &str) -> Result<Vec<Rollout>> {
    api.get(&format!("{}/{id}/rollouts", applications(account)))
        .await
}

/// What its containers run once a rollout under way is through.
fn runs<'a>(record: &'a Record, last: Option<&'a Rollout>) -> &'a Runs {
    match last {
        Some(last) if last.under_way() => &last.target_configuration,
        _ => &record.configuration,
    }
}

async fn attrs(
    api: &Api,
    account: &str,
    namespace: Option<String>,
    record: Record,
) -> Result<ApplicationAttrs> {
    let rollouts = rollouts(api, account, &record.id).await?;
    let runs = runs(&record, rollouts.first());
    Ok(ApplicationAttrs {
        instance: InstanceType::sized(runs),
        image: runs.image.clone(),
        internet: rollouts.first().and_then(Rollout::internet),
        id: record.id,
        name: record.name,
        max_instances: record.max_instances,
        namespace_id: namespace.filter(|id| record.durable_objects["namespace_id"] == **id),
        account_id: Some(account.to_owned()),
    })
}

async fn namespace(api: &Api, account: &str, props: &ApplicationProps) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Namespace {
        id: String,
        #[serde(default)]
        script: Option<String>,
        #[serde(default)]
        class: Option<String>,
    }
    let path = format!("/accounts/{account}/workers/durable_objects/namespaces");
    let all: Vec<Namespace> = pages(api, &path, &[]).await?;
    let (script, class) = (Some(&props.script), Some(&props.class));
    Ok(all
        .into_iter()
        .find(|found| found.script.as_ref() == script && found.class.as_ref() == class)
        .map(|found| found.id))
}

/// Waits for a rollout, answering not ready whenever it stands somewhere new,
/// so the deploy says so and asks again. `false` when it goes on without the
/// deploy.
async fn through(api: &Api, path: &str, name: &str, watched: Watched) -> Result<bool> {
    let mut pause = Duration::from_millis(250);
    loop {
        let at = format!("{path}/rollouts/{}", watched.rollout);
        let rollout: Rollout = api.get(&at).await?;
        if rollout.status == "completed" {
            api.watch(path, None);
            return Ok(true);
        }
        if !rollout.under_way() {
            let words = rollout.words();
            let colon = if words.is_empty() { "" } else { ": " };
            return Err(Error::msg(format!(
                "the rollout of the container application {name} was {}{colon}{words}",
                rollout.status
            )));
        }
        let said = rollout.standing();
        if watched.since.elapsed() >= PATIENCE {
            api.watch(path, None);
            eprintln!(
                "The rollout of the container application {name} goes on without this deploy: {said}. A container not replaced yet runs as before, with the image and the internet access it was started with"
            );
            return Ok(false);
        }
        if said != watched.said {
            let error = Error::not_ready(format!("the rollout is at {said}"));
            api.watch(path, Some(Watched { said, ..watched }));
            return Err(error);
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_secs(5));
    }
}

/// The image containers ran before `image`. A rollout that changed only the
/// size ran the same.
fn before<'a>(rollouts: &'a [Rollout], image: &str) -> Option<&'a str> {
    let ran = rollouts.iter();
    let mut ran = ran.map(|rollout| &*rollout.current_configuration.image);
    ran.find(|ran| *ran != image)
}

/// Deletes every image of ours but the one in use and the one before it,
/// unless a rollout is under way.
async fn clean(api: &Api, account: &str, id: &str, name: &str) -> Result<()> {
    let Some(record) = record(api, account, id).await? else {
        return Ok(());
    };
    let rollouts = rollouts(api, account, id).await?;
    let running = &*record.configuration.image;
    let completed = rollouts.iter().any(|one| one.status == "completed");
    if !completed || rollouts.iter().any(Rollout::under_way) {
        return Ok(());
    }
    let Some(before) = before(&rollouts, running) else {
        return Ok(());
    };
    let kept = [running, before];
    let registry = registry(api, account, &["push", "pull"]).await?;
    let repository = format!("{account}/{name}");
    for digest in old(registry.tags(&repository).await?, &kept) {
        forget(&registry, &repository, &digest).await?;
    }
    Ok(())
}

async fn forget(registry: &Registry, repository: &str, digest: &str) -> Result<()> {
    registry.delete(repository, digest).await?;
    registry.delete(repository, &tag(digest)).await
}

impl Remote for Application {
    const KIND: &'static str = "container-applications";
    const DRIFTS: bool = true;

    fn name(identity: Identity<'_>, _: &ApplicationProps) -> String {
        generated(identity, 63)
    }

    fn generated(_: &ApplicationProps) -> bool {
        true
    }

    fn same(found: &ApplicationAttrs, recorded: &ApplicationAttrs) -> bool {
        found.id == recorded.id
    }

    fn found_name(attrs: &ApplicationAttrs) -> &str {
        &attrs.name
    }

    fn object_id(attrs: &ApplicationAttrs) -> String {
        attrs.id.clone()
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        props: &ApplicationProps,
        hint: Option<&ApplicationAttrs>,
    ) -> Result<Option<ApplicationAttrs>> {
        let mut all: Vec<Record> = api.get(&applications(account)).await?;
        let by_id = hint.and_then(|hint| all.iter().position(|one| one.id == hint.id));
        let found = by_id.or_else(|| all.iter().position(|one| one.name == name));
        match found {
            Some(found) => {
                let namespace = namespace(api, account, props).await?;
                let found = attrs(api, account, namespace, all.swap_remove(found));
                Ok(Some(found.await?))
            }
            None => Ok(None),
        }
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
    ) -> Result<ApplicationAttrs> {
        let props = request.props;
        let namespace = namespace(api, account, props).await?.ok_or_else(|| {
            Error::not_found(format!(
                "the Worker {} has no Durable Object class {} on Cloudflare. Plan again",
                props.script, props.class
            ))
        })?;
        let last = request.prior.map(|prior| (prior.props, &prior.attrs.image));
        let known = known(account, name, props, last, request.changes);
        let image = ready(api, account, name, request, known).await?;
        let wanted = Wanted::new(name, image, props)?;
        let body = json!({
            "name": name,
            "scheduling_policy": "default",
            "instances": 0,
            "max_instances": wanted.max_instances,
            "configuration": wanted.configuration(),
            "durable_objects": {"namespace_id": namespace},
        });
        let create = api
            .request(Method::POST, &applications(account))
            .json(&body);
        let made = api.send_or_errors(create, |errors| errors[0]["code"].is_u64());
        let made = made.await?.map_err(|errors| {
            let said = errors[0]["message"].as_str().unwrap_or_default();
            let details: Value = serde_json::from_str(said).unwrap_or_default();
            let (class, script) = (&props.class, &props.script);
            match (errors[0]["code"].as_u64(), details["details"]["name"].as_str()) {
                (Some(ALREADY_HAS_ONE), Some(other)) => Error::conflict(format!(
                    "the class {class} of the Worker {script} already has the container application {other}, which this stack did not create, and a class has one. Delete {other} first"
                )),
                (code, _) => Error::msg(format!(
                    "Cloudflare refused a container application for the class {class} of the Worker {script}: {said} (code {})",
                    code.unwrap_or_default()
                )),
            }
        })?;
        attrs(api, account, Some(namespace), serde_json::from_value(made)?).await
    }

    async fn update(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
        found: ApplicationAttrs,
    ) -> Result<ApplicationAttrs> {
        if found.namespace_id.is_none() {
            if namespace(api, account, request.props).await?.is_some() {
                remove(api, account, &found.id).await?;
            }
            return Self::create(api, account, name, request).await;
        }
        let path = format!("{}/{}", applications(account), found.id);
        let record = record(api, account, &found.id).await?.ok_or_else(|| {
            Error::not_found(format!("{name} no longer exists. Plan again to create it"))
        })?;
        let rollout = rollouts(api, account, &found.id).await?.into_iter().next();
        let prior = request.prior.map(|prior| prior.attrs);
        let restarts = restarts(request.props, found.internet, prior, request.changes);
        let runs = runs(&record, rollout.as_ref());
        let same = |image: &str| runs_it(runs, image, request.props) && !restarts;
        let last = request.prior.map(|prior| (prior.props, &prior.attrs.image));
        let known = known(account, name, request.props, last, request.changes);
        let image = match known {
            Some(known) if same(&known) => known,
            known => ready(api, account, name, request, known).await?,
        };
        let wanted = Wanted::new(name, image, request.props)?;
        if record.max_instances != Some(wanted.max_instances) {
            let most = json!({"max_instances": wanted.max_instances});
            let request = api.request(Method::PATCH, &path).json(&most);
            send(api, request, &format!("change {name}")).await?;
        }
        let same = same(&wanted.image);
        let watched = |rollout: String, internet: Option<bool>| Watched {
            wanted: wanted.clone(),
            rollout,
            internet,
            since: Instant::now(),
            said: String::new(),
        };
        let own = api.watched(&path);
        let rollout = if let Some(own) = own.filter(|own| own.wanted == wanted) {
            Some(own)
        } else if same {
            rollout
                .filter(Rollout::under_way)
                .map(|rollout| watched(rollout.id, found.internet))
        } else {
            let steps: Vec<_> = paces(wanted.max_instances, &record)
                .iter()
                .map(|percentage| json!({"step_size": {"percentage": percentage}, "description": format!("{percentage}%")}))
                .collect();
            let body = json!({
                "description": described(wanted.internet),
                "strategy": "rolling",
                "kind": "full_auto",
                "steps": steps,
                "target_configuration": wanted.configuration(),
            });
            let start = api
                .request(Method::POST, &format!("{path}/rollouts"))
                .json(&body);
            let started = send(api, start, &format!("roll out {name}")).await?;
            let started: Rollout = serde_json::from_value(started)?;
            Some(watched(started.id, Some(wanted.internet)))
        };
        let internet = (rollout.as_ref()).map_or(found.internet, |rollout| rollout.internet);
        let settled = match rollout {
            Some(rollout) => {
                let through = through(api, &path, name, rollout).await;
                if (through.as_ref()).is_err_and(|error| error.kind() != ErrorKind::NotReady) {
                    api.watch(&path, None);
                }
                through?
            }
            None => true,
        };
        if settled && let Err(error) = clean(api, account, &found.id, name).await {
            eprintln!("Kept every old image of the container application {name}: {error}");
        }
        Ok(ApplicationAttrs {
            image: wanted.image,
            instance: Some(wanted.instance),
            max_instances: Some(wanted.max_instances),
            internet,
            ..found
        })
    }

    async fn delete(api: &Api, account: &str, found: &ApplicationAttrs) -> Result<()> {
        remove(api, account, &found.id).await?;
        Self::gone(api, account, &found.name).await
    }

    async fn gone(api: &Api, account: &str, name: &str) -> Result<()> {
        let registry = registry(api, account, &["push", "pull"]).await?;
        let repository = format!("{account}/{name}");
        for digest in old(registry.tags(&repository).await?, &[]) {
            forget(&registry, &repository, &digest).await?;
        }
        Ok(())
    }

    async fn drifted(
        api: &Api,
        account: &str,
        request: &Planning<'_, Self>,
        name: &str,
    ) -> Result<Vec<String>> {
        let mut notes = Vec::new();
        let Some(props) = request.props else {
            return Ok(notes);
        };
        if let ImageSource::Executable { digest, executable } = &props.image {
            pack(name, digest, executable)?;
        }
        let most = most(name, props)?;
        let last = request.prior.map(|prior| (prior.props, &prior.attrs.image));
        let known = known(account, name, props, last, request.changes);
        if props.internet && request.prior.is_none_or(|prior| !prior.props.internet) {
            notes.push("its containers may reach the internet".to_owned());
        }
        let record = match request.prior {
            Some(prior) => record(api, account, &prior.attrs.id).await?,
            None => None,
        };
        let mut again = record.is_none() || request.changes.prop("script");
        if let (Some(prior), Some(record), false) = (request.prior, &record, again) {
            let namespace = namespace(api, account, prior.props).await?;
            again = namespace.is_none_or(|id| record.durable_objects["namespace_id"] != id);
            if again {
                notes.push("is made again for its class, which is new or gone".to_owned());
            }
        }
        let rollouts = match &record {
            Some(record) => rollouts(api, account, &record.id).await?,
            None => Vec::new(),
        };
        let runs = record.as_ref().map(|record| runs(record, rollouts.first()));
        let found = rollouts.first().and_then(Rollout::internet);
        let prior = request.prior.map(|prior| prior.attrs);
        let restarts = restarts(props, found, prior, request.changes);
        let same =
            |image: &String| runs.is_some_and(|runs| runs_it(runs, image, props)) && !restarts;
        let used = known.as_ref().filter(|image| again || !same(image));
        let gone = match (&props.image, used) {
            (ImageSource::Directory { .. }, Some(image)) => !held(api, account, image).await?,
            _ => false,
        };
        let known = known.filter(|_| !gone);
        if let (None, ImageSource::Directory { path }) = (&known, &props.image) {
            let engine = engine().await?.name();
            notes.push(format!("the deploy builds {path} with {engine}"));
        }
        let Some(record) = record
            .as_ref()
            .filter(|_| !again && !known.as_ref().is_some_and(same))
        else {
            return Ok(notes);
        };
        let unless = match known {
            Some(_) => "",
            None => ", unless the build gives the same image",
        };
        let rolls = match (record.idle(), paces(most, record).len()) {
            (true, _) => "rolls out in one step, since no container runs",
            (_, 1) => {
                "rolls out to its running container: it stops, then starts again with an empty disk"
            }
            _ => {
                "rolls out to its running containers, a part of them first: each stops, then starts again with an empty disk"
            }
        };
        notes.push(format!("{rolls}{unless}"));
        let old = async {
            let running = &*record.configuration.image;
            let kept = match known.as_deref() {
                Some(image) if image == running => before(&rollouts, running),
                _ => Some(running),
            };
            let Some(kept) = kept else {
                return Ok(0);
            };
            let registry = registry(api, account, &["pull"]).await?;
            let tags = registry.tags(&format!("{account}/{name}")).await?;
            Ok::<_, Error>(old(tags, &[kept, known.as_deref().unwrap_or(kept)]).len())
        };
        match old.await {
            Ok(0) => {}
            Ok(1) => notes.push("deletes 1 old image once the rollout is through".to_owned()),
            Ok(old) => notes.push(format!(
                "deletes {old} old images once the rollout is through"
            )),
            Err(error) => notes.push(format!("cannot tell which old images it deletes: {error}")),
        }
        Ok(notes)
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let forecast = forecast
            .know(|a| &a.name, &name.to_owned())
            .know(|a| &a.account_id, &Some(account.to_owned()));
        let last = request.prior.map(|prior| (prior.props, &prior.attrs.image));
        let unknown = request.changes.unknown("image");
        let image = (request.props.filter(|_| !unknown))
            .and_then(|props| known(account, name, props, last, request.changes));
        match image {
            Some(image) => forecast.know(|a| &a.image, &image),
            None => forecast,
        }
    }
}
