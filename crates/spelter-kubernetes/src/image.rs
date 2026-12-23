use std::path::PathBuf;
#[cfg(not(spelter_function))]
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(not(spelter_function))]
use std::{io::Write, process::Stdio};

#[cfg(not(spelter_function))]
use serde_json::Value;
#[cfg(not(spelter_function))]
use spelter::{
    Apply, Delete, Forecast, Found, Identity, Observe, Phase, Planning, Provider, RemovalPolicy,
    ResourceExt, ResultExt,
};
use spelter::{Artifact, Error, Handle, Output, Result, Scope, bail};
#[cfg(not(spelter_function))]
use spelter_image::{Architecture, Binary, Image, Runs};
#[cfg(not(spelter_function))]
use tokio::process::Command;

use crate::Kubernetes;
#[cfg(not(spelter_function))]
use crate::sha;

#[cfg(not(spelter_function))]
struct Archive {
    bytes: Vec<u8>,
    digest: String,
}

#[cfg(not(spelter_function))]
#[derive(PartialEq, Eq)]
struct ArchiveKey {
    executable_digest: String,
    certificates: Option<String>,
    repository: String,
    architecture: String,
    kind: bool,
}

#[cfg(not(spelter_function))]
type CachedArchive = Option<(ArchiveKey, Arc<Archive>)>;

#[cfg(not(spelter_function))]
fn archive_cache() -> &'static Mutex<CachedArchive> {
    static CACHE: OnceLock<Mutex<CachedArchive>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

#[cfg(not(spelter_function))]
fn pack(
    binary: &[u8],
    certificates: Option<&str>,
    repository: &str,
    architecture: Architecture,
    kind: bool,
) -> Result<Archive> {
    let image = Image::pack(
        binary,
        (Runs::Entrypoint, EXECUTABLE),
        certificates,
        architecture,
        !kind,
    )?;
    let digest = image.digest().to_owned();
    let mut names = vec![format!("{repository}@sha256:{digest}")];
    if kind {
        // Containerd sorts a tagged name ahead of a digest-only reference.
        // CRI opens the first reference when creating a container.
        // https://github.com/containerd/containerd/blob/v2.2.0/internal/cri/store/image/image.go#L250-L260
        // https://github.com/distribution/reference/blob/v0.6.0/sort.go#L23-L33
        // https://github.com/containerd/containerd/blob/v2.2.0/internal/cri/server/helpers.go#L166-L173
        names.push(format!("{repository}:sha256-{digest}"));
    }
    Ok(Archive {
        bytes: image.archive(&names)?,
        digest,
    })
}

pub(crate) const EXECUTABLE: &str = "/app";

/// How this program is built into its workloads' image: compiled for Linux
/// musl, packaged as the executable alone, and delivered through kind or an OCI
/// registry. Every handler uses one by default; give a workload another with
/// `.build(...)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RustImage {
    binary: Option<String>,
    package: Option<String>,
    repository: Option<String>,
    release: bool,
    architecture: Option<String>,
    features: Vec<String>,
    defaults: bool,
    linker: Option<String>,
    c_compiler: Option<String>,
    ca_certificates: Option<PathBuf>,
}

#[cfg(not(spelter_function))]
#[derive(PartialEq, Eq)]
struct ImageBuild {
    image: RustImage,
    repository: String,
    local: bool,
    dev: bool,
}

#[cfg(not(spelter_function))]
impl spelter::Computation for ImageBuild {
    type Output = Built;

    async fn run(&self) -> Result<Built> {
        let architecture = choose_architecture(
            self.image.architecture.as_deref(),
            &[],
            std::env::consts::ARCH,
        )?;
        self.image
            .compile(architecture, &self.repository, self.local, self.dev)
            .await
    }
}

