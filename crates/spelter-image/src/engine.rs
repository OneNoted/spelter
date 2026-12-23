use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Stdio;

use flate2::{Compression, write::GzEncoder};
use serde::Deserialize;
use serde_json::Value;
use spelter::{Error, Result, ResultExt, bail};
use tokio::process::Command;

use crate::context::{Hashed, clean};
use crate::{Architecture, Blob, Content, Context, Image};

/// What Docker and Podman read of their own, beside what every tool is given.
const GIVEN: [&str; 19] = [
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
    "BUILDX_BUILDER",
    "BUILDX_CONFIG",
    "CONTAINER_HOST",
    "CONTAINERS_CONF",
    "CONTAINERS_STORAGE_CONF",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
];

/// Docker or Podman, whichever this machine has.
pub struct Engine {
    program: OsString,
    podman: bool,
}

impl Engine {
    /// Docker when it answers, else Podman, among `programs`.
    pub async fn find(programs: &[OsString]) -> Result<Self> {
        let mut said = Vec::new();
        for program in programs {
            let name = program.to_string_lossy();
            match command(program).arg("version").output().await {
                Ok(output) if output.status.success() => {
                    // `docker` can be Podman under another name, and Docker can talk to a Podman.
                    // https://docs.podman.io/en/stable/markdown/podman-system-service.1.html
                    let named = command(program).arg("--version").output().await?;
                    let named = String::from_utf8_lossy(&named.stdout).to_lowercase();
                    return Ok(Engine {
                        podman: named.contains("podman"),
                        program: program.clone(),
                    });
                }
                Ok(output) => {
                    let error = String::from_utf8_lossy(&output.stderr);
                    let last = error.trim().lines().last().unwrap_or("it gave no reason");
                    said.push(format!("{name} does not answer: {last}"));
                }
                Err(error) => said.push(format!("{name} does not run: {error}")),
            }
        }
        Err(Error::invalid(format!(
            "an image from a Dockerfile is built by Docker or Podman, and this machine has neither ready ({}). Install one from https://docs.docker.com/engine/install/ or https://podman.io/docs/installation, or start it. Image::rust needs neither",
            said.join("; ")
        )))
    }

    pub fn name(&self) -> &'static str {
        if self.podman { "Podman" } else { "Docker" }
    }

    /// Builds `directory` for Linux on x86-64, if what a build sees of it still
    /// has the digest `seen`, and takes the image out of the engine, which
    /// keeps only its cache. The image's layers are files in a directory in
    /// `ours`, where Spelter keeps its own files, and go with it.
    pub async fn build(&self, directory: &Path, seen: &str, ours: &Path) -> Result<Image> {
        let (files, hidden) = tokio::task::spawn_blocking({
            let (program, ours) = (self.program.clone(), ours.to_owned());
            let (directory, seen) = (directory.to_owned(), seen.to_owned());
            move || {
                let files = Files::new(&program, &ours.join(CONTAINERS))?;
                let context = Context::read(&directory, &ours)?;
                if context.copy(&files.dir.path().join(CONTEXT))? != seen {
                    return Err(Error::conflict(format!(
                        "the files in {} changed since they were planned. Plan again",
                        directory.display()
                    )));
                }
                Ok::<_, Error>((files, context.hidden))
            }
        })
        .await??;
        let name = tag(files.dir.path());
        let context = files.dir.path().join(CONTEXT);
        let mut build = command(&self.program);
        build.args(["build", "--platform", "linux/amd64", "--tag", &name]);
        if self.podman {
            // Podman's own reading of the patterns could leave out more than ours did.
            // https://docs.podman.io/en/stable/markdown/podman-build.1.html#ignorefile
            let ignore = files.dir.path().join("ignore");
            std::fs::write(&ignore, hidden.join("\n"))?;
            build.arg("--ignorefile").arg(ignore);
        } else {
            // Another builder than Docker's own keeps the image to itself without this.
            // https://docs.docker.com/build/builders/drivers/
            build.arg("--load");
        }
        let built = build
            .arg(&context)
            .stdout(std::io::stderr())
            .stderr(Stdio::inherit())
            .status()
            .await?;
        if !built.success() {
            bail!(
                "{} could not build the Dockerfile; what it said is above",
                self.name()
            );
        }
        let archive = files.dir.path().join("image.tar");
        let mut save = command(&self.program);
        save.arg("save").arg("--output").arg(&archive);
        if self.podman {
            save.args(["--format", "docker-archive"]);
        }
        let saved = save.arg(&name).output().await;
        let _ = command(&self.program).args(forget(&name)).output().await;
        let saved = saved?;
        if !saved.status.success() {
            bail!(
                "{} did not hand out the image it built: {}",
                self.name(),
                String::from_utf8_lossy(&saved.stderr).trim()
            );
        }
        let mut image = tokio::task::spawn_blocking({
            let archive = archive.clone();
            move || read(&archive)
        })
        .await?
        .with_context(|| format!("reading the image {} built", self.name()))?;
        std::fs::remove_file(&archive)?;
        std::fs::remove_dir_all(&context)?;
        image.files = Some(files);
        Ok(image)
    }
}

