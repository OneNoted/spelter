//! Build a deterministic single-layer OCI archive. No daemon is involved
//! until delivery. Both the executable and the image are content addressed.
//!
//! The executable is this program, built with `--cfg spelter_function`.
//! A pod's binary builds nothing, so all of that is left out of it.
use std::path::PathBuf;
#[cfg(not(spelter_function))]
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(not(spelter_function))]
use std::{io::Write, process::Stdio};

#[cfg(not(spelter_function))]
use flate2::{Compression, write::GzEncoder};
#[cfg(not(spelter_function))]
use serde_json::{Value, json};
#[cfg(not(spelter_function))]
use spelter::{
    Apply, Delete, Forecast, Found, Identity, Observe, Phase, Planning, Provider, RemovalPolicy,
    ResourceExt, ResultExt,
};
use spelter::{Artifact, Error, Handle, Output, Result, Scope, bail};
#[cfg(not(spelter_function))]
use tokio::process::Command;

use crate::Kubernetes;
#[cfg(not(spelter_function))]
use crate::sha;

#[cfg(not(spelter_function))]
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

#[cfg(not(spelter_function))]
fn blob(archive: &mut tar::Builder<Vec<u8>>, media: &str, data: &[u8]) -> Result<Value> {
    let digest = sha(data);
    entry(archive, &format!("blobs/sha256/{digest}"), data, 0o644)?;
    Ok(json!({"mediaType":media,"size":data.len(),"digest":format!("sha256:{digest}")}))
}

/// The executable's path in every image that Spelter builds.
pub(crate) const EXECUTABLE: &str = "/app";

#[cfg(not(spelter_function))]
/// Where OpenSSL, Go and rustls-native-certs look for system roots.
const CA_BUNDLE: &str = "etc/ssl/certs/ca-certificates.crt";

#[cfg(not(spelter_function))]
// Names for the image's users, for libraries that look them up. The
// non-root user's home is the writable /tmp volume.
const PASSWD: &str = "root:x:0:0:root:/root:/sbin/nologin\n\
nobody:x:65534:65534:nobody:/nonexistent:/sbin/nologin\n\
nonroot:x:65532:65532:nonroot:/tmp:/sbin/nologin\n";
#[cfg(not(spelter_function))]
const GROUP: &str = "root:x:0:\nnobody:x:65534:\nnonroot:x:65532:\n";

#[cfg(not(spelter_function))]
fn directory<W: Write>(archive: &mut tar::Builder<W>, name: &str, mode: u32) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(mode);
    header.set_size(0);
    header.set_cksum();
    archive.append_data(&mut header, name, std::io::empty())?;
    Ok(())
}

