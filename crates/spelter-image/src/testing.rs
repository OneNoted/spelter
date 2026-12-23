//! A registry for tests. It checks that each upload arrives whole and in
//! order, and that an image comes after what it is made of.

use std::collections::BTreeMap;

use base64::Engine;
use spelter::Artifact;
use wiremock::{Request, ResponseTemplate};

#[derive(Default)]
pub struct StandIn {
    /// By digest.
    pub blobs: BTreeMap<String, Vec<u8>>,
    /// By repository, then tag, to the digest.
    pub tags: BTreeMap<String, BTreeMap<String, String>>,
    pub patches: usize,
    manifests: BTreeMap<String, Vec<String>>,
    open: Vec<Vec<u8>>,
}

impl StandIn {
    pub const USERNAME: &str = "v1";
    pub const PASSWORD: &str = "canary-registry-password";
    /// The most it takes in one request.
    pub const CHUNK: usize = 50_000;
    /// The most tags it lists in one answer.
    pub const PAGE: usize = 50;

    pub fn uploads(&self) -> usize {
        self.open.len()
    }

    /// Whether `repository` has the image `digest`.
    pub fn holds(&self, repository: &str, digest: &str) -> bool {
        let held = self.manifests.get(repository);
        held.is_some_and(|held| held.iter().any(|one| one == digest))
    }

    pub fn answer(&mut self, request: &Request) -> ResponseTemplate {
        let signed = format!("{}:{}", Self::USERNAME, Self::PASSWORD);
        let signed = base64::engine::general_purpose::STANDARD.encode(signed);
        if request.headers["authorization"] != format!("Basic {signed}") {
            return ResponseTemplate::new(401).set_body_string("who are you?");
        }
        let path = request.url.path().strip_prefix("/v2/").unwrap();
        let (repository, what, rest) = ["/blobs/uploads/", "/blobs/", "/manifests/", "/tags/"]
            .iter()
            .find_map(|what| {
                let (repository, rest) = path.split_once(what)?;
                Some((repository.to_owned(), *what, rest))
            })
            .unwrap();
        let session = |upload: usize, received: usize| {
            let at = format!("/v2/{repository}/blobs/uploads/{upload}?received={received}");
            ResponseTemplate::new(202).insert_header("location", at)
        };
        let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
        match (request.method.as_str(), what) {
            ("HEAD", "/blobs/") => ResponseTemplate::new(if self.blobs.contains_key(rest) {
                200
            } else {
                404
            }),
            ("HEAD", "/manifests/") => {
                let held = self.holds(&repository, rest);
                ResponseTemplate::new(if held { 200 } else { 404 })
            }
            ("POST", "/blobs/uploads/") => {
                self.open.push(Vec::new());
                session(self.open.len() - 1, 0)
                    .insert_header("oci-chunk-max-length", Self::CHUNK.to_string())
            }
            ("PATCH", "/blobs/uploads/") => {
                let upload: usize = rest.parse().unwrap();
                let received = &mut self.open[upload];
                let start = received.len();
                received.extend(&request.body);
                let range = format!("{start}-{}", received.len() - 1);
                assert!(request.body.len() <= Self::CHUNK);
                assert_eq!(request.headers["content-range"], range);
                assert_eq!(query["received"], start.to_string());
                self.patches += 1;
                session(upload, self.open[upload].len())
            }
            ("PUT", "/blobs/uploads/") => {
                let received = self.open[rest.parse::<usize>().unwrap()].clone();
                let digest = format!("sha256:{}", Artifact::content_digest(&received));
                assert_eq!(query["received"], received.len().to_string());
                assert_eq!(query["digest"], digest);
                self.blobs.insert(digest, received);
                ResponseTemplate::new(201)
            }
            ("PUT", "/manifests/") => {
                let manifest: serde_json::Value = request.body_json().unwrap();
                assert_eq!(
                    request.headers["content-type"],
                    manifest["mediaType"].as_str().unwrap()
                );
                let layers = manifest["layers"].as_array().unwrap();
                for blob in layers.iter().chain([&manifest["config"]]) {
                    assert!(self.blobs.contains_key(blob["digest"].as_str().unwrap()));
                }
                let digest = format!("sha256:{}", Artifact::content_digest(&request.body));
                let tags = self.tags.entry(repository.clone()).or_default();
                tags.insert(rest.to_owned(), digest.clone());
                self.manifests.entry(repository).or_default().push(digest);
                ResponseTemplate::new(201)
            }
            ("DELETE", "/manifests/") => {
                let held = self.manifests.entry(repository.clone()).or_default();
                let before = held.len();
                held.retain(|digest| digest != rest);
                let gone = held.len() < before;
                let tags = self.tags.entry(repository).or_default();
                let gone = tags.remove(rest).is_some() || gone;
                ResponseTemplate::new(if gone { 204 } else { 404 })
            }
            ("GET", "/tags/") => match self.tags.get(&repository) {
                Some(tags) => {
                    let after = query.get("last").map_or("", String::as_str);
                    let mut left = tags.keys().filter(|tag| tag.as_str() > after);
                    let page: Vec<_> = left.by_ref().take(Self::PAGE).collect();
                    let answer = ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"name": repository, "tags": page}));
                    match (page.last(), left.next()) {
                        (Some(last), Some(_)) => {
                            let list = format!("/v2/{repository}/tags/list");
                            let links = format!(
                                "<{list}>; rel=\"first\"; title=\"no; rel=next\", <{list}?last={last}>; rel=\"next\", <{list}>; rel=\"up\""
                            );
                            answer.insert_header("link", links)
                        }
                        _ => answer,
                    }
                }
                None => ResponseTemplate::new(404),
            },
            (method, _) => panic!("unexpected {method} {path}"),
        }
    }
}

