#[cfg(not(spelter_function))]
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use std::{path::PathBuf, time::Duration};

#[cfg(not(spelter_function))]
use kube::{
    Api, Client, Config,
    api::{ApiResource, DynamicObject},
    config::{KubeConfigOptions, Kubeconfig},
    core::GroupVersionKind,
    discovery::{Scope, pinned_kind},
};
#[cfg(not(spelter_function))]
use spelter::{Error, Result, ResultExt, bail};
#[cfg(not(spelter_function))]
use tokio::sync::OnceCell;

#[cfg(not(spelter_function))]
use crate::{kind::Kind, manifest::Manifest};

#[cfg(not(spelter_function))]
spelter::contribute!(spelter::AuthProvider {
    name: "kubernetes",
    environment: &["KUBECONFIG", "SPELTER_KUBE_CONTEXT", "SPELTER_PROFILE"],
    setup: "Check --profile or SPELTER_KUBE_CONTEXT in your kubeconfig and permission to create SelfSubjectReviews.",
    status: || Box::pin(async { Kubernetes::default().identity().await }),
    profiles: Some(|| Ok(spelter::AuthProfiles {
        selected: spelter::profile_for("SPELTER_KUBE_CONTEXT"),
        names: Kubeconfig::read()?
            .contexts
            .into_iter()
            .map(|context| context.name)
            .collect(),
    })),
    login: None,
});

#[cfg(not(spelter_function))]
pub(crate) type PassCache<T> = Mutex<(u64, BTreeMap<String, Arc<OnceCell<T>>>)>;

#[cfg(not(spelter_function))]
pub(crate) async fn per_pass<T: Clone>(
    cache: &PassCache<T>,
    key: &str,
    read: impl Future<Output = Result<T>>,
) -> Result<T> {
    let pass = spelter::pass_id().unwrap_or_default();
    let cell = {
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.0 != pass {
            *cache = (pass, BTreeMap::new());
        }
        cache.1.entry(key.to_owned()).or_default().clone()
    };
    let found = cell.get_or_try_init(|| read).await.cloned();
    if pass == 0 {
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache
            .1
            .get(key)
            .is_some_and(|held| Arc::ptr_eq(held, &cell))
        {
            cache.1.remove(key);
        }
    }
    found
}

#[cfg(not(spelter_function))]
pub(crate) struct Session {
    pub destination: String,
    pub(crate) client: Client,
    requests: Arc<std::sync::atomic::AtomicU64>,
    discovery: PassCache<Arc<BTreeMap<String, (ApiResource, bool)>>>,
    namespaces: PassCache<bool>,
    pub(crate) listings: PassCache<Arc<crate::cascade::Listing>>,
    kind_cluster: OnceCell<(Kind, String)>,
    kind_nodes: OnceCell<Vec<String>>,
    node_architectures: OnceCell<Vec<String>>,
}

/// A lazy client. Select a [context](https://kubernetes.io/docs/concepts/configuration/organize-cluster-access-kubeconfig/#context) explicitly. Its name identifies
/// a set of access parameters and can be reused for a different cluster.
///
/// A program built to run in a pod names this type and never connects.
#[derive(Clone)]
pub struct Kubernetes {
    context: Option<String>,
    path: Option<PathBuf>,
    #[cfg(not(spelter_function))]
    session: Arc<OnceCell<Session>>,
    pub(crate) timeout: Duration,
    #[cfg(not(spelter_function))]
    pub(crate) dev_kind: Option<Kind>,
}

impl Default for Kubernetes {
    fn default() -> Self {
        Self {
            context: None,
            path: None,
            #[cfg(not(spelter_function))]
            session: Arc::default(),
            timeout: Duration::from_secs(180),
            #[cfg(not(spelter_function))]
            dev_kind: None,
        }
    }
}

impl Kubernetes {
    /// Select a context from the standard kubeconfig search path.
    pub fn context(name: impl Into<String>) -> Self {
        Self {
            context: Some(name.into()),
            ..Self::default()
        }
    }

