//! Build a deterministic single-layer OCI archive. No daemon is involved
//! until delivery. Both the executable and the image are content addressed.
use std::{io::Write, path::PathBuf, process::Stdio};

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use spelter::{
    Apply, Artifact, Delete, Error, Forecast, Found, Identity, Observe, Output, Phase, Planning,
    Provider, RemovalPolicy, ResourceExt, Result, ResultExt, Scope, bail,
};
use tokio::process::Command;

use crate::{Image, Kubernetes, process::Descriptor, sha};

fn entry<W: Write>(
    archive: &mut tar::Builder<W>,
    name: &str,
    data: &[u8],
    mode: u32,
) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_mode(mode);
    header.set_size(data.len() as u64);
    header.set_cksum();
    archive.append_data(&mut header, name, data)?;
    Ok(())
}

fn blob(archive: &mut tar::Builder<Vec<u8>>, media: &str, data: &[u8]) -> Result<Value> {
    let digest = sha(data);
    entry(archive, &format!("blobs/sha256/{digest}"), data, 0o644)?;
    Ok(json!({"mediaType":media,"size":data.len(),"digest":format!("sha256:{digest}")}))
}

/// The executable's path in every image that Spelter builds.
pub(crate) const EXECUTABLE: &str = "/app";

struct Archive {
    bytes: Vec<u8>,
    digest: String,
}

fn pack(binary: &[u8], repository: &str, architecture: &str, kind: bool) -> Result<Archive> {
    if !matches!(architecture, "amd64" | "arm64") {
        bail!("unsupported OCI architecture {architecture}");
    }
    let mut layer = tar::Builder::new(Vec::new());
    entry(&mut layer, &EXECUTABLE[1..], binary, 0o555)?;
    let layer = layer.into_inner()?;
    let mut archive = tar::Builder::new(Vec::new());
    let config = json!({
        "architecture":architecture, "os":"linux",
        "config":{"Entrypoint":[EXECUTABLE],"User":"65532:65532","WorkingDir":"/"},
        "rootfs":{"type":"layers","diff_ids":[format!("sha256:{}",sha(&layer))]}
    });
    let config = blob(
        &mut archive,
        "application/vnd.oci.image.config.v1+json",
        &serde_json::to_vec(&config)?,
    )?;
    // Keep local feedback fast. No compressed layer goes over the network
    // when the destination is kind, and containerd supports OCI tar layers.
    let layer = if kind {
        blob(
            &mut archive,
            "application/vnd.oci.image.layer.v1.tar",
            &layer,
        )?
    } else {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&layer)?;
        blob(
            &mut archive,
            "application/vnd.oci.image.layer.v1.tar+gzip",
            &encoder.finish()?,
        )?
    };
    let media = "application/vnd.oci.image.manifest.v1+json";
    let manifest = json!({"schemaVersion":2,"mediaType":media,"config":config,"layers":[layer]});
    let mut manifest = blob(&mut archive, media, &serde_json::to_vec(&manifest)?)?;
    let digest = manifest["digest"].as_str().unwrap()[7..].to_string();
    let tag = format!("{repository}@sha256:{digest}");
    manifest["annotations"] =
        json!({"io.containerd.image.name":tag,"org.opencontainers.image.ref.name":tag});
    manifest["platform"] = json!({"os":"linux","architecture":architecture});
    let mut manifests = vec![manifest];
    if kind {
        // containerd's CRI lookup needs a real tag in addition to the
        // immutable digest. Otherwise its synthetic "import-DATE" reference
        // can fail during container creation, even though crictl lists it.
        let mut tagged = manifests[0].clone();
        let name = format!("{repository}:sha256-{digest}");
        tagged["annotations"] =
            json!({"io.containerd.image.name":name,"org.opencontainers.image.ref.name":name});
        manifests.push(tagged);
    }
    let index = json!({"schemaVersion":2,"manifests":manifests});
    entry(
        &mut archive,
        "index.json",
        &serde_json::to_vec(&index)?,
        0o644,
    )?;
    entry(
        &mut archive,
        "oci-layout",
        br#"{"imageLayoutVersion":"1.0.0"}"#,
        0o644,
    )?;
    Ok(Archive {
        bytes: archive.into_inner()?,
        digest,
    })
}

/// A Rust executable in the application package. Compiles for Linux musl,
/// packages only the executable, and delivers through kind or an OCI registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RustImage {
    binary: String,
    package: Option<String>,
    repository: Option<String>,
    release: bool,
    /// None selects the architecture that the cluster's nodes run.
    architecture: Option<String>,
    features: Vec<String>,
    defaults: bool,
    linker: Option<String>,
}

