use std::time::{Duration, Instant};

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{Apply, Changes, Error, ErrorKind, Forecast, Identity, Planning, Result};
use spelter_image::{Architecture, Image, Registry};

use super::api::Api;
use super::resources::{Remote, generated, pages};
use crate::container::{Application, ApplicationAttrs, ApplicationProps, EXECUTABLE, InstanceType};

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
    fn new(account: &str, name: &str, props: &ApplicationProps) -> Self {
        Wanted {
            image: match props.executable {
                Some(_) => format!("{REGISTRY}/{account}/{name}@{}", props.image),
                None => props.image.clone(),
            },
            instance: props.instance.unwrap_or_default(),
            // https://developers.cloudflare.com/workers/wrangler/configuration/#containers
            max_instances: props.max_instances.unwrap_or(20),
            internet: props.internet,
        }
    }

    fn is(&self, runs: &Runs) -> bool {
        let (vcpu, memory) = self.instance.size();
        runs.image == self.image
            && runs.vcpu.is_none_or(|held| held == vcpu)
            && runs.memory_mib.is_none_or(|held| held == memory)
    }

    fn configuration(&self) -> Value {
        json!({"image": self.image, "instance_type": self.instance})
    }
}

/// The [steps](https://developers.cloudflare.com/containers/platform-details/rollouts/) of a rollout, in percent. Cloudflare raises the first to one
/// container.
fn paces(wanted: &Wanted, record: &Record) -> &'static [u32] {
    if wanted.max_instances == 1 || record.idle() {
        &[100]
    } else {
        &[10, 100]
    }
}

/// Whether containers may run that were started with another access to the
/// internet than `wanted`, going by what the last rollout `found` and `before`
/// this change said of it.
fn restarts(
    wanted: &Wanted,
    found: Option<bool>,
    before: Option<&ApplicationAttrs>,
    changes: &Changes,
) -> bool {
    match found {
        Some(internet) => internet != wanted.internet,
        None => changes.prop("internet") || before.is_some_and(|before| before.internet.is_some()),
    }
}

/// The image to push, unless Cloudflare pulls it from elsewhere.
fn pack(name: &str, props: &ApplicationProps) -> Result<Option<Image>> {
    if props.max_instances == Some(0) {
        return Err(Error::invalid(format!(
            "the container application {name} runs at most 0 containers; give it at least 1"
        )));
    }
    let Some(executable) = &props.executable else {
        return Ok(None);
    };
    let executable = executable.read_file()?;
    spelter_image::inspect(&executable, Architecture::Amd64)?;
    let image = Image::pack(&executable, EXECUTABLE, None, Architecture::Amd64, true)?;
    if image.manifest.digest != props.image {
        return Err(Error::conflict(format!(
            "the image of {name} is not the one its executable makes. Plan again"
        )));
    }
    Ok(Some(image))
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

async fn push(api: &Api, account: &str, name: &str, image: Option<Image>) -> Result<()> {
    let Some(image) = image else {
        return Ok(());
    };
    let registry = registry(api, account, &["push", "pull"]).await?;
    let (repository, tag) = (format!("{account}/{name}"), tag(&image.manifest.digest));
    registry.push(&repository, &tag, &image).await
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
        let image = pack(name, props)?;
        let namespace = namespace(api, account, props).await?.ok_or_else(|| {
            Error::not_found(format!(
                "the Worker {} has no Durable Object class {} on Cloudflare. Plan again",
                props.script, props.class
            ))
        })?;
        push(api, account, name, image).await?;
        let wanted = Wanted::new(account, name, props);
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
        let wanted = Wanted::new(account, name, request.props);
        let path = format!("{}/{}", applications(account), found.id);
        let record = record(api, account, &found.id).await?.ok_or_else(|| {
            Error::not_found(format!("{name} no longer exists. Plan again to create it"))
        })?;
        if record.max_instances != Some(wanted.max_instances) {
            let most = json!({"max_instances": wanted.max_instances});
            let request = api.request(Method::PATCH, &path).json(&most);
            send(api, request, &format!("change {name}")).await?;
        }
        let last = rollouts(api, account, &found.id).await?.into_iter().next();
        let before = request.prior.map(|prior| prior.attrs);
        let restarts = restarts(&wanted, found.internet, before, request.changes);
        let same = wanted.is(runs(&record, last.as_ref())) && !restarts;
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
            last.filter(Rollout::under_way)
                .map(|rollout| watched(rollout.id, found.internet))
        } else {
            push(api, account, name, pack(name, request.props)?).await?;
            let steps: Vec<_> = paces(&wanted, &record)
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
        pack(name, props)?;
        if props.internet && request.prior.is_none_or(|prior| !prior.props.internet) {
            notes.push("its containers may reach the internet".to_owned());
        }
        let Some(prior) = request.prior else {
            return Ok(notes);
        };
        let Some(record) = record(api, account, &prior.attrs.id).await? else {
            return Ok(notes);
        };
        let namespace = namespace(api, account, prior.props).await?;
        if namespace.is_none_or(|id| record.durable_objects["namespace_id"] != id) {
            notes.push("is made again for its class, which is new or gone".to_owned());
            return Ok(notes);
        }
        let wanted = Wanted::new(account, name, props);
        let rollouts = rollouts(api, account, &record.id).await?;
        let last = rollouts.first();
        let found = last.and_then(Rollout::internet);
        let restarts = restarts(&wanted, found, Some(prior.attrs), request.changes);
        let same = wanted.is(runs(&record, last)) && !restarts;
        if same || request.changes.prop("script") {
            return Ok(notes);
        }
        notes.push(match (record.idle(), paces(&wanted, &record).len()) {
            (true, _) => "rolls out in one step, since no container runs".to_owned(),
            (_, 1) => "rolls out to its running container: it stops, then starts again with an empty disk".to_owned(),
            _ => "rolls out to its running containers, a part of them first: each stops, then starts again with an empty disk".to_owned(),
        });
        let old = async {
            let running = &*record.configuration.image;
            let kept = match running == wanted.image {
                true => before(&rollouts, running),
                false => Some(running),
            };
            let Some(kept) = kept else {
                return Ok(0);
            };
            let registry = registry(api, account, &["pull"]).await?;
            let tags = registry.tags(&format!("{account}/{name}")).await?;
            Ok::<_, Error>(old(tags, &[&wanted.image, kept]).len())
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
        match (request.props, request.changes.unknown("image")) {
            (Some(props), false) => {
                forecast.know(|a| &a.image, &Wanted::new(account, name, props).image)
            }
            _ => forecast,
        }
    }
}