#[cfg(not(spelter_function))]
/// Mozilla's roots as Cargo.lock pins them, then the caller's own, in PEM.
fn ca_bundle(extra: Option<&str>) -> String {
    static MOZILLA: OnceLock<String> = OnceLock::new();
    let base = MOZILLA.get_or_init(|| {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut pem = String::new();
        for certificate in webpki_root_certs::TLS_SERVER_ROOT_CERTS {
            let mut encoded = Vec::new();
            for chunk in certificate.as_ref().chunks(3) {
                let bits = chunk.iter().enumerate().fold(0u32, |bits, (i, byte)| {
                    bits | u32::from(*byte) << (16 - 8 * i)
                });
                for i in 0..4 {
                    encoded.push(if i <= chunk.len() {
                        ALPHABET[(bits >> (18 - 6 * i) & 63) as usize]
                    } else {
                        b'='
                    });
                }
            }
            pem.push_str("-----BEGIN CERTIFICATE-----\n");
            for line in encoded.chunks(64) {
                pem.push_str(std::str::from_utf8(line).unwrap());
                pem.push('\n');
            }
            pem.push_str("-----END CERTIFICATE-----\n");
        }
        pem
    });
    match extra {
        Some(extra) => {
            let mut pem = String::with_capacity(base.len() + extra.len() + 1);
            pem.push_str(base);
            pem.push_str(extra.trim_end());
            pem.push('\n');
            pem
        }
        None => base.clone(),
    }
}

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
/// The executable, system roots, user names and an empty /tmp, in one
/// layer whose bytes depend only on the inputs.
fn pack(
    binary: &[u8],
    certificates: Option<&str>,
    repository: &str,
    architecture: &str,
    kind: bool,
) -> Result<Archive> {
    if !matches!(architecture, "amd64" | "arm64") {
        bail!("unsupported OCI architecture {architecture}");
    }
    let mut layer = tar::Builder::new(Vec::new());
    entry(&mut layer, &EXECUTABLE[1..], binary, 0o555)?;
    for path in ["etc/", "etc/ssl/", "etc/ssl/certs/"] {
        directory(&mut layer, path, 0o755)?;
    }
    entry(&mut layer, "etc/passwd", PASSWD.as_bytes(), 0o444)?;
    entry(&mut layer, "etc/group", GROUP.as_bytes(), 0o444)?;
    entry(
        &mut layer,
        CA_BUNDLE,
        ca_bundle(certificates).as_bytes(),
        0o444,
    )?;
    directory(&mut layer, "tmp/", 0o1777)?;
    let layer = layer.into_inner()?;
    let mut archive = tar::Builder::new(Vec::new());
    let layer_digest = sha(&layer);
    let config = json!({
        "architecture":architecture, "os":"linux",
        "config":{"Entrypoint":[EXECUTABLE],"User":"65532:65532","WorkingDir":"/"},
        "rootfs":{"type":"layers","diff_ids":[format!("sha256:{layer_digest}")]}
    });
    let config = blob(
        &mut archive,
        "application/vnd.oci.image.config.v1+json",
        &serde_json::to_vec(&config)?,
    )?;
    // Keep local feedback fast. No compressed layer goes over the network
    // when the destination is kind, and containerd supports OCI tar layers.
    let layer = if kind {
        entry(
            &mut archive,
            &format!("blobs/sha256/{layer_digest}"),
            &layer,
            0o644,
        )?;
        json!({
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "size": layer.len(),
            "digest": format!("sha256:{layer_digest}"),
        })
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

/// How this program is built into the image its workloads run in. Compiles
/// for Linux musl, packages only the executable, and delivers it through
/// kind or an OCI registry. Every handler runs in one by default; give a
/// workload another with `.build(...)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RustImage {
    /// None is the binary that is running: this program.
    binary: Option<String>,
    package: Option<String>,
    repository: Option<String>,
    release: bool,
    /// None builds for this machine, which the cluster's nodes must run.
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
        // A build has no Kubernetes client. Without a choice it targets this
        // machine, and delivery planning checks that the nodes can run it.
        let (target, architecture) = choose_architecture(
            self.image.architecture.as_deref(),
            &[],
            std::env::consts::ARCH,
        )?;
        self.image
            .compile(target, architecture, &self.repository, self.local, self.dev)
            .await
    }
}

#[cfg(not(spelter_function))]
/// Apply the decision that the build could not make without a client: the
/// nodes must run the image, and a cluster whose nodes differ needs a choice.
fn runs_on(reference: &str, built: &str, chosen: bool, nodes: &[String]) -> Result<()> {
    let (_, needed) = choose_architecture(chosen.then_some(built), nodes, built)?;
    if needed != built || !(nodes.is_empty() || nodes.iter().any(|n| n == built)) {
        bail!(
            "{reference} is built for {built}, but the cluster's nodes run {}. Build for them with RustImage::architecture({needed:?})",
            nodes.join(", "),
        );
    }
    Ok(())
}

/// The Rust target and OCI architecture an image needs: the one requested,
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

/// The image a workload's pod runs: a reference, and for this program's
/// build, the build and its delivery, which the workload waits for.
#[derive(Clone)]
pub(crate) struct Container {
    reference: String,
    // The local build result is public data. A separate delivery dependency
    // orders the workload after publication without a callback on a resource.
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
    /// The reference written into the pod template until the build pins it.
    pub(crate) fn reference(&self) -> &str {
        &self.reference
    }