#[derive(PartialEq, Eq)]
struct ImageBuild {
    image: RustImage,
    repository: String,
    local: bool,
    dev: bool,
}

impl spelter::Computation for ImageBuild {
    type Output = Built;

    async fn run(&self) -> Result<Built> {
        // A dev session runs kind on this machine. Otherwise ask the cluster
        // that the default client selects. Delivery checks the nodes again.
        let nodes = match &self.image.architecture {
            None if !self.dev => match Kubernetes::default().selected() {
                Ok(_) => Kubernetes::default().node_architectures().await?,
                Err(_) => vec![],
            },
            _ => vec![],
        };
        let (target, architecture) = choose_architecture(
            self.image.architecture.as_deref(),
            &nodes,
            std::env::consts::ARCH,
        )?;
        self.image
            .compile(target, architecture, &self.repository, self.local)
            .await
    }
}

/// The Rust target and OCI architecture of an image: the one requested,
/// otherwise the one that every node runs, otherwise this machine's. A
/// cluster whose nodes differ needs an explicit choice.
fn choose_architecture(
    requested: Option<&str>,
    nodes: &[String],
    host: &str,
) -> Result<(&'static str, &'static str)> {
    let supported = |arch: &str| match arch {
        "x86_64" | "amd64" => Ok(("x86_64-unknown-linux-musl", "amd64")),
        "aarch64" | "arm64" => Ok(("aarch64-unknown-linux-musl", "arm64")),
        arch => bail!("unsupported Kubernetes container architecture {arch}"),
    };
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

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Built {
    pub reference: String,
    executable: Artifact,
    architecture: String,
    processes: Vec<Descriptor>,
}

impl Built {
    pub fn checked_reference(self, expected: Option<&Descriptor>) -> Result<String> {
        if let Some(expected) = expected {
            let name = &expected.name;
            let Some(found) = self.processes.iter().find(|p| p.name == *name) else {
                bail!(
                    "process {name} is missing from the built binary. Register it with spelter_kubernetes::dispatch!"
                );
            };
            if found.port != expected.port {
                bail!(
                    "process {name} declares port {} but the binary uses {}",
                    expected.port,
                    found.port
                );
            }
            if found.bindings != expected.bindings {
                bail!(
                    "process {name} has a different binding declaration in the binary at {}. Check the runtime features",
                    expected.mismatch(found)
                );
            }
        }
        Ok(self.reference)
    }
}

/// Read the actual binary, including on a cross-compiling host. Never run
/// application code to discover its entry points.
fn inspect_binary(bytes: &[u8], architecture: &str) -> Result<Vec<Descriptor>> {
    use object::{
        Architecture, Object, ObjectKind, ObjectSection,
        read::elf::{ElfFile64, ProgramHeader},
    };
    let file: ElfFile64<'_> = ElfFile64::parse(bytes).context("reading the Linux executable")?;
    if !file.is_little_endian()
        || !matches!(
            (architecture, file.architecture()),
            ("amd64", Architecture::X86_64) | ("arm64", Architecture::Aarch64)
        )
    {
        bail!("the Rust executable does not target Linux {architecture}");
    }
    if !matches!(file.kind(), ObjectKind::Executable | ObjectKind::Dynamic)
        || file.entry() == 0
        || file
            .elf_program_headers()
            .iter()
            .any(|segment| segment.p_type(file.endian()) == object::elf::PT_INTERP)
    {
        bail!("the image requires a statically linked Linux executable");
    }
    let Some(table) = file.section_by_name(".spelter.processes.v1") else {
        return Ok(vec![]); // A plain, single-program image needs no dispatcher.
    };
    Descriptor::parse(table.data()?)
}

impl RustImage {
    pub fn new(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            package: None,
            repository: None,
            release: false,
            architecture: None,
            features: vec![],
            defaults: true,
            linker: None,
        }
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
    /// Build for amd64 or arm64 instead of the architecture that every
    /// node of the cluster runs.
    pub fn architecture(mut self, arch: impl Into<String>) -> Self {
        self.architecture = Some(arch.into());
        self
    }
    /// Select a linker for the Linux target. For pure Rust musl
    /// binaries, `"rust-lld"` uses the linker bundled with Rust.
    pub fn linker(mut self, linker: impl Into<String>) -> Self {
        self.linker = Some(linker.into());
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

    /// Declare one shared image build. Graph inspection is toolchain-free.
    /// Planning compiles the executable and pins the resulting OCI digest.
    /// A development session always selects local delivery.
    #[track_caller]
    pub fn build(self, cx: &Scope) -> Result<Image> {
        if let Some(requested) = &self.architecture {
            choose_architecture(Some(requested), &[], std::env::consts::ARCH)?;
        }
        let dev = matches!(cx.phase(), Phase::Dev);
        let registry = if matches!(cx.phase(), Phase::Dev) {
            None
        } else {
            self.repository
                .clone()
                .or_else(|| std::env::var("SPELTER_KUBE_REPOSITORY").ok())
        };
        let local = registry.is_none();
        let repo = registry
            .unwrap_or_else(|| format!("localhost/spelter/{}", self.binary.to_ascii_lowercase()));
        validate_repo(&repo)?;
        let id = format!("{}-image", self.binary);
        let built = Output::shared(ImageBuild {
            image: self,
            repository: repo.clone(),
            local,
            dev,
        });
        let digest = built.map(|image| image.reference);
        let delivered = cx.add(
            Delivery::new(
                id,
                &digest,
                built.map(|image| image.executable),
                built.map(|image| image.architecture),
            )
            .kind(local)
            // Content-addressed layers are shared by stacks. Record retention
            // in the plan while respecting inherited replacement protection.
            .retain()
            .protect_if(cx.removal_policy() == RemovalPolicy::Protect),
        );
        Ok(Image {
            reference: repo,
            build: Some((built, delivered.reference.clone())),
        })
    }

    async fn compile(
        &self,
        target: &str,
        architecture: &str,
        repo: &str,
        local: bool,
    ) -> Result<Built> {
        let workspace =
            spelter::CargoWorkspace::discover(std::process::Command::new("cargo")).await?;
        let mut cargo = Command::new("cargo");
        workspace.runtime_build(cargo.as_std_mut());
        cargo
            .args([
                "build",
                "--quiet",
                "--locked",
                "--bin",
                &self.binary,
                "--target",
                target,
                "--message-format=json-render-diagnostics",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if !self.defaults {
            cargo.arg("--no-default-features");
        }
        let package = match &self.package {
            Some(name) => name.clone(),
            None => workspace.package_for_binary(&self.binary)?,
        };
        cargo.args(["--package", &package]);
        if self.release {
            cargo.arg("--release");
        } else {
            cargo.args([
                "--config",
                "profile.dev.debug=0",
                "--config",
                "profile.dev.strip=\"debuginfo\"",
            ]);
        }
        for feature in &self.features {
            cargo.args(["--features", feature]);
        }
        if let Some(linker) = &self.linker {
            let key = target.to_ascii_uppercase().replace('-', "_");
            cargo.env(format!("CARGO_TARGET_{key}_LINKER"), linker);
        }
        // Command::output pipes stderr even if it was explicitly inherited.
        // Leave the actual compiler diagnostics visible to the developer.
        let output = cargo.spawn()?.wait_with_output().await?;
        if !output.status.success() {
            bail!("building {} for {target} failed", self.binary);
        }
        let path = output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .filter(|message| {
                message["reason"] == "compiler-artifact" && message["target"]["name"] == self.binary
            })
            .find_map(|message| message["executable"].as_str().map(PathBuf::from))
            .ok_or_else(|| Error::invalid("cargo did not report a Rust executable"))?;
        let bytes = tokio::fs::read(path).await?;
        let processes = inspect_binary(&bytes, architecture)?;
        let content = sha(&bytes);
        let location = std::env::var_os("SPELTER_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".spelter"))
            .join("images");
        std::fs::create_dir_all(&location)?;
        let archive = pack(&bytes, repo, architecture, local)?;
        // A saved plan pins an executable. A trusted packer always constructs
        // the archive, including all references, from those exact bytes.
        let path = location.join(&content);
        if !path.is_file() || sha(&std::fs::read(&path)?) != content {
            let mut file = tempfile::NamedTempFile::new_in(&location)?;
            file.write_all(&bytes)?;
            file.persist(&path)?;
        }
        let artifact = Artifact::from_path(&path)?;
        let reference = format!("{repo}@sha256:{}", archive.digest);
        Ok(Built {
            reference,
            executable: artifact,
            architecture: architecture.to_owned(),
            processes,
        })
    }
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
}

#[spelter::attrs]
pub struct DeliveryAttrs {
    pub reference: String,
}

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

impl DeliveryProps {
    fn archive(&self) -> Result<Archive> {
        let (repo, digest) = coordinates(&self.reference)?;
        let bytes = self.executable.read_file()?;
        inspect_binary(&bytes, &self.architecture)?;
        let archive = pack(&bytes, repo, &self.architecture, self.kind)?;
        if archive.digest != digest {
            return Err(Error::conflict(
                "the OCI digest does not match the reviewed Rust executable and platform",
            ));
        }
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
        let (kind, name) = self.kind_cluster().await?;
        let nodes = kind
            .command()
            .args(["get", "nodes", "--name", &name])
            .output()
            .await?;
        if !nodes.status.success() || nodes.stdout.is_empty() {
            bail!("could not list nodes in kind cluster {name}");
        }
        for node in std::str::from_utf8(&nodes.stdout)?.lines() {
            if !node.starts_with(&format!("{name}-")) {
                bail!("unexpected kind node {node}");
            }
            let result = kind
                .runtime()
                .args(["exec", node, "crictl", "images", "-o", "json"])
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
}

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
        // A digest is immutable and shared. A new stage can replay delivery
        // without acquiring ownership of someone else's cached layer.
        if req.attrs.is_none() || !self.loaded(req.props).await? {
            return Ok(None);
        }
        Ok(Some(Found::Owned(DeliveryAttrs {
            reference: req.props.reference.clone(),
        })))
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
            // The engine plans the successor separately with its own identity.
            // Verify its destination and archive once, on that pass.
            return Ok(Forecast::replace());
        }
        if props.kind {
            self.kind_cluster().await?;
        }
        let nodes = self.node_architectures().await?;
        if !nodes.is_empty() && !nodes.contains(&props.architecture) {
            bail!(
                "{} is built for {}, which no node of the cluster runs ({}). Choose the architecture with RustImage::architecture",
                props.reference,
                props.architecture,
                nodes.join(", ")
            );
        }
        props.archive()?;
        Ok(req.forecast().know(|out| &out.reference, &props.reference))
    }
    async fn apply(&self, req: Apply<'_, Delivery>) -> Result<DeliveryAttrs> {
        let props = req.props;
        let (repo, digest) = coordinates(&props.reference)?;
        props.validate(self.dev_kind.is_some())?;
        let archive = props.archive()?;
        let status = if props.kind {
            let mut copy = tempfile::NamedTempFile::new()?;
            copy.write_all(&archive.bytes)?;
            let (kind, name) = self.kind_cluster().await?;
            kind.command()
                .args(["load", "image-archive", "--name", &name])
                .arg(copy.path())
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .status()
                .await
                .context("loading image into kind")?
        } else {
            // The archive was constructed here, never supplied by a caller.
            // Use an OCI layout for skopeo. Its archive transport may try to
            // restore UID 0 on extraction even for an unprivileged user.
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
        };
        if !status.success() || !self.loaded(props).await? {
            bail!("image delivery failed for {}", props.reference);
        }
        Ok(DeliveryAttrs {
            reference: props.reference.clone(),
        })
    }
    async fn delete(&self, _: Delete<'_, Delivery>) -> Result<()> {
        // Cached digests can be shared by multiple releases or stacks.
        // Removal belongs to the node or registry's garbage collector.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_follows_the_nodes_unless_they_disagree() {
        let nodes = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let arm = ("aarch64-unknown-linux-musl", "arm64");
        let x86 = ("x86_64-unknown-linux-musl", "amd64");
        // An x86 laptop deploying to an arm64 cluster builds for arm64.
        assert_eq!(
            choose_architecture(None, &nodes(&["arm64"; 3]), "x86_64").unwrap(),
            arm
        );
        assert_eq!(
            choose_architecture(None, &nodes(&["amd64"]), "aarch64").unwrap(),
            x86
        );
        // Without a cluster to ask, as in a dev session, build for this machine.
        assert_eq!(choose_architecture(None, &[], "aarch64").unwrap(), arm);
        // An explicit choice wins, also on a cluster whose nodes differ.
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
    }
    #[test]
    fn deterministic_and_bound_to_binary_and_platform() {
        let a = pack(b"binary", "test/a", "amd64", true).unwrap();
        let same = pack(b"binary", "test/a", "amd64", true).unwrap();
        assert_eq!(a.bytes, same.bytes);
        assert_ne!(
            a.digest,
            pack(b"change", "test/a", "amd64", true).unwrap().digest
        );
        assert_ne!(
            a.digest,
            pack(b"binary", "test/a", "arm64", true).unwrap().digest
        );
    }
}