    /// Use just this file, regardless of KUBECONFIG or the current context.
    pub fn from_kubeconfig(path: impl Into<PathBuf>, context: impl Into<String>) -> Self {
        Self {
            path: Some(path.into()),
            ..Self::context(context)
        }
    }

    /// Bound rollout and deletion waits. The default is three minutes.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[cfg(not(spelter_function))]
impl Kubernetes {
    pub(crate) fn selected(&self) -> Result<String> {
        self.context.clone()
            .or_else(|| spelter::profile_for("SPELTER_KUBE_CONTEXT"))
            .filter(|context| !context.trim().is_empty())
            .ok_or_else(|| Error::invalid("select a Kubernetes context with SPELTER_KUBE_CONTEXT, --profile or Kubernetes::context"))
    }

    /// Ask the API server which principal it authenticated and report the
    /// same endpoint and trust roots pinned by saved plans. The review
    /// object is virtual. Kubernetes does not store it.
    /// <https://kubernetes.io/docs/reference/access-authn-authz/authentication/#self-subject-review-http-api>
    pub async fn identity(&self) -> Result<spelter::AuthIdentity> {
        use k8s_openapi::api::authentication::v1::SelfSubjectReview;
        let session = self.session().await?;
        let reviews = Api::<SelfSubjectReview>::all(session.client.clone());
        let reply = reviews
            .create(&Default::default(), &Default::default())
            .await?;
        let principal = reply
            .status
            .and_then(|status| status.user_info)
            .and_then(|user| user.username)
            .filter(|name| !name.is_empty() && name != "system:anonymous")
            .ok_or_else(|| Error::invalid("the API server did not verify a user"))?;
        Ok(spelter::AuthIdentity {
            principal,
            destination: Some(session.destination.clone()),
        })
    }

    pub(crate) async fn session(&self) -> Result<&Session> {
        self.session
            .get_or_try_init(|| async {
                let context = self.selected()?;
                let config = match &self.path {
                    Some(path) => Kubeconfig::read_from(path)?,
                    None => Kubeconfig::read()?,
                };
                let options = KubeConfigOptions {
                    context: Some(context.clone()),
                    ..Default::default()
                };
                let mut config = Config::from_custom_kubeconfig(config, &options)
                    .await
                    .with_context(|| format!("opening Kubernetes context {context}"))?;
                let destination = Self::endpoint(&config)?;
                let requests = Arc::new(std::sync::atomic::AtomicU64::new(0));
                config.default_retry = false;
                let client = kube::client::ClientBuilder::try_from(config)?
                    .with_layer(&Counted(requests.clone()))
                    .build();
                Ok(Session {
                    destination,
                    client,
                    requests,
                    discovery: Mutex::default(),
                    namespaces: Mutex::default(),
                    listings: Mutex::default(),
                    kind_cluster: OnceCell::new(),
                    kind_nodes: OnceCell::new(),
                    node_architectures: OnceCell::new(),
                })
            })
            .await
    }

    #[doc(hidden)]
    pub async fn requests(&self) -> Result<u64> {
        Ok(self
            .session()
            .await?
            .requests
            .load(std::sync::atomic::Ordering::Relaxed))
    }

    fn endpoint(config: &Config) -> Result<String> {
        if config.accept_invalid_certs || config.cluster_url.scheme_str() != Some("https") {
            bail!("Kubernetes requires a verified HTTPS endpoint");
        }
        let origin = config
            .cluster_url
            .authority()
            .ok_or_else(|| Error::invalid("missing Kubernetes API host"))?;
        if origin.as_str().contains('@') || config.cluster_url.query().is_some() {
            bail!("Kubernetes endpoint cannot contain credentials or query parameters");
        }
        let fingerprint = crate::sha(&serde_json::to_vec(&(
            &config.root_cert,
            &config.tls_server_name,
        ))?);
        let destination = format!(
            "kubernetes://{}{}#{}",
            origin,
            config.cluster_url.path().trim_end_matches('/'),
            fingerprint
        );
        Ok(destination)
    }