    /// What the workload waits for before it starts: the image's delivery.
    pub(crate) fn delivered(&self) -> Option<Output<String>> {
        self.build.as_ref().map(|(_, delivered)| delivered.clone())
    }

    /// Pin the build's digest in the manifest. A Job's name changes with
    /// its template, and so with the digest.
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

/// What a build of this program produced, as planning records it.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Built {
    pub reference: String,
    executable: Artifact,
    architecture: String,
    certificates: Option<String>,
}

/// What a build without the runtime flags looks like, and why it happens.
#[cfg(not(spelter_function))]
const UNFLAGGED: &str = "If the program has no C dependencies of its own, `--cfg spelter_function` may not reach the compiler, and then the image would carry the deployer, which does. cargo takes compiler flags from one place only: if you set `target.<triple>.rustflags` for the image's target, add the flag there";

/// Read the ELF header of the built executable, without running it: the
/// image has no C library, so it must be static and for the nodes' CPU.
#[cfg(not(spelter_function))]
fn inspect_binary(bytes: &[u8], architecture: &str) -> Result<()> {
    let field = |at: usize, len: usize| -> Option<u64> {
        let bytes = bytes.get(at..at.checked_add(len)?)?;
        Some(bytes.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b)))
    };
    let elf64_lsb = bytes.starts_with(b"\x7fELF\x02\x01");
    let machine = match architecture {
        "amd64" => 62,
        "arm64" => 183,
        _ => bail!("unsupported OCI architecture {architecture}"),
    };
    if !elf64_lsb || field(18, 2) != Some(machine) {
        bail!("the Rust executable does not target Linux {architecture}");
    }
    // An executable or a static PIE, with an entry point and no interpreter.
    const PT_INTERP: u64 = 3;
    let (phoff, size, count) = (field(32, 8), field(54, 2), field(56, 2));
    let (Some(phoff), Some(size), Some(count)) = (phoff, size, count) else {
        bail!("the Rust executable has no program headers");
    };
    let interpreted = (0..count).any(|i| {
        let at = i
            .checked_mul(size)
            .and_then(|offset| offset.checked_add(phoff));
        let at = at.and_then(|at| usize::try_from(at).ok());
        at.and_then(|at| field(at, 4)) == Some(PT_INTERP)
    });
    if !matches!(field(16, 2), Some(2 | 3)) || field(24, 8).is_none_or(|e| e == 0) || interpreted {
        bail!("the image requires a statically linked Linux executable");
    }
    // The build sets the runtime flags. If they did not reach the compiler,
    // the pod would carry the deployer, its client and its credentials code.
    if memchr::memmem::find(bytes, spelter::DEPLOYER.as_bytes()).is_some() {
        bail!("the Rust executable was built with the deployer inside it. {UNFLAGGED}");
    }
    Ok(())
}

impl RustImage {
    /// This program: the running binary, in the package that has it.
    pub fn new() -> Self {
        Self::default()
    }

    /// Another binary of this workspace. Its `main` must declare the same
    /// workloads, under the same IDs, as the program that deploys them.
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
    /// Build for amd64 or arm64. By default an image targets the machine
    /// that plans it, since a build has no Kubernetes client. Planning
    /// refuses an image that the cluster's nodes do not run and names the
    /// architecture to choose. A cluster whose nodes differ needs a choice.
    pub fn architecture(mut self, arch: impl Into<String>) -> Self {
        self.architecture = Some(arch.into());
        self
    }
    /// Select a linker for the Linux target. By default the build uses
    /// `rust-lld`, the linker bundled with Rust, which links a pure Rust
    /// program for musl without a C toolchain, unless
    /// `CARGO_TARGET_<TRIPLE>_LINKER` chooses one.
    pub fn linker(mut self, linker: impl Into<String>) -> Self {
        self.linker = Some(linker.into());
        self
    }
    /// Trust the PEM certificates in this file as system roots, in addition
    /// to Mozilla's, for example a private CA inside the cluster.
    pub fn ca_certificates(mut self, path: impl Into<PathBuf>) -> Self {
        self.ca_certificates = Some(path.into());
        self
    }
    /// Select a C compiler for the Linux target, for dependencies that
    /// compile C code, such as ring. For example `"x86_64-linux-musl-gcc"`.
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

