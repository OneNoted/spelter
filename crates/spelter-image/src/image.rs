use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::OnceLock,
};

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use spelter::{Artifact, Result};

use crate::Architecture;

/// On Linux, [Go](https://github.com/golang/go/blob/go1.25.0/src/crypto/x509/root_linux.go#L7-L15) and [rustls-native-certs](https://docs.rs/rustls-native-certs/0.8.5/src/rustls_native_certs/unix.rs.html#3-9)
/// via [openssl-probe](https://docs.rs/openssl-probe/0.2.2/src/openssl_probe/lib.rs.html#171) look here for system roots.
const CA_BUNDLE: &str = "etc/ssl/certs/ca-certificates.crt";

const PASSWD: &str = "root:x:0:0:root:/root:/sbin/nologin\n\
nobody:x:65534:65534:nobody:/nonexistent:/sbin/nologin\n\
nonroot:x:65532:65532:nonroot:/tmp:/sbin/nologin\n";
const GROUP: &str = "root:x:0:\nnobody:x:65534:\nnonroot:x:65532:\n";

/// One piece of an image, named by its content.
pub struct Blob {
    pub media: &'static str,
    /// Starts with `sha256:`.
    pub digest: String,
    pub size: usize,
    pub content: Content,
}

/// Where the bytes of a [`Blob`] are.
pub enum Content {
    Here(Vec<u8>),
    File(PathBuf),
}

impl Blob {
    pub(crate) fn new(media: &'static str, bytes: Vec<u8>) -> Self {
        Blob {
            media,
            digest: format!("sha256:{}", Artifact::content_digest(&bytes)),
            size: bytes.len(),
            content: Content::Here(bytes),
        }
    }

    /// At most `most` bytes from `start` on.
    pub fn read(&self, start: usize, most: usize) -> Result<Vec<u8>> {
        let end = start.saturating_add(most).min(self.size);
        match &self.content {
            Content::Here(bytes) => Ok(bytes[start..end].to_vec()),
            Content::File(path) => {
                let mut file = std::fs::File::open(path)?;
                file.seek(SeekFrom::Start(start as u64))?;
                let mut bytes = vec![0; end - start];
                file.read_exact(&mut bytes)?;
                Ok(bytes)
            }
        }
    }

    pub fn bytes(&self) -> Result<Vec<u8>> {
        self.read(0, self.size)
    }

    fn descriptor(&self) -> Value {
        json!({"mediaType":self.media,"size":self.size,"digest":self.digest})
    }
}

/// How an image names its executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runs {
    /// What a container is started with are its arguments.
    Entrypoint,
    /// What a container is started with runs in its place.
    Command,
}

/// An image for one architecture.
pub struct Image {
    /// Its configuration, then its layers.
    pub blobs: Vec<Blob>,
    pub manifest: Blob,
    architecture: Architecture,
    #[cfg(feature = "dockerfile")]
    pub(crate) files: Option<crate::engine::Files>,
}

impl Image {
    /// An image that runs `binary`, kept at the absolute path `executable`,
    /// and named there as `runs` says.
    /// The same input gives the same bytes.
    /// `certificates` are PEM certificates it trusts beside Mozilla's.
    pub fn pack(
        binary: &[u8],
        (runs, executable): (Runs, &str),
        certificates: Option<&str>,
        architecture: Architecture,
        compress: bool,
    ) -> Result<Self> {
        let mut layer = tar::Builder::new(Vec::new());
        entry(
            &mut layer,
            executable.trim_start_matches('/'),
            binary,
            0o555,
        )?;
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
        let content = Artifact::content_digest(&layer);
        let runs = match runs {
            Runs::Entrypoint => "Entrypoint",
            Runs::Command => "Cmd",
        };
        let config = json!({
            "architecture":architecture.name(), "os":"linux",
            "config":{runs:[executable],"User":"65532:65532","WorkingDir":"/"},
            "rootfs":{"type":"layers","diff_ids":[format!("sha256:{content}")]}
        });
        let config = Blob::new(
            "application/vnd.oci.image.config.v1+json",
            serde_json::to_vec(&config)?,
        );
        let layer = if compress {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(&layer)?;
            Blob::new(
                "application/vnd.oci.image.layer.v1.tar+gzip",
                encoder.finish()?,
            )
        } else {
            Blob::new("application/vnd.oci.image.layer.v1.tar", layer)
        };
        Self::of(config, vec![layer], architecture)
    }

    pub(crate) fn of(config: Blob, layers: Vec<Blob>, architecture: Architecture) -> Result<Self> {
        let media = "application/vnd.oci.image.manifest.v1+json";
        let described: Vec<_> = layers.iter().map(Blob::descriptor).collect();
        let manifest = json!({
            "schemaVersion":2, "mediaType":media,
            "config":config.descriptor(), "layers":described
        });
        Ok(Image {
            manifest: Blob::new(media, serde_json::to_vec(&manifest)?),
            blobs: std::iter::once(config).chain(layers).collect(),
            architecture,
            #[cfg(feature = "dockerfile")]
            files: None,
        })
    }