/// What a build keeps on disk, for as long as its image is used.
pub(crate) struct Files {
    dir: tempfile::TempDir,
    _used: File,
}

impl Files {
    /// Every build shares one lock while it uses its files, so whoever gets it
    /// alone clears what stopped builds left in `scratch` and in the engine.
    fn new(program: &OsString, scratch: &Path) -> Result<Self> {
        std::fs::create_dir_all(scratch)?;
        let used = File::create(scratch.join("builds.lock"))?;
        if used.try_lock().is_ok() {
            for entry in std::fs::read_dir(scratch)? {
                let path = entry?.path();
                let name = path.file_name().unwrap_or_default();
                if name.to_string_lossy().starts_with(BUILD) {
                    let _ = plain(program).args(forget(&tag(&path))).output();
                    std::fs::remove_dir_all(&path)?;
                }
            }
            used.unlock()?;
        }
        used.lock_shared()?;
        let dir = tempfile::Builder::new().prefix(BUILD).tempdir_in(scratch)?;
        Ok(Files { dir, _used: used })
    }
}

const CONTAINERS: &str = "containers";
const BUILD: &str = "build-";
const CONTEXT: &str = "context";

/// The name in the engine of what is built in `dir`.
fn tag(dir: &Path) -> String {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    format!("spelter.invalid/{}", name.to_lowercase())
}

fn forget(name: &str) -> [&str; 4] {
    ["image", "rm", "--no-prune", name]
}

fn command(program: &OsString) -> Command {
    let mut command = Command::from(plain(program));
    command.kill_on_drop(true);
    command
}

fn plain(program: &OsString) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    spelter::tool_environment(&mut command);
    let given = GIVEN.iter();
    command
        .envs(given.filter_map(|name| Some((name, std::env::var_os(name)?))))
        // An attestation makes an index of the image, and a new digest each time.
        // https://docs.docker.com/build/metadata/attestations/
        .env("BUILDX_NO_DEFAULT_ATTESTATIONS", "1")
        .stdin(Stdio::null());
    command
}

/// Reads what `save` writes, which [names its files](https://github.com/moby/docker-image-spec/blob/v1.3.1/spec.md#combined-image-json--filesystem-changeset-format) in `manifest.json`, and
/// leaves each layer beside it, compressed.
fn read(archive: &Path) -> Result<Image> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Named {
        config: String,
        layers: Vec<String>,
    }
    let open = || Ok::<_, Error>(tar::Archive::new(BufReader::new(File::open(archive)?)));
    let find = |wanted: &str| -> Result<Vec<u8>> {
        for entry in open()?.entries()? {
            let mut entry = entry?;
            if entry.path()?.to_str() == Some(wanted) {
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes)?;
                return Ok(bytes);
            }
        }
        Err(Error::invalid(format!("it holds no {wanted}")))
    };
    let [named]: [Named; 1] = serde_json::from_slice(&find("manifest.json")?)?;
    let config = find(&named.config)?;
    let runs: Value = serde_json::from_slice(&config)?;
    let (system, processor) = (&runs["os"], &runs["architecture"]);
    if system != "linux" || processor != Architecture::Amd64.name() {
        bail!("it is for {system} on {processor}, and Cloudflare runs linux on amd64");
    }
    let mut layers = BTreeMap::new();
    let mut links = BTreeMap::new();
    for entry in open()?.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().into_owned();
        if !named.layers.contains(&path) {
            continue;
        }
        // Docker before 25 writes a layer that repeats as a link to the first.
        // https://github.com/moby/moby/blob/v24.0.9/image/tarexport/save.go#L362-L378
        if let Some(to) = entry.link_name()? {
            let to = format!("{path}/../{}", to.display());
            links.insert(path, clean(&to));
        } else {
            let kept = archive.with_file_name(format!("layer-{}", layers.len()));
            layers.insert(path, layer(&mut entry, &kept)?);
        }
    }
    let layers = named.layers.iter().map(|name| {
        let (media, digest, size, path) = layers
            .get(links.get(name).unwrap_or(name))
            .ok_or_else(|| Error::invalid(format!("it holds no {name}")))?;
        Ok(Blob {
            media,
            digest: digest.clone(),
            size: *size,
            content: Content::File(path.clone()),
        })
    });
    let config = Blob::new("application/vnd.oci.image.config.v1+json", config);
    Image::of(config, layers.collect::<Result<_>>()?, Architecture::Amd64)
}