    pub(crate) async fn kind_cluster(&self) -> Result<(Kind, String)> {
        let session = self.session().await?;
        session
            .kind_cluster
            .get_or_try_init(|| async {
                let context = self.selected()?;
                let name = context
                    .strip_prefix("kind-")
                    .filter(|name| {
                        !name.is_empty()
                            && name
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    })
                    .ok_or_else(|| {
                        Error::invalid(
                            "Rust images outside kind need a registry. Set SPELTER_KUBE_REPOSITORY or use RustImage::repository",
                        )
                    })?;
                let kind = self.kind()?;
                let result = kind
                    .command()
                    .args(["get", "kubeconfig", "--name", name])
                    .output()
                    .await
                    .context("getting local kind configuration")?;
                if !result.status.success() {
                    bail!("kind could not locate cluster {name}");
                }
                let file = Kubeconfig::from_yaml(std::str::from_utf8(&result.stdout)?)?;
                let config =
                    Config::from_custom_kubeconfig(file, &KubeConfigOptions::default()).await?;
                if Self::endpoint(&config)? != session.destination {
                    bail!(
                        "kind cluster {name} and Kubernetes context {context} identify different destinations"
                    );
                }
                Ok((kind, name.into()))
            })
            .await
            .cloned()
    }

    pub(crate) async fn kind_nodes(&self) -> Result<(Kind, String, Vec<String>)> {
        let (kind, name) = self.kind_cluster().await?;
        let session = self.session().await?;
        let nodes = session
            .kind_nodes
            .get_or_try_init(|| async {
                let nodes = kind
                    .command()
                    .args(["get", "nodes", "--name", &name])
                    .output()
                    .await?;
                if !nodes.status.success() || nodes.stdout.is_empty() {
                    bail!("could not list nodes in kind cluster {name}");
                }
                let mut list = Vec::new();
                for node in std::str::from_utf8(&nodes.stdout)?.lines() {
                    if !node.starts_with(&format!("{name}-")) {
                        bail!("unexpected kind node {node}");
                    }
                    list.push(node.to_owned());
                }
                Ok(list)
            })
            .await?
            .clone();
        Ok((kind, name, nodes))
    }

    pub(crate) async fn api(&self, manifest: &Manifest) -> Result<Api<DynamicObject>> {
        let session = self.session().await?;
        let (group, version) = manifest.group_version();
        let kinds = per_pass(&session.discovery, manifest.version(), async {
            let list = if group.is_empty() {
                session.client.list_core_api_resources(version).await
            } else {
                session
                    .client
                    .list_api_group_resources(manifest.version())
                    .await
            }
            .with_context(|| format!("discovering {} {}", manifest.version(), manifest.kind()))?;
            Ok(Arc::new(
                list.resources
                    .into_iter()
                    .filter(|res| !res.name.contains('/'))
                    .map(|res| {
                        let gvk = GroupVersionKind::gvk(group, version, &res.kind);
                        let api = ApiResource::from_gvk_with_plural(&gvk, &res.name);
                        (res.kind, (api, res.namespaced))
                    })
                    .collect(),
            ))
        })
        .await?;
        let (resource, namespaced) = match kinds.get(manifest.kind()) {
            Some(entry) => entry.clone(),
            None => {
                let gvk = GroupVersionKind::gvk(group, version, manifest.kind());
                let (resource, capabilities) =
                    pinned_kind(&session.client, &gvk).await.with_context(|| {
                        format!("discovering {} {}", manifest.version(), manifest.kind())
                    })?;
                (resource, capabilities.scope == Scope::Namespaced)
            }
        };
        match (manifest.namespace(), namespaced) {
            (Some(ns), true) => Ok(Api::namespaced_with(session.client.clone(), ns, &resource)),
            (None, false) => Ok(Api::all_with(session.client.clone(), &resource)),
            (None, true) => bail!("{} needs an explicit namespace", manifest.key()),
            (Some(_), false) => bail!("{} is cluster scoped", manifest.key()),
        }
    }
}

#[cfg(not(spelter_function))]
impl Kubernetes {
    pub(crate) async fn definition_present(&self, props: &crate::ObjectProps) -> Result<bool> {
        use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
        let Some(name) = &props.definition else {
            return Ok(true);
        };
        let api = Api::<CustomResourceDefinition>::all(self.session().await?.client.clone());
        Ok(api.get_opt(name).await?.is_some())
    }
    pub(crate) async fn node_architectures(&self) -> Result<Vec<String>> {
        let session = self.session().await?;
        session
            .node_architectures
            .get_or_try_init(|| async {
                let api = Api::<k8s_openapi::api::core::v1::Node>::all(session.client.clone());
                Ok(api
                    .list(&Default::default())
                    .await
                    .context("listing the cluster's nodes to choose the image architecture")?
                    .into_iter()
                    .filter_map(|node| Some(node.status?.node_info?.architecture))
                    .collect())
            })
            .await
            .cloned()
    }