    /// The digest that names the image, without `sha256:`.
    pub fn digest(&self) -> &str {
        &self.manifest.digest["sha256:".len()..]
    }

    /// A Dockerfile that makes this image of its layer, kept beside it as
    /// `layer`.
    pub fn dockerfile(&self, layer: &str) -> Result<String> {
        let config: Value = serde_json::from_slice(&self.blobs[0].bytes()?)?;
        let run = &config["config"];
        let user = run["User"].as_str().unwrap_or_default();
        let runs = match run.get("Cmd") {
            Some(command) => format!("CMD {command}"),
            None => format!("ENTRYPOINT {}", run["Entrypoint"]),
        };
        Ok(format!(
            "FROM scratch\nADD {layer} /\nUSER {user}\nWORKDIR /\n{runs}\n"
        ))
    }

    /// The image as an [OCI layout](https://github.com/opencontainers/image-spec/blob/v1.1.1/image-layout.md) in one tar archive, known by each of
    /// `names`.
    pub fn archive(&self, names: &[String]) -> Result<Vec<u8>> {
        let mut archive = tar::Builder::new(Vec::new());
        for blob in self.blobs.iter().chain([&self.manifest]) {
            let path = format!("blobs/sha256/{}", &blob.digest["sha256:".len()..]);
            entry(&mut archive, &path, &blob.bytes()?, 0o644)?;
        }
        let manifests = names.iter().map(|name| {
            let mut manifest = self.manifest.descriptor();
            manifest["annotations"] =
                json!({"io.containerd.image.name":name,"org.opencontainers.image.ref.name":name});
            manifest["platform"] = json!({"os":"linux","architecture":self.architecture.name()});
            manifest
        });
        let index = json!({"schemaVersion":2,"manifests":manifests.collect::<Vec<_>>()});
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
        Ok(archive.into_inner()?)
    }
}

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

fn directory<W: Write>(archive: &mut tar::Builder<W>, name: &str, mode: u32) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(mode);
    header.set_size(0);
    header.set_cksum();
    archive.append_data(&mut header, name, std::io::empty())?;
    Ok(())
}

fn ca_bundle(extra: Option<&str>) -> String {
    static MOZILLA: OnceLock<String> = OnceLock::new();
    let base = MOZILLA.get_or_init(|| {
        use base64::Engine;
        let mut pem = String::new();
        for certificate in webpki_root_certs::TLS_SERVER_ROOT_CERTS {
            let encoded = base64::engine::general_purpose::STANDARD.encode(certificate.as_ref());
            pem.push_str("-----BEGIN CERTIFICATE-----\n");
            for line in encoded.as_bytes().chunks(64) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(image: &Image) -> Vec<(String, u32, Vec<u8>)> {
        use std::io::Read;
        let bytes = image.blobs[1].bytes().unwrap();
        let mut layer = tar::Archive::new(bytes.as_slice());
        let entries = layer.entries().unwrap().map(|entry| {
            let mut entry = entry.unwrap();
            let mut contents = Vec::new();
            entry.read_to_end(&mut contents).unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            (path, entry.header().mode().unwrap(), contents)
        });
        entries.collect()
    }

    #[test]
    fn the_image_has_system_roots_users_and_a_tmp_directory() {
        let plain = Image::pack(
            b"binary",
            (Runs::Entrypoint, "/app"),
            None,
            Architecture::Amd64,
            false,
        )
        .unwrap();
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
        let trusted = Image::pack(
            b"binary",
            (Runs::Entrypoint, "/app"),
            Some(private),
            Architecture::Amd64,
            false,
        )
        .unwrap();
        let again = Image::pack(
            b"binary",
            (Runs::Entrypoint, "/app"),
            Some(private),
            Architecture::Amd64,
            false,
        )
        .unwrap();
        assert_eq!(trusted.digest(), again.digest());
        assert_ne!(trusted.digest(), plain.digest());
        let bundle = String::from_utf8(find(&layer(&trusted), CA_BUNDLE).2).unwrap();
        assert!(bundle.ends_with(private));
    }

    #[test]
    fn deterministic_and_bound_to_binary_and_platform() {
        let a = Image::pack(
            b"binary",
            (Runs::Entrypoint, "/app"),
            None,
            Architecture::Amd64,
            false,
        )
        .unwrap();
        let same = Image::pack(
            b"binary",
            (Runs::Entrypoint, "/app"),
            None,
            Architecture::Amd64,
            false,
        )
        .unwrap();
        assert_eq!(a.archive(&[]).unwrap(), same.archive(&[]).unwrap());
        assert_ne!(
            a.digest(),
            Image::pack(
                b"change",
                (Runs::Entrypoint, "/app"),
                None,
                Architecture::Amd64,
                false
            )
            .unwrap()
            .digest()
        );
        assert_ne!(
            a.digest(),
            Image::pack(
                b"binary",
                (Runs::Entrypoint, "/app"),
                None,
                Architecture::Arm64,
                false
            )
            .unwrap()
            .digest()
        );
    }
}