type Kept = (&'static str, String, usize, std::path::PathBuf);

fn layer(from: &mut impl Read, to: &Path) -> Result<Kept> {
    let mut from = BufReader::new(from);
    let start = from.fill_buf()?;
    let compressed = match start {
        [0x1f, 0x8b, ..] => Some("application/vnd.oci.image.layer.v1.tar+gzip"),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Some("application/vnd.oci.image.layer.v1.tar+zstd"),
        _ => None,
    };
    let mut hashed = Hashed::new(File::create(to)?);
    let media = match compressed {
        Some(media) => {
            std::io::copy(&mut from, &mut hashed)?;
            media
        }
        None => {
            let mut encoder = GzEncoder::new(&mut hashed, Compression::fast());
            std::io::copy(&mut from, &mut encoder)?;
            encoder.finish()?;
            "application/vnd.oci.image.layer.v1.tar+gzip"
        }
    };
    let size = hashed.size;
    Ok((
        media,
        format!("sha256:{}", hashed.digest()),
        size,
        to.to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_engine_builds_what_it_may_see_and_hands_it_out() {
        let (dir, tools) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for (path, text) in [
            ("Dockerfile", "FROM scratch\nCOPY . /"),
            (".dockerignore", ".env"),
            (".env", "KEY=canary"),
            ("page", "hello"),
        ] {
            std::fs::write(dir.path().join(path), text).unwrap();
        }
        let missing = OsString::from(tools.path().join("podman"));
        let programs = [missing.clone(), crate::testing::engine(tools.path())];
        let engine = Engine::find(&programs).await.unwrap();
        let ours = tools.path().join("ours");
        let seen = || Context::read(dir.path(), &ours).unwrap().digest().unwrap();
        let scratch = ours.join("containers");
        let stopped = scratch.join("build-Stopped");
        std::fs::create_dir_all(&stopped).unwrap();
        let image = engine.build(dir.path(), &seen(), &ours).await.unwrap();
        assert!(!stopped.exists());

        let [config, layer, again] = image.blobs.as_slice() else {
            panic!("two layers");
        };
        assert_eq!(layer.digest, again.digest);
        let bytes = layer.bytes().unwrap();
        assert_eq!(
            layer.digest,
            format!("sha256:{}", spelter::Artifact::content_digest(&bytes))
        );
        assert_eq!(layer.read(1, 3).unwrap(), bytes[1..4]);
        let mut unpacked = Vec::new();
        flate2::read::GzDecoder::new(&*bytes)
            .read_to_end(&mut unpacked)
            .unwrap();
        let runs: Value = serde_json::from_slice(&config.bytes().unwrap()).unwrap();
        let diff = format!("sha256:{}", spelter::Artifact::content_digest(&unpacked));
        assert_eq!(runs["rootfs"]["diff_ids"][0], diff);
        let files: Vec<_> = tar::Archive::new(&*unpacked)
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().display().to_string())
            .filter(|path| path != "./")
            .collect();
        assert_eq!(files, ["./.dockerignore", "./Dockerfile", "./page"]);

        let calls = std::fs::read_to_string(tools.path().join("calls")).unwrap();
        let name = calls.lines().last().unwrap().rsplit(' ').next().unwrap();
        let place = image.files.as_ref().unwrap().dir.path();
        assert_eq!(name, tag(place));
        let expected = format!(
            "version\n--version\nimage rm --no-prune spelter.invalid/build-stopped\nbuild --platform linux/amd64 --tag {name} --load {0}/context\nsave --output {0}/image.tar {name}\nimage rm --no-prune {name}\n",
            place.display(),
        );
        assert_eq!(calls, expected);

        let before = seen();
        std::fs::write(dir.path().join("Dockerfile"), "RUN false").unwrap();
        for (seen, said) in [
            (before, "changed since they were planned. Plan again"),
            (seen(), "Docker could not build the Dockerfile"),
        ] {
            let failed = engine.build(dir.path(), &seen, &ours).await;
            let failed = failed.err().unwrap().to_string();
            assert!(failed.contains(said), "{failed}");
        }
        let none = Engine::find(&[missing]).await.err().unwrap().to_string();
        assert!(
            none.contains("Install one") && none.contains("Image::rust needs neither"),
            "{none}"
        );
        assert!(layer.bytes().is_ok());
        drop(image);
        let left = std::fs::read_dir(&scratch).unwrap().flatten();
        let left: Vec<_> = left.map(|entry| entry.file_name()).collect();
        assert_eq!(left, ["builds.lock"]);
    }
}