    /// Declare only this image's build and delivery, for a registry that
    /// workloads elsewhere pull from. A workload declares its own.
    #[track_caller]
    pub fn deliver(self, cx: &Scope) -> Result<Handle<Delivery>> {
        let id = self.id()?;
        self.declare(cx)?;
        Ok(cx.reference::<Delivery>(&id))
    }

    /// The binary, named.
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

    /// A pod's program builds nothing: it is that build.
    #[cfg(spelter_function)]
    pub(crate) fn declare(self, cx: &Scope) -> Result<Container> {
        let _ = cx;
        Ok(Container::from(String::new()))
    }

    /// Declare one shared image build. Graph inspection is toolchain-free.
    /// Planning compiles the executable and pins the resulting OCI digest.
    /// A development session always selects local delivery.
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
                // Content-addressed layers are shared by stacks. Record retention
                // in the plan while respecting inherited replacement protection.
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
    async fn compile(
        &self,
        target: &str,
        architecture: &str,
        repo: &str,
        local: bool,
        dev: bool,
    ) -> Result<Built> {
        let path = if let Some(prebuilt) = self.prebuilt_dev_binary(dev) {
            prebuilt
        } else {
            let workspace =
                spelter::CargoWorkspace::discover(std::process::Command::new("cargo")).await?;
            let mut cargo = Command::new("cargo");
            workspace.runtime_build(cargo.as_std_mut());
            // Keep musl pod builds in their own output directory so local dev
            // can compile the native deployer and the pod binary in parallel
            // without contending on Cargo's target lock.
            let target_dir = workspace.target_directory().join("spelter/kubernetes");
            cargo
                .env("CARGO_TARGET_DIR", &target_dir)
                .env("CARGO_BUILD_BUILD_DIR", &target_dir);
            let json = std::env::args_os()
                .skip(1)
                .take_while(|arg| arg != "--")
                .any(|arg| arg == "--json");
            cargo
                .args([
                    "build",
                    "--locked",
                    "--bin",
                    self.binary.as_deref().unwrap_or_default(),
                    "--target",
                    target,
                    "--message-format=json-render-diagnostics",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if json {
                cargo.arg("--quiet");
            }
            if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
                cargo.arg("--color=always");
            }
            if !self.defaults {
                cargo.arg("--no-default-features");
            }
            let package = match &self.package {
                Some(name) => name.clone(),
                None => workspace.package_for_binary(self.binary.as_deref().unwrap_or_default())?,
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
            let variable = format!(
                "CARGO_TARGET_{}_LINKER",
                target.to_ascii_uppercase().replace('-', "_")
            );
            if let Some(linker) = linker(
                self.linker.as_deref(),
                std::env::var_os(&variable).is_some(),
            ) {
                cargo.env(variable, linker);
            }
            if let Some(compiler) = &self.c_compiler {
                cargo.env(format!("CC_{}", target.replace('-', "_")), compiler);
            }
            // Pass the compiler's diagnostics through as they arrive, and keep
            // what is needed to explain a missing C toolchain afterwards.
            let mut child = cargo.spawn()?;
            let stderr = child.stderr.take().unwrap();
            let (output, missing) = tokio::join!(child.wait_with_output(), relay(stderr));
            let output = output?;
            if !output.status.success() {
                if let Some(missing) = missing? {
                    bail!(
                        "building {} for {target} needs a C toolchain for that target, and {missing}. Install one, such as a musl cross gcc, and select it with RustImage::c_compiler and RustImage::linker. {UNFLAGGED}",
                        self.binary.as_deref().unwrap_or_default()
                    );
                }
                bail!(
                    "building {} for {target} failed",
                    self.binary.as_deref().unwrap_or_default()
                );
            }
            output
                .stdout
                .split(|byte| *byte == b'\n')
                .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
                .filter(|message| {
                    message["reason"] == "compiler-artifact"
                        && message["target"]["name"] == self.binary.as_deref().unwrap_or_default()
                })
                .find_map(|message| message["executable"].as_str().map(PathBuf::from))
                .ok_or_else(|| Error::invalid("cargo did not report a Rust executable"))?
        };
        let bytes = tokio::fs::read(path).await?;
        inspect_binary(&bytes, architecture)?;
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
        *archive_cache().lock().unwrap() = Some((
            ArchiveKey {
                executable_digest: artifact.digest.clone(),
                certificates: certificates.clone(),
                repository: repo.to_owned(),
                architecture: architecture.to_owned(),
                kind: local,
            },
            archive,
        ));
        Ok(Built {
            reference,
            executable: artifact,
            architecture: architecture.to_owned(),
            certificates,
        })
    }
}

/// Prebuild the default musl pod binary for `dev` in parallel with the native
/// stack binary. Errors are ignored here so `--prepare` can run the full
/// `RustImage::compile` path and report any custom configuration or diagnostic.
#[cfg(not(spelter_function))]
pub(crate) async fn prebuild_dev_binary(
    workspace: &spelter::CargoWorkspace,
    binary: &str,
) -> Option<PathBuf> {
    let (target, _) = choose_architecture(None, &[], std::env::consts::ARCH).ok()?;
    let package = workspace.package_for_binary(binary).ok()?;
    let mut cargo = Command::new("cargo");
    workspace.runtime_build(cargo.as_std_mut());
    let target_dir = workspace.target_directory().join("spelter/kubernetes");
    cargo
        .env("CARGO_TARGET_DIR", &target_dir)
        .env("CARGO_BUILD_BUILD_DIR", &target_dir);
    if let Ok(jobs) = std::env::var("CARGO_BUILD_JOBS")
        && let Ok(n) = jobs.parse::<usize>()
    {
        cargo.env("CARGO_BUILD_JOBS", (n / 2).max(2).to_string());
    }
    cargo
        .args([
            "build",
            "--quiet",
            "--locked",
            "--no-default-features",
            "--bin",
            binary,
            "--package",
            &package,
            "--target",
            target,
            "--message-format=json",
            "--config",
            "profile.dev.debug=0",
            "--config",
            "profile.dev.strip=\"debuginfo\"",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let variable = format!(
        "CARGO_TARGET_{}_LINKER",
        target.to_ascii_uppercase().replace('-', "_")
    );
    if let Some(linker) = linker(None, std::env::var_os(&variable).is_some()) {
        cargo.env(variable, linker);
    }
    let output = cargo.output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact" && message["target"]["name"] == binary
        })
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
}

/// The linker to give cargo for the musl target: the chosen one, otherwise
/// the one bundled with Rust, unless the environment already chose one.
#[cfg(not(spelter_function))]
fn linker(chosen: Option<&str>, in_environment: bool) -> Option<&str> {
    match chosen {
        Some(linker) => Some(linker),
        None if in_environment => None,
        None => Some("rust-lld"),
    }
}

/// Copy the build's output to this process's stderr and return the first
/// sign of a missing C compiler or linker for the target.
#[cfg(not(spelter_function))]
async fn relay(stderr: tokio::process::ChildStderr) -> Result<Option<String>> {
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let mut missing = None;
    while let Some(line) = lines.next_line().await? {
        eprintln!("{line}");
        if missing.is_none() {
            missing = missing_toolchain(&line);
        }
    }
    Ok(missing)
}

#[cfg(not(spelter_function))]
fn missing_toolchain(line: &str) -> Option<String> {
    // cc-rs, for a dependency that compiles C: failed to find tool "x86_64-linux-musl-gcc"
    if let Some(rest) = line.split("failed to find tool \"").nth(1) {
        let tool = rest.split('"').next().unwrap_or_default();
        return Some(format!("the C compiler {tool} is not installed"));
    }
    // rustc, when the configured linker does not exist: linker `cc` not found
    if let Some(rest) = line.split("linker `").nth(1)
        && let Some((linker, tail)) = rest.split_once('`')
        && tail.trim_start().starts_with("not found")
    {
        return Some(format!("the linker {linker} is not installed"));
    }
    None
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
    /// PEM roots added to the image's system roots.
    pub certificates: Option<String>,
    /// The architecture was chosen rather than taken from the build host.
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
        inspect_binary(&bytes, &self.architecture)?;
        let archive = Arc::new(pack(
            &bytes,
            self.certificates.as_deref(),
            repo,
            &self.architecture,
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

    /// Stream the OCI archive directly into each kind node's containerd via
    /// `ctr images import`, skipping the temporary archive file and `kind` CLI
    /// wrapper. Falls back to `kind load image-archive` if `ctr` is unavailable.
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
                .success()
        };
        let mut verified = delivered && self.loaded(props).await?;
        if delivered && props.kind && !verified {
            // containerd's CRI image cache updates asynchronously from its
            // content/image events right after `ctr images import` exits.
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
        // Cached digests can be shared by multiple releases or stacks.
        // Removal belongs to the node or registry's garbage collector.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_must_suit_the_nodes_unless_they_disagree() {
        let nodes = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let arm = ("aarch64-unknown-linux-musl", "arm64");
        let x86 = ("x86_64-unknown-linux-musl", "amd64");
        // An x86 laptop deploying to an arm64 cluster needs an arm64 image.
        assert_eq!(
            choose_architecture(None, &nodes(&["arm64"; 3]), "x86_64").unwrap(),
            arm
        );
        assert_eq!(
            choose_architecture(None, &nodes(&["amd64"]), "aarch64").unwrap(),
            x86
        );
        // A build has no cluster to ask and targets this machine.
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

        // Planning applies the same rule to the image the build produced.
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
    /// Path, mode and contents of each entry in the image's one layer.
    fn layer(archive: &Archive) -> Vec<(String, u32, Vec<u8>)> {
        use std::io::Read;
        let mut outer = tar::Archive::new(archive.bytes.as_slice());
        for blob in outer.entries().unwrap() {
            let mut data = Vec::new();
            blob.unwrap().read_to_end(&mut data).unwrap();
            let mut inner = tar::Archive::new(data.as_slice());
            let Ok(entries) = inner.entries() else {
                continue;
            };
            let entries = entries
                .map(|e| {
                    let mut e = e.ok()?;
                    let mut contents = Vec::new();
                    e.read_to_end(&mut contents).ok()?;
                    let path = e.path().ok()?.to_string_lossy().into_owned();
                    Some((path, e.header().mode().ok()?, contents))
                })
                .collect::<Option<Vec<_>>>();
            if let Some(entries) = entries.filter(|e| e.first().is_some_and(|f| f.0 == "app")) {
                return entries;
            }
        }
        panic!("no image layer")
    }

    #[test]
    fn the_image_has_system_roots_users_and_a_tmp_directory() {
        let plain = pack(b"binary", None, "test/a", "amd64", true).unwrap();
        let entries = layer(&plain);
        let find = |entries: &[(String, u32, Vec<u8>)], path: &str| {
            entries
                .iter()
                .find(|e| e.0.trim_end_matches('/') == path)
                .cloned()
                .unwrap()
        };
        let bundle = String::from_utf8(find(&entries, CA_BUNDLE).2).unwrap();
        assert_eq!(
            bundle.matches("-----BEGIN CERTIFICATE-----").count(),
            webpki_root_certs::TLS_SERVER_ROOT_CERTS.len()
        );
        // The PEM text decodes back to the pinned certificates.
        let first = bundle
            .lines()
            .skip(1)
            .take_while(|l| !l.starts_with("-----"));
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let sextets = first
            .flat_map(str::bytes)
            .filter(|c| *c != b'=')
            .map(|c| alphabet.iter().position(|a| *a == c).unwrap() as u32)
            .collect::<Vec<_>>();
        let decoded = sextets
            .chunks(4)
            .flat_map(|chunk| {
                let bits = chunk
                    .iter()
                    .enumerate()
                    .fold(0, |b, (i, s)| b | s << (18 - 6 * i));
                (0..chunk.len() - 1).map(move |i| (bits >> (16 - 8 * i)) as u8)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            decoded,
            webpki_root_certs::TLS_SERVER_ROOT_CERTS[0].as_ref()
        );
        assert!(
            String::from_utf8(find(&entries, "etc/passwd").2)
                .unwrap()
                .contains(":65532:65532:")
        );
        assert_eq!(find(&entries, "tmp").1, 0o1777);

        let private = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
        let trusted = pack(b"binary", Some(private), "test/a", "amd64", true).unwrap();
        let again = pack(b"binary", Some(private), "test/a", "amd64", true).unwrap();
        assert_eq!(trusted.bytes, again.bytes);
        assert_ne!(trusted.digest, plain.digest);
        let bundle = String::from_utf8(find(&layer(&trusted), CA_BUNDLE).2).unwrap();
        assert!(bundle.ends_with(private));
    }

    /// A static x86-64 executable with one loadable segment, and `extra`.
    fn executable(extra: &[u8]) -> Vec<u8> {
        let mut elf = vec![0; 64 + 56];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[16] = 2; // an executable
        elf[18] = 62; // x86-64
        elf[24] = 0x40; // its entry point
        elf[32] = 64; // program headers right after this header
        elf[54] = 56;
        elf[56] = 1;
        elf[64] = 1; // a loadable segment
        elf.extend_from_slice(extra);
        elf
    }

    #[test]
    fn a_pod_binary_must_be_static_for_the_nodes_and_carry_no_deployer() {
        inspect_binary(&executable(b"handlers"), "amd64").unwrap();
        let error = inspect_binary(&executable(b"handlers"), "arm64").unwrap_err();
        assert!(error.to_string().contains("does not target"), "{error}");
        let mut dynamic = executable(b"");
        dynamic[64] = 3; // an interpreter
        let error = inspect_binary(&dynamic, "amd64").unwrap_err();
        assert!(error.to_string().contains("statically linked"), "{error}");
        let deployer = executable(spelter::DEPLOYER.as_bytes());
        let error = inspect_binary(&deployer, "amd64").unwrap_err().to_string();
        assert!(
            error.contains("deployer inside it") && error.contains("spelter_function"),
            "{error}"
        );
    }

    #[test]
    fn the_bundled_linker_is_the_default_unless_one_was_chosen() {
        assert_eq!(linker(None, false), Some("rust-lld"));
        assert_eq!(linker(None, true), None);
        assert_eq!(linker(Some("cc"), true), Some("cc"));
        assert_eq!(
            linker(Some("x86_64-linux-musl-gcc"), false),
            Some("x86_64-linux-musl-gcc")
        );
    }

    #[test]
    fn a_missing_musl_toolchain_is_named() {
        let cc = r#"  error occurred in cc-rs: failed to find tool "x86_64-linux-musl-gcc": No such file or directory (os error 2)"#;
        assert_eq!(
            missing_toolchain(cc).unwrap(),
            "the C compiler x86_64-linux-musl-gcc is not installed"
        );
        let linker = "error: linker `aarch64-linux-musl-gcc` not found";
        assert_eq!(
            missing_toolchain(linker).unwrap(),
            "the linker aarch64-linux-musl-gcc is not installed"
        );
        assert_eq!(
            missing_toolchain("error[E0425]: cannot find value `x`"),
            None
        );
    }

    #[test]
    fn deterministic_and_bound_to_binary_and_platform() {
        let a = pack(b"binary", None, "test/a", "amd64", true).unwrap();
        let same = pack(b"binary", None, "test/a", "amd64", true).unwrap();
        assert_eq!(a.bytes, same.bytes);
        assert_ne!(
            a.digest,
            pack(b"change", None, "test/a", "amd64", true)
                .unwrap()
                .digest
        );
        assert_ne!(
            a.digest,
            pack(b"binary", None, "test/a", "arm64", true)
                .unwrap()
                .digest
        );
    }
}