    pub(crate) async fn namespace_exists(&self, name: &str) -> Result<bool> {
        let session = self.session().await?;
        let api = Api::<k8s_openapi::api::core::v1::Namespace>::all(session.client.clone());
        per_pass(&session.namespaces, name, async {
            Ok(api.get_opt(name).await?.is_some())
        })
        .await
    }
}

#[cfg(not(spelter_function))]
struct Counted(Arc<std::sync::atomic::AtomicU64>);

#[cfg(not(spelter_function))]
impl<S> tower::Layer<S> for Counted {
    type Service = Counting<S>;

    fn layer(&self, inner: S) -> Counting<S> {
        Counting(inner, self.0.clone())
    }
}

#[cfg(not(spelter_function))]
#[derive(Clone)]
struct Counting<S>(S, Arc<std::sync::atomic::AtomicU64>);

#[cfg(not(spelter_function))]
impl<S: tower::Service<R>, R> tower::Service<R> for Counting<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(
        &mut self,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), S::Error>> {
        self.0.poll_ready(context)
    }

    fn call(&mut self, request: R) -> S::Future {
        self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.0.call(request)
    }
}

#[cfg(test)]
#[tokio::test]
async fn outside_a_pass_a_kind_is_discovered_from_the_cluster_as_it_is_now() {
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    for plural in ["olditems", "newitems"] {
        Mock::given(path("/apis/probe.example/v1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "kind":"APIResourceList","apiVersion":"v1","groupVersion":"probe.example/v1",
                "resources":[
                    {"name":"others","singularName":"other","namespaced":false,"kind":"Other","verbs":["get"]},
                    {"name":plural,"singularName":"item","namespaced":false,"kind":"Item","verbs":["get"]}
                ]
            }))).up_to_n_times(1).mount(&server).await;
    }
    let kube = Kubernetes::default();
    let client = Client::try_from(Config::new(server.uri().parse().unwrap())).unwrap();
    kube.session
        .set(Session {
            destination: "mock".into(),
            client: client.clone(),
            requests: Arc::default(),
            discovery: Mutex::default(),
            namespaces: Mutex::default(),
            listings: Mutex::default(),
            kind_cluster: OnceCell::new(),
            kind_nodes: OnceCell::new(),
            node_architectures: OnceCell::new(),
        })
        .ok()
        .unwrap();
    let manifest = |kind| {
        Manifest::try_from(
            json!({"apiVersion":"probe.example/v1","kind":kind,"metadata":{"name":"x"}}),
        )
        .unwrap()
    };
    kube.api(&manifest("Other")).await.unwrap();
    let api = kube.api(&manifest("Item")).await.unwrap();
    assert!(api.resource_url().ends_with("/newitems"));
}

#[cfg(test)]
#[tokio::test]
async fn outside_a_pass_only_a_read_still_in_flight_is_shared() {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    let cache = PassCache::<u32>::default();
    let reads = AtomicU32::new(0);
    let read = || async {
        let count = reads.fetch_add(1, Relaxed) + 1;
        tokio::task::yield_now().await;
        Ok(count)
    };
    let (first, second) = tokio::join!(
        per_pass(&cache, "shop", read()),
        per_pass(&cache, "shop", read())
    );
    assert_eq!((first.unwrap(), second.unwrap()), (1, 1));
    assert_eq!(per_pass(&cache, "shop", read()).await.unwrap(), 2);
}