#[cfg(not(spelter_function))]
fn runs_on(reference: &str, built: &str, chosen: bool, nodes: &[String]) -> Result<()> {
    let needed = choose_architecture(chosen.then_some(built), nodes, built)?.name();
    if needed != built || !(nodes.is_empty() || nodes.iter().any(|n| n == built)) {
        bail!(
            "{reference} is built for {built}, but the cluster's nodes run {}. Build for them with RustImage::architecture({needed:?})",
            nodes.join(", "),
        );
    }
    Ok(())
}

#[cfg(not(spelter_function))]
fn supported(architecture: &str) -> Result<Architecture> {
    Architecture::named(architecture).ok_or_else(|| {
        Error::invalid(format!(
            "unsupported Kubernetes container architecture {architecture}"
        ))
    })
}

#[cfg(not(spelter_function))]
fn choose_architecture(
    requested: Option<&str>,
    nodes: &[String],
    host: &str,
) -> Result<Architecture> {
    if let Some(requested) = requested {
        return supported(requested);
    }
    let mut kinds = nodes.iter().map(String::as_str).collect::<Vec<_>>();
    kinds.sort_unstable();
    kinds.dedup();
    match kinds.as_slice() {
        [] => supported(host),
        [only] => supported(only).map_err(|_| {
            Error::invalid(format!(
                "the cluster's nodes run {only}, which RustImage cannot build for"
            ))
        }),
        several => bail!(
            "the cluster's nodes run {}. Choose one with RustImage::architecture and schedule the pods on matching nodes",
            several.join(" and ")
        ),
    }
}

#[derive(Clone)]
pub(crate) struct Container {
    reference: String,
    build: Option<(Output<Built>, Output<String>)>,
}

impl From<String> for Container {
    fn from(reference: String) -> Self {
        Container {
            reference,
            build: None,
        }
    }
}

impl Container {
    pub(crate) fn reference(&self) -> &str {
        &self.reference
    }

    pub(crate) fn delivered(&self) -> Option<Output<String>> {
        self.build.as_ref().map(|(_, delivered)| delivered.clone())
    }