/// Writes a stand-in for Docker into `dir` and gives its path. It answers as
/// Docker does, makes a layer of whatever it is given to build, twice as Docker
/// before 25 does, and keeps the arguments of each call in `calls` beside it, and the files of each build in
/// `seen`.
#[cfg(feature = "dockerfile")]
pub fn engine(dir: &std::path::Path) -> std::ffi::OsString {
    let docker = dir.join("docker");
    program(&docker, ENGINE);
    docker.into()
}

/// Writes a program that can be started at once. A shell writes it, since a file
/// this process has open for writing is also open in what another thread starts
/// meanwhile, and Linux then [refuses to run it](https://man7.org/linux/man-pages/man2/execve.2.html).
#[cfg(unix)]
pub fn program(path: &std::path::Path, text: &str) {
    use std::io::Write;
    let mut shell = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = shell.stdin.take().unwrap();
    input.write_all(text.as_bytes()).unwrap();
    drop(input);
    assert!(shell.wait().unwrap().success());
}

#[cfg(feature = "dockerfile")]
const ENGINE: &str = r#"#!/bin/sh
set -e
here=$(dirname "$0")
echo "$@" >> "$here/calls"
for last; do :; done
case "$1" in
  version) echo "Server: Podman Engine, which Docker can talk to" ;;
  --version) echo "Docker version 29, a stand-in" ;;
  build)
    if grep -q "RUN false" "$last/Dockerfile"; then echo "RUN false: exit 1" >&2; exit 1; fi
    (cd "$last" && find . -type f | sort) >> "$here/seen"
    mkdir -p "$here/image/one" "$here/image/two"
    tar --sort=name --mtime=@0 -cf "$here/image/one/layer.tar" -C "$last" .
    ln -sf ../one/layer.tar "$here/image/two/layer.tar"
    layer=$(sha256sum "$here/image/one/layer.tar" | cut -d" " -f1)
    echo "{\"os\":\"linux\",\"architecture\":\"amd64\",\"config\":{},\"rootfs\":{\"type\":\"layers\",\"diff_ids\":[\"sha256:$layer\",\"sha256:$layer\"]}}" > "$here/image/config.json"
    echo "[{\"Config\":\"config.json\",\"RepoTags\":[],\"Layers\":[\"one/layer.tar\",\"two/layer.tar\"]}]" > "$here/image/manifest.json"
    ;;
  save) tar -cf "$3" -C "$here/image" one/layer.tar two/layer.tar config.json manifest.json ;;
esac
"#;