    pub(crate) fn pin(
        self,
        name: String,
        manifest: crate::Manifest,
    ) -> Result<spelter::Input<crate::Manifest>> {
        use serde_json::json;
        let Some((built, _)) = self.build else {
            return Ok(manifest.into());
        };
        let built = built.map(|built| built.reference);
        let cron = manifest.kind() == "CronJob";
        let job = (manifest.kind() == "Job").then(|| {
            let template = manifest.as_json()["spec"]["template"].clone();
            built.try_map(move |reference| {
                let mut template = template.clone();
                template["spec"]["containers"][0]["image"] = json!(reference);
                crate::workload::job_name(&name, &template)
            })
        });
        let mut path = vec!["spec"];
        if cron {
            path.extend(["jobTemplate", "spec"]);
        }
        path.extend(["template", "spec", "containers", "0", "image"]);
        let input = spelter::Input::from(manifest).with_output(&path, &built)?;
        match job {
            Some(job) => input.with_output(&["metadata", "name"], &job),
            None => Ok(input),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Built {
    pub reference: String,
    executable: Artifact,
    architecture: String,
    certificates: Option<String>,
}

impl RustImage {
    /// The running binary, in the package that has it.
    pub fn new() -> Self {
        Self::default()
    }

    /// Another binary of this workspace. Its `main` must declare the same
    /// workloads under the same IDs.
    pub fn binary(mut self, name: impl Into<String>) -> Self {
        self.binary = Some(name.into());
        self
    }

    pub fn package(mut self, name: impl Into<String>) -> Self {
        self.package = Some(name.into());
        self
    }
    pub fn repository(mut self, repo: impl Into<String>) -> Self {
        self.repository = Some(repo.into());
        self
    }
    pub fn release(mut self) -> Self {
        self.release = true;
        self
    }
    /// `amd64` or `arm64`. Defaults to the planning machine. Planning refuses
    /// an architecture the cluster's nodes do not run and names the one to
    /// choose. Mixed clusters need a choice.
    pub fn architecture(mut self, arch: impl Into<String>) -> Self {
        self.architecture = Some(arch.into());
        self
    }
    /// Select a linker for the Linux target. By default, Spelter uses Rust's
    /// [bundled `rust-lld`](https://doc.rust-lang.org/rustc/codegen-options/index.html#linker-features) for pure Rust musl builds unless
    /// [`CARGO_TARGET_<TRIPLE>_LINKER`](https://doc.rust-lang.org/cargo/reference/config.html#targettuplelinker) selects a linker.
    pub fn linker(mut self, linker: impl Into<String>) -> Self {
        self.linker = Some(linker.into());
        self
    }
    /// Trust these PEM certificates as system roots beside Mozilla's, for
    /// example a private CA in the cluster.
    pub fn ca_certificates(mut self, path: impl Into<PathBuf>) -> Self {
        self.ca_certificates = Some(path.into());
        self
    }
    /// Select a C compiler for dependencies such as [ring](https://docs.rs/crate/ring/0.17.14/source/build.rs#56) that compile C
    /// for the Linux target. For example, `"x86_64-linux-musl-gcc"`.
    pub fn c_compiler(mut self, compiler: impl Into<String>) -> Self {
        self.c_compiler = Some(compiler.into());
        self
    }
    pub fn no_default_features(mut self) -> Self {
        self.defaults = false;
        self
    }
    pub fn feature(mut self, name: impl Into<String>) -> Self {
        self.features.push(name.into());
        self
    }

    /// Declare only this image's build and delivery, for a registry other
    /// workloads pull from. A workload declares its own.
    #[track_caller]
    pub fn deliver(self, cx: &Scope) -> Result<Handle<Delivery>> {
        let id = self.id()?;
        self.declare(cx)?;
        Ok(cx.reference::<Delivery>(&id))
    }

    fn named(mut self) -> Result<Self> {
        if self.binary.is_none() {
            let running = std::env::current_exe().ok();
            let stem = running.as_ref().and_then(|path| path.file_stem());
            let stem = stem.map(|stem| {
                let text = stem.to_string_lossy();
                text.strip_suffix(" (deleted)").unwrap_or(&text).to_owned()
            });
            self.binary =
                Some(stem.ok_or_else(|| {
                    Error::msg("could not determine the name of the running binary")
                })?);
        }
        Ok(self)
    }

    fn id(&self) -> Result<String> {
        let image = self.clone().named()?;
        Ok(format!("{}-image", image.binary.unwrap_or_default()))
    }

    #[cfg(spelter_function)]
    pub(crate) fn declare(self, cx: &Scope) -> Result<Container> {
        let _ = cx;
        Ok(Container::from(String::new()))
    }

    #[cfg(not(spelter_function))]
    #[track_caller]
    pub(crate) fn declare(self, cx: &Scope) -> Result<Container> {
        let this = self.named()?;
        let binary = this.binary.clone().unwrap_or_default();
        if let Some(requested) = &this.architecture {
            choose_architecture(Some(requested), &[], std::env::consts::ARCH)?;
        }
        let chosen = this.architecture.is_some();
        let extra = this.ca_certificates.is_some();
        let dev = matches!(cx.phase(), Phase::Dev);
        let registry = if dev {
            None
        } else {
            this.repository
                .clone()
                .or_else(|| std::env::var("SPELTER_KUBE_REPOSITORY").ok())
        };
        let local = registry.is_none();
        let repo = registry
            .unwrap_or_else(|| format!("localhost/spelter/{}", binary.to_ascii_lowercase()));
        validate_repo(&repo)?;
        let id = format!("{binary}-image");
        let built = Output::shared(ImageBuild {
            image: this,
            repository: repo.clone(),
            local,
            dev,
        });
        let digest = built.map(|image| image.reference);
        let mut delivery = Delivery::new(
            id,
            &digest,
            built.map(|image| image.executable),
            built.map(|image| image.architecture),
        );
        if extra {
            delivery =
                delivery.certificates(built.map(|image| image.certificates.unwrap_or_default()));
        }
        if chosen {
            delivery = delivery.chosen(true);
        }
        let delivered = cx.add(
            delivery
                .kind(local)
                .retain()
                .protect_if(cx.removal_policy() == RemovalPolicy::Protect),
        );
        Ok(Container {
            reference: repo,
            build: Some((built, delivered.reference.clone())),
        })
    }

    #[cfg(not(spelter_function))]
    fn prebuilt_dev_binary(&self, dev: bool) -> Option<PathBuf> {
        if !dev
            || self.release
            || self.defaults
            || !self.features.is_empty()
            || self.linker.is_some()
            || self.c_compiler.is_some()
            || self.architecture.is_some()
        {
            return None;
        }
        let expected = self.binary.as_deref()?;
        let path = PathBuf::from(std::env::var_os("SPELTER_PREBUILT_KUBE_BIN")?);
        if path.is_file() && path.file_stem().and_then(|s| s.to_str()) == Some(expected) {
            Some(path)
        } else {
            None
        }
    }

    #[cfg(not(spelter_function))]
    fn compiled(&self, architecture: Architecture) -> Binary<'_> {
        Binary {
            package: self.package.as_deref(),
            release: self.release,
            default_features: self.defaults,
            features: &self.features,
            linker: self.linker.as_deref(),
            c_compiler: self.c_compiler.as_deref(),
            ..plain(self.binary.as_deref().unwrap_or_default(), architecture)
        }
    }

    #[cfg(not(spelter_function))]
    async fn compile(
        &self,
        architecture: Architecture,
        repo: &str,
        local: bool,
        dev: bool,
    ) -> Result<Built> {
        let path = if let Some(prebuilt) = self.prebuilt_dev_binary(dev) {
            prebuilt
        } else {
            let settings = "RustImage::c_compiler and RustImage::linker";
            self.compiled(architecture).build(settings).await?
        };
        let bytes = tokio::fs::read(path).await?;
        spelter_image::inspect(&bytes, architecture)?;
        let content = sha(&bytes);
        let location = std::env::var_os("SPELTER_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".spelter"))
            .join("images");
        std::fs::create_dir_all(&location)?;
        let certificates = match &self.ca_certificates {
            Some(path) => {
                let pem = std::fs::read_to_string(path)
                    .with_context(|| format!("reading CA certificates from {}", path.display()))?;
                if !pem.contains("-----BEGIN CERTIFICATE-----") {
                    bail!("{} contains no PEM certificate", path.display());
                }
                Some(pem)
            }
            None => None,
        };
        let archive = Arc::new(pack(
            &bytes,
            certificates.as_deref(),
            repo,
            architecture,
            local,
        )?);
        let path = location.join(&content);
        if !path.is_file() || sha(&std::fs::read(&path)?) != content {
            let mut file = tempfile::NamedTempFile::new_in(&location)?;
            file.write_all(&bytes)?;
            file.persist(&path)?;
        }
        let artifact = Artifact::from_path(&path)?;
        let reference = format!("{repo}@sha256:{}", archive.digest);
        *archive_cache().lock().unwrap() = Some((
            ArchiveKey {
                executable_digest: artifact.digest.clone(),
                certificates: certificates.clone(),
                repository: repo.to_owned(),
                architecture: architecture.name().to_owned(),
                kind: local,
            },
            archive,
        ));
        Ok(Built {
            reference,
            executable: artifact,
            architecture: architecture.name().to_owned(),
            certificates,
        })
    }
}

#[cfg(not(spelter_function))]
fn plain(name: &str, architecture: Architecture) -> Binary<'_> {
    Binary {
        name,
        package: None,
        architecture,
        release: false,
        default_features: false,
        features: &[],
        linker: None,
        c_compiler: None,
        directory: "spelter/kubernetes",
    }
}

#[cfg(not(spelter_function))]
pub(crate) async fn prebuild_dev_binary(
    workspace: &spelter::CargoWorkspace,
    binary: &str,
) -> Option<PathBuf> {
    let architecture = Architecture::named(std::env::consts::ARCH)?;
    let mut cargo = plain(binary, architecture).command(workspace).ok()?;
    if let Ok(jobs) = std::env::var("CARGO_BUILD_JOBS")
        && let Ok(n) = jobs.parse::<usize>()
    {
        cargo.env("CARGO_BUILD_JOBS", (n / 2).max(2).to_string());
    }
    cargo
        .args(["--quiet", "--message-format=json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let output = cargo.output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    spelter_image::executable(&output.stdout, binary)
}

fn validate_repo(repo: &str) -> Result<()> {
    if !repo.contains('/')
        || repo.starts_with(['-', '/'])
        || repo.ends_with('/')
        || repo.contains("..")
        || repo.rsplit('/').next().unwrap().contains(':')
        || !repo
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_/.:".contains(&b))
    {
        bail!("use an untagged OCI repository such as registry.example.org/team/api");
    }
    Ok(())
}

#[spelter::resource("Kubernetes.Image", attrs = DeliveryAttrs, provider = Kubernetes)]
pub struct Delivery {
    #[prop(required, immutable)]
    pub reference: String,
    #[prop(required)]
    pub executable: Artifact,
    #[prop(required)]
    pub architecture: String,
    pub kind: bool,
    /// Added to the image's system roots.
    pub certificates: Option<String>,
    /// Chosen rather than taken from the build host.
    pub chosen: Option<bool>,
}

#[spelter::attrs]
pub struct DeliveryAttrs {
    pub reference: String,
}

#[cfg(not(spelter_function))]
fn coordinates(reference: &str) -> Result<(&str, &str)> {
    let (repo, digest) = reference
        .split_once("@sha256:")
        .ok_or_else(|| Error::invalid("unpinned image"))?;
    validate_repo(repo)?;
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid image digest");
    }
    Ok((repo, digest))
}

#[cfg(not(spelter_function))]
impl DeliveryProps {
    fn archive(&self) -> Result<Arc<Archive>> {
        let (repo, digest) = coordinates(&self.reference)?;
        let key = ArchiveKey {
            executable_digest: self.executable.digest.clone(),
            certificates: self.certificates.clone(),
            repository: repo.to_owned(),
            architecture: self.architecture.clone(),
            kind: self.kind,
        };
        let cached = archive_cache()
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, archive)| Arc::clone(archive));
        if let Some(archive) = cached {
            if !self.executable.path.is_file() {
                return Err(Error::invalid(format!(
                    "expected an artifact file at {}",
                    self.executable.path.display()
                )));
            }
            if !self.executable.is_current()? {
                return Err(Error::conflict(format!(
                    "artifact changed since it was pinned at {}",
                    self.executable.path.display()
                )));
            }
            if archive.digest != digest {
                return Err(Error::conflict(
                    "the OCI digest does not match the reviewed Rust executable and platform",
                ));
            }
            return Ok(archive);
        }
        let bytes = self.executable.read_file()?;
        let architecture = supported(&self.architecture)?;
        spelter_image::inspect(&bytes, architecture)?;
        let archive = Arc::new(pack(
            &bytes,
            self.certificates.as_deref(),
            repo,
            architecture,
            self.kind,
        )?);
        if archive.digest != digest {
            return Err(Error::conflict(
                "the OCI digest does not match the reviewed Rust executable and platform",
            ));
        }
        *archive_cache().lock().unwrap() = Some((key, Arc::clone(&archive)));
        Ok(archive)
    }

    fn validate(&self, isolated: bool) -> Result<()> {
        let (repo, _) = coordinates(&self.reference)?;
        if isolated && !self.kind {
            bail!("a dev session cannot publish to a registry");
        }
        if self.kind && !repo.starts_with("localhost/spelter/") {
            bail!("kind images must use a Spelter local repository");
        }
        Ok(())
    }
}

#[cfg(not(spelter_function))]
impl Kubernetes {
    async fn loaded(&self, props: &DeliveryProps) -> Result<bool> {
        let (_, digest) = coordinates(&props.reference)?;
        if !props.kind {
            if self.dev_kind.is_some() {
                bail!("a dev session cannot access a registry");
            }
            let result = Command::new("skopeo")
                .args(["inspect", "--raw", &format!("docker://{}", props.reference)])
                .output()
                .await
                .context("inspect the published OCI image with skopeo")?;
            if !result.status.success() {
                if String::from_utf8_lossy(&result.stderr)
                    .to_ascii_lowercase()
                    .contains("manifest unknown")
                {
                    return Ok(false);
                }
                bail!("cannot inspect image {}", props.reference);
            }
            return Ok(sha(&result.stdout) == digest);
        }
        let (kind, _name, nodes) = self.kind_nodes().await?;
        for node in nodes {
            let result = kind
                .runtime()
                .args(["exec", &node, "crictl", "images", "-o", "json"])
                .output()
                .await?;
            if !result.status.success() {
                bail!("could not inspect image inventory in {node}");
            }
            let all = serde_json::from_slice::<Value>(&result.stdout)?;
            if !all["images"].as_array().into_iter().flatten().any(|entry| {
                entry["repoDigests"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|value| value == &props.reference)
            }) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn load_into_kind(&self, props: &DeliveryProps, archive: &[u8]) -> Result<bool> {
        use tokio::io::AsyncWriteExt;
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        let _guard = LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        if self.loaded(props).await? {
            return Ok(true);
        }
        let (kind, name, nodes) = self.kind_nodes().await?;
        let mut all_ok = !nodes.is_empty();
        for node in &nodes {
            let child = kind
                .runtime()
                .args([
                    "exec",
                    "-i",
                    node,
                    "ctr",
                    "--namespace=k8s.io",
                    "images",
                    "import",
                    "--digests",
                    "--all-platforms",
                    "--snapshotter=overlayfs",
                    "-",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn();
            let Ok(mut child) = child else {
                all_ok = false;
                break;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(archive).await;
                let _ = stdin.shutdown().await;
            }
            if !child.wait().await.is_ok_and(|s| s.success()) {
                all_ok = false;
                break;
            }
        }
        if all_ok {
            return Ok(true);
        }
        let mut copy = tempfile::NamedTempFile::new()?;
        copy.write_all(archive)?;
        Ok(kind
            .command()
            .args(["load", "image-archive", "--name", &name])
            .arg(copy.path())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await
            .context("loading image into kind")?
            .success())
    }
}

#[cfg(not(spelter_function))]
impl Provider<Delivery> for Kubernetes {
    fn describe(&self, request: &spelter::Inspection<'_>) -> spelter::Description {
        crate::inspect::image(request)
    }

    async fn destination(&self) -> Result<Option<String>> {
        Ok(Some(self.session().await?.destination.clone()))
    }
    fn physical_key(&self, _: Identity<'_>, props: &DeliveryProps) -> Result<String> {
        props.validate(self.dev_kind.is_some())?;
        Ok(props.reference.clone())
    }
    fn observation(&self) -> spelter::Observation {
        spelter::Observation::Always
    }

    async fn observe(&self, req: Observe<'_, Delivery>) -> Result<Option<Found<DeliveryAttrs>>> {
        if req.attrs.is_none() || !self.loaded(req.props).await? {
            return Ok(None);
        }
        let attrs = DeliveryAttrs {
            reference: req.props.reference.clone(),
        };
        let loaded = spelter::Evidence {
            recorded: spelter::AsRecorded::Same,
            ..spelter::Evidence::default()
        };
        Ok(Some(Found::new(attrs, loaded)))
    }
    async fn plan(&self, req: Planning<'_, Delivery>) -> Result<Forecast<Delivery>> {
        let Some(props) = req.props else {
            return Ok(req.forecast());
        };
        props.validate(self.dev_kind.is_some())?;
        if req
            .prior
            .is_some_and(|prior| prior.props.reference != props.reference)
        {
            return Ok(Forecast::replace());
        }
        if props.kind {
            self.kind_cluster().await?;
        }
        let nodes = self.node_architectures().await?;
        runs_on(
            &props.reference,
            &props.architecture,
            props.chosen == Some(true),
            &nodes,
        )?;
        props.archive()?;
        Ok(req.forecast().know(|out| &out.reference, &props.reference))
    }
    async fn apply(&self, req: Apply<'_, Delivery>) -> Result<DeliveryAttrs> {
        let props = req.props;
        let (repo, digest) = coordinates(&props.reference)?;
        props.validate(self.dev_kind.is_some())?;
        let archive = props.archive()?;
        let delivered = if props.kind {
            self.load_into_kind(props, &archive.bytes).await?
        } else {
            // Both tar-rs and Skopeo 1.22 skip ownership restoration by default.
            // https://docs.rs/tar/0.4.47/src/tar/archive.rs.html#150-155
            // https://github.com/containers/skopeo/blob/v1.22.0/vendor/go.podman.io/image/v5/oci/archive/oci_transport.go#L187-L195
            let layout = tempfile::tempdir()?;
            tar::Archive::new(archive.bytes.as_slice()).unpack(layout.path())?;
            Command::new("skopeo")
                .args([
                    "copy",
                    "--preserve-digests",
                    &format!("oci:{}", layout.path().display()),
                    &format!("docker://{repo}:sha256-{digest}"),
                ])
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .status()
                .await
                .context("publish OCI image with skopeo")?
                .success()
        };
        let mut verified = delivered && self.loaded(props).await?;
        if delivered && props.kind && !verified {
            // CRI processes image events asynchronously, so its cache can lag behind import.
            // https://github.com/containerd/containerd/blob/v2.2.0/internal/cri/server/events.go#L328-L336
            for _ in 0..10 {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                if self.loaded(props).await? {
                    verified = true;
                    break;
                }
            }
        }
        if !verified {
            bail!("image delivery failed for {}", props.reference);
        }
        Ok(DeliveryAttrs {
            reference: props.reference.clone(),
        })
    }
    async fn delete(&self, _: Delete<'_, Delivery>) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_must_suit_the_nodes_unless_they_disagree() {
        let nodes = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let arm = Architecture::Arm64;
        let x86 = Architecture::Amd64;
        assert_eq!(
            choose_architecture(None, &nodes(&["arm64"; 3]), "x86_64").unwrap(),
            arm
        );
        assert_eq!(
            choose_architecture(None, &nodes(&["amd64"]), "aarch64").unwrap(),
            x86
        );
        assert_eq!(choose_architecture(None, &[], "aarch64").unwrap(), arm);
        let mixed = nodes(&["amd64", "arm64", "amd64"]);
        assert_eq!(
            choose_architecture(Some("arm64"), &mixed, "x86_64").unwrap(),
            arm
        );
        let error = choose_architecture(None, &mixed, "x86_64")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("amd64 and arm64") && error.contains("RustImage::architecture"),
            "{error}"
        );
        let error = choose_architecture(None, &nodes(&["s390x"]), "x86_64").unwrap_err();
        assert!(error.to_string().contains("s390x"), "{error}");
        assert!(choose_architecture(Some("riscv64"), &[], "x86_64").is_err());

        let image = "localhost/spelter/app@sha256:0";
        runs_on(image, "amd64", false, &nodes(&["amd64", "amd64"])).unwrap();
        runs_on(image, "amd64", false, &[]).unwrap();
        let error = runs_on(image, "amd64", false, &nodes(&["arm64"])).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(r#"RustImage::architecture("arm64")"#),
            "{error}"
        );
        assert!(runs_on(image, "amd64", false, &mixed).is_err());
        runs_on(image, "arm64", true, &mixed).unwrap();
        assert!(runs_on(image, "arm64", true, &nodes(&["amd64"])).is_err());
    }
}
