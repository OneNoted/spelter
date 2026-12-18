//! What Kubernetes deletes along with an object, read from the cluster.
//! Only a report: the engine decides what a plan may delete.
//!
//! - A namespace takes everything in it, owned or not.
//! - A namespaced object takes every object in its namespace whose owner
//!   references lead to it, of every kind that can be listed, through any
//!   number of links.
//! - A definition takes its custom resources everywhere, and what they
//!   take.
//! - Any other cluster-scoped object takes nothing: Spelter deletes it
//!   with `propagationPolicy: Orphan`. What names it as owner can be in
//!   any namespace, and a plan does not read them all.
//! - A claim that goes takes its volume when the volume's reclaim policy
//!   is Delete.
//!
//! What a controller makes for a workload by itself, and what Kubernetes
//! puts in every namespace, is not named; see [`UNNAMED`]. Only a claim,
//! and the volume it takes, holds data. A kind whose list is forbidden,
//! and an API group whose discovery is stale, could not be looked into.
//!
//! An object with several owners is named with each of them, though
//! Kubernetes deletes it only once the last goes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use futures_util::future::{BoxFuture, FutureExt, Shared, join_all};
use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::{
    Api, Client,
    api::{ApiResource, DynamicObject, ListParams},
};
use spelter::{Contents, Error, Inside, Result, Unseen};

use crate::manifest::{holds, key};
use crate::object::classify;
use crate::{Kubernetes, ObjectAttrs, ObjectProps};

/// What is not named when it goes, and why.
#[derive(Debug)]
pub(crate) struct Unnamed {
    /// Its API group. `*` as the kind takes the whole group.
    group: &'static str,
    kind: &'static str,
    when: When,
    /// Why nobody would miss it.
    #[allow(dead_code)]
    why: &'static str,
}

/// Which objects of a kind are not named.
#[derive(Debug, PartialEq, Eq)]
enum When {
    /// Every one. The kind is not even listed: nothing of it owns another.
    Always,
    /// The one of this name that Kubernetes puts in every namespace.
    Named(&'static str),
    /// One that a controller made and owns, which it would make again.
    Controlled,
    /// A claim that a pod's generic ephemeral volume made: its controller
    /// is the pod, and its name is the pod's and the volume's.
    Ephemeral,
}

/// What goes with a deletion and is not named. It trims noise and decides
/// nothing else: what is not here is named, or refused if it holds data.
pub(crate) static UNNAMED: &[Unnamed] = &[
    Unnamed {
        group: "",
        kind: "Event",
        when: When::Always,
        why: "what happened, as every controller records it; events expire by themselves",
    },
    Unnamed {
        group: "events.k8s.io",
        kind: "Event",
        when: When::Always,
        why: "what happened, as every controller records it; events expire by themselves",
    },
    Unnamed {
        group: "",
        kind: "Endpoints",
        when: When::Always,
        why: "the endpoints controller writes them for every Service",
    },
    Unnamed {
        group: "discovery.k8s.io",
        kind: "EndpointSlice",
        when: When::Always,
        why: "the endpoint slice controller writes them for every Service",
    },
    Unnamed {
        group: "coordination.k8s.io",
        kind: "Lease",
        when: When::Always,
        why: "leader election and heartbeats, renewed by whoever holds them",
    },
    Unnamed {
        group: "apps",
        kind: "ControllerRevision",
        when: When::Always,
        why: "the revisions a StatefulSet or a DaemonSet keeps of its template",
    },
    Unnamed {
        group: "metrics.k8s.io",
        kind: "*",
        when: When::Always,
        why: "usage the metrics server reports: views of pods and nodes, not objects",
    },
    Unnamed {
        group: "",
        kind: "ServiceAccount",
        when: When::Named("default"),
        why: "the service account Kubernetes gives every namespace",
    },
    Unnamed {
        group: "",
        kind: "ConfigMap",
        when: When::Named("kube-root-ca.crt"),
        why: "the cluster's certificate authority, which Kubernetes publishes into every namespace",
    },
    Unnamed {
        group: "",
        kind: "Pod",
        when: When::Controlled,
        why: "a controller makes its pods from a template, and makes them again",
    },
    Unnamed {
        group: "apps",
        kind: "ReplicaSet",
        when: When::Controlled,
        why: "a Deployment's revisions, which it makes and scales by itself",
    },
    Unnamed {
        group: "batch",
        kind: "Job",
        when: When::Controlled,
        why: "a CronJob's runs, which it makes on its schedule",
    },
    Unnamed {
        group: "",
        kind: "PersistentVolumeClaim",
        when: When::Ephemeral,
        why: "a generic ephemeral volume: scratch by definition, made for its pod and deleted with it, as a rollout does",
    },
];

impl Unnamed {
    fn kind_is(&self, group: &str, kind: &str) -> bool {
        self.group == group && (self.kind == kind || self.kind == "*")
    }
}

/// Whether objects of this kind are listed at all.
fn listed(group: &str, kind: &str) -> bool {
    !UNNAMED
        .iter()
        .any(|row| row.when == When::Always && row.kind_is(group, kind))
}

/// The row that leaves this object unnamed, if one does.
fn unnamed(group: &str, kind: &str, meta: &ObjectMeta) -> Option<&'static Unnamed> {
    let name = meta.name.as_deref().unwrap_or_default();
    let controller = meta
        .owner_references
        .iter()
        .flatten()
        .find(|owner| owner.controller == Some(true));
    UNNAMED.iter().find(|row| {
        row.kind_is(group, kind)
            && match row.when {
                When::Always => true,
                When::Named(only) => name == only,
                When::Controlled => controller.is_some(),
                When::Ephemeral => controller.is_some_and(|pod| {
                    pod.kind == "Pod"
                        && pod.api_version == "v1"
                        && name.starts_with(&format!("{}-", pod.name))
                }),
            }
    })
}

/// A kind's resource as a person reads it: `widgets.probe.example`, or
/// `configmaps` in the core group.
fn resource_name(resource: &ApiResource) -> String {
    if resource.group.is_empty() {
        resource.plural.clone()
    } else {
        format!("{}.{}", resource.plural, resource.group)
    }
}

/// A kind of object, plural, as a person reads it: "the Widget objects
/// (widgets.probe.example)".
fn objects_of(resource: &ApiResource) -> String {
    format!(
        "the {} objects ({})",
        resource.kind,
        resource_name(resource)
    )
}

/// What a forbidden read could not see, or the error a failed read is.
fn refused(error: kube::Error, what: String) -> std::result::Result<Unseen, Error> {
    match &error {
        kube::Error::Api(status) if status.code == 403 => Ok(Unseen {
            what,
            why: "this identity may not list them".into(),
        }),
        _ => Err(classify(error)),
    }
}

/// One object found in a namespace.
#[derive(Clone, Debug)]
struct Listed {
    group: String,
    kind: String,
    address: String,
    uid: String,
    /// The UIDs of its owners.
    owners: Vec<String>,
    /// Not named when it goes; what it takes still is.
    unnamed: bool,
    /// A claim's volume, by name.
    volume: Option<String>,
}

/// One read of a namespace: everything in it that is listed, in the same
/// order every time, and what could not be looked into.
#[derive(Debug, Default)]
pub(crate) struct Namespaced {
    objects: Vec<Listed>,
    unseen: Vec<Unseen>,
}

/// A read of a namespace that every deletion in it asked about at the same
/// time shares, once it has started.
type Read = Shared<BoxFuture<'static, Arc<Result<Namespaced>>>>;

/// Reads in flight, by namespace. A read leaves once it is done, so the
/// next question reads the cluster again: the check just before a
/// deletion sees what is there then.
pub(crate) type Reads = Arc<Mutex<HashMap<String, Read>>>;

/// The kinds the API server serves, as one read of a namespace needs them:
/// every namespaced kind that can be listed, and what could not be
/// discovered.
async fn discover(client: &Client) -> Result<(Vec<ApiResource>, Vec<Unseen>)> {
    let (apis, core) = tokio::join!(
        client.list_api_groups_aggregated(),
        client.list_core_api_versions_aggregated()
    );
    let (Ok(apis), Ok(core)) = (apis, core) else {
        return discover_by_group(client).await;
    };
    let mut kinds = BTreeMap::new();
    let mut unseen = Vec::new();
    for group in core.items.into_iter().chain(apis.items) {
        let name = group
            .metadata
            .as_ref()
            .and_then(|meta| meta.name.clone())
            .unwrap_or_default();
        for version in group.versions {
            let number = version.version.unwrap_or_default();
            if version.freshness.as_deref() == Some("Stale") {
                unseen.push(stale(&name, &number));
                continue;
            }
            for resource in version.resources {
                let (Some(plural), Some(kind)) = (
                    resource.resource,
                    resource.response_kind.and_then(|kind| kind.kind),
                ) else {
                    continue;
                };
                if resource.scope.as_deref() != Some("Namespaced")
                    || !resource.verbs.iter().any(|verb| verb == "list")
                {
                    continue;
                }
                kinds
                    .entry((name.clone(), kind.clone()))
                    .or_insert_with(|| ApiResource {
                        group: name.clone(),
                        version: number.clone(),
                        api_version: api_version(&name, &number),
                        kind,
                        plural,
                    });
            }
        }
    }
    Ok((kinds.into_values().collect(), unseen))
}

/// Discovery one group at a time, for an API server that does not serve
/// it aggregated. A group version whose service is not available answers
/// 503, and could not be looked into.
async fn discover_by_group(client: &Client) -> Result<(Vec<ApiResource>, Vec<Unseen>)> {
    let mut versions = Vec::new();
    for version in client.list_core_api_versions().await?.versions {
        versions.push((String::new(), version));
    }
    for group in client.list_api_groups().await?.groups {
        for version in group.versions {
            versions.push((group.name.clone(), version.version));
        }
    }
    let lists = versions.iter().map(|(group, version)| async move {
        if group.is_empty() {
            client.list_core_api_resources(version).await
        } else {
            client
                .list_api_group_resources(&api_version(group, version))
                .await
        }
    });
    let mut kinds = BTreeMap::new();
    let mut unseen = Vec::new();
    for ((group, version), list) in versions.iter().zip(join_all(lists).await) {
        let list = match list {
            Ok(list) => list,
            Err(kube::Error::Api(status)) if status.code == 503 => {
                unseen.push(stale(group, version));
                continue;
            }
            Err(error) => return Err(classify(error)),
        };
        for resource in list.resources {
            if !resource.namespaced
                || resource.name.contains('/')
                || !resource.verbs.iter().any(|verb| verb == "list")
            {
                continue;
            }
            kinds
                .entry((group.clone(), resource.kind.clone()))
                .or_insert_with(|| ApiResource {
                    group: group.clone(),
                    version: version.clone(),
                    api_version: api_version(group, version),
                    kind: resource.kind,
                    plural: resource.name,
                });
        }
    }
    Ok((kinds.into_values().collect(), unseen))
}

fn api_version(group: &str, version: &str) -> String {
    if group.is_empty() {
        version.to_owned()
    } else {
        format!("{group}/{version}")
    }
}

/// A group version whose API service could not answer: whatever objects
/// it serves could not be looked into.
fn stale(group: &str, version: &str) -> Unseen {
    Unseen {
        what: format!("the objects of API {}", api_version(group, version)),
        why: "its API service is not available, so its discovery is stale".into(),
    }
}

/// Read everything in a namespace that someone could miss or that can own
/// another object, kind by kind, at once.
async fn read(client: Client, namespace: String) -> Result<Namespaced> {
    let (resources, mut unseen) = discover(&client).await?;
    let listed: Vec<ApiResource> = resources
        .into_iter()
        .filter(|resource| listed(&resource.group, &resource.kind))
        // Claims are read whole, for the volumes they are bound to.
        .filter(|resource| !(resource.group.is_empty() && resource.kind == "PersistentVolumeClaim"))
        .collect();
    let claims = Api::<PersistentVolumeClaim>::namespaced(client.clone(), &namespace);
    let lists = listed.iter().map(|resource| {
        let api = Api::<DynamicObject>::namespaced_with(client.clone(), &namespace, resource);
        async move { api.list_metadata(&ListParams::default()).await }
    });
    let every = ListParams::default();
    let (claims, lists) = tokio::join!(claims.list(&every), join_all(lists));
    let mut objects = Vec::new();
    let mut found = |group: &str, kind: &str, meta: &ObjectMeta, volume: Option<String>| {
        let name = meta.name.as_deref().unwrap_or_default();
        objects.push(Listed {
            group: group.to_owned(),
            kind: kind.to_owned(),
            address: key(group, kind, Some(&namespace), name),
            uid: meta.uid.clone().unwrap_or_default(),
            owners: meta
                .owner_references
                .iter()
                .flatten()
                .map(|owner| owner.uid.clone())
                .collect(),
            unnamed: unnamed(group, kind, meta).is_some(),
            volume,
        });
    };
    match claims {
        Ok(list) => {
            for claim in &list.items {
                let volume = claim
                    .spec
                    .as_ref()
                    .and_then(|spec| spec.volume_name.clone());
                found("", "PersistentVolumeClaim", &claim.metadata, volume);
            }
        }
        Err(error) => unseen.push(
            refused(
                error,
                format!("the PersistentVolumeClaims in namespace {namespace}"),
            )
            .map_err(|error| error.context(format!("reading namespace {namespace}")))?,
        ),
    }
    for (resource, list) in listed.iter().zip(lists) {
        match list {
            Ok(list) => {
                for object in &list.items {
                    found(&resource.group, &resource.kind, &object.metadata, None);
                }
            }
            // Not served, or not listable after all.
            Err(kube::Error::Api(status)) if matches!(status.code, 404 | 405) => {}
            Err(error) => unseen.push(
                refused(
                    error,
                    format!("{} in namespace {namespace}", objects_of(resource)),
                )
                .map_err(|error| error.context(format!("reading namespace {namespace}")))?,
            ),
        }
    }
    // In the same order every time: a saved plan compares what its review
    // showed with what applying it reads, and the cluster's groups are
    // discovered in no order.
    objects.sort_by(|a, b| a.address.cmp(&b.address));
    Ok(Namespaced { objects, unseen })
}

impl Namespaced {
    /// Everything in the namespace.
    fn everything(&self) -> Vec<&Listed> {
        self.objects.iter().collect()
    }

    /// Every object whose owner references lead to one of `roots`,
    /// through any number of links, in the order read.
    fn owned_by(&self, roots: &BTreeSet<String>) -> Vec<&Listed> {
        let mut reached = roots.clone();
        loop {
            let before = reached.len();
            for object in &self.objects {
                if object.owners.iter().any(|owner| reached.contains(owner)) {
                    reached.insert(object.uid.clone());
                }
            }
            if reached.len() == before {
                break;
            }
        }
        self.objects
            .iter()
            .filter(|object| !roots.contains(&object.uid) && reached.contains(&object.uid))
            .collect()
    }
}

/// What has been found going with one object.
struct Going {
    client: Client,
    objects: Vec<Inside>,
    addresses: BTreeSet<String>,
    unseen: Vec<Unseen>,
}

impl Going {
    fn add(&mut self, address: String, loses: Option<String>) {
        if self.addresses.insert(address.clone()) {
            self.objects.push(Inside {
                address,
                destination: None,
                loses,
            });
        }
    }

    fn unseen(&mut self, unseen: &[Unseen]) {
        for what in unseen {
            if !self.unseen.iter().any(|seen| seen.what == what.what) {
                self.unseen.push(what.clone());
            }
        }
    }

    /// Name what is found, and the volumes its claims take. A claim and
    /// what the cluster makes for a workload by itself are told apart
    /// here: what is unnamed takes its volume unnamed too.
    async fn name(&mut self, found: Vec<&Listed>) -> Result<()> {
        let mut volumes = Vec::new();
        for object in found {
            if object.unnamed {
                continue;
            }
            self.add(
                object.address.clone(),
                holds(&object.group, &object.kind, None),
            );
            if let Some(volume) = &object.volume {
                volumes.push((volume.clone(), object.address.clone()));
            }
        }
        self.volumes(volumes).await
    }

    /// The volumes that deleting their claims deletes: those whose reclaim
    /// policy is Delete. One whose read is forbidden could not be looked
    /// into.
    async fn volumes(&mut self, volumes: Vec<(String, String)>) -> Result<()> {
        let api = Api::<PersistentVolume>::all(self.client.clone());
        let reads = volumes.iter().map(|(volume, _)| api.get_opt(volume));
        for ((volume, claim), found) in volumes.iter().zip(join_all(reads).await) {
            match found {
                Ok(Some(found)) => {
                    let policy = found
                        .spec
                        .as_ref()
                        .and_then(|spec| spec.persistent_volume_reclaim_policy.as_deref());
                    if policy == Some("Delete") {
                        self.add(
                            key("", "PersistentVolume", None, volume),
                            holds("", "PersistentVolume", policy),
                        );
                    }
                }
                Ok(None) => {}
                Err(kube::Error::Api(status)) if status.code == 403 => {
                    self.unseen.push(Unseen {
                        what: format!("the PersistentVolume {volume} bound to {claim}"),
                        why: "this identity may not read it".into(),
                    });
                }
                Err(error) => return Err(classify(error)),
            }
        }
        Ok(())
    }

    /// Every custom resource of a definition, in every namespace, and what
    /// they take with them.
    async fn definition(
        &mut self,
        kubernetes: &Kubernetes,
        spec: &serde_json::Value,
    ) -> Result<()> {
        let (Some(group), Some(kind), Some(plural)) = (
            spec["group"].as_str(),
            spec["names"]["kind"].as_str(),
            spec["names"]["plural"].as_str(),
        ) else {
            return Ok(());
        };
        let versions = spec["versions"].as_array().cloned().unwrap_or_default();
        let served = |storage: bool| {
            versions.iter().find(|version| {
                version["served"] == true && (!storage || version["storage"] == true)
            })
        };
        let Some(version) = served(true)
            .or_else(|| served(false))
            .and_then(|v| v["name"].as_str())
        else {
            return Ok(());
        };
        let namespaced = spec["scope"] != "Cluster";
        let resource = ApiResource {
            group: group.to_owned(),
            version: version.to_owned(),
            api_version: format!("{group}/{version}"),
            kind: kind.to_owned(),
            plural: plural.to_owned(),
        };
        let api = Api::<DynamicObject>::all_with(self.client.clone(), &resource);
        let mut list = match api.list_metadata(&ListParams::default()).await {
            Ok(list) => list.items,
            // A definition that is not established serves nothing yet.
            Err(kube::Error::Api(status)) if status.code == 404 => return Ok(()),
            Err(error) => {
                let what = format!("{} in every namespace", objects_of(&resource));
                self.unseen.push(refused(error, what)?);
                return Ok(());
            }
        };
        list.sort_by(|a, b| {
            let at = |o: &kube::core::PartialObjectMeta<DynamicObject>| {
                (o.metadata.namespace.clone(), o.metadata.name.clone())
            };
            at(a).cmp(&at(b))
        });
        let mut roots: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for object in &list {
            let meta = &object.metadata;
            let namespace = meta.namespace.as_deref().filter(|_| namespaced);
            let name = meta.name.as_deref().unwrap_or_default();
            self.add(key(group, kind, namespace, name), None);
            if let (Some(namespace), Some(uid)) = (namespace, &meta.uid) {
                roots
                    .entry(namespace.to_owned())
                    .or_default()
                    .insert(uid.clone());
            }
        }
        if !namespaced && !list.is_empty() {
            self.unseen.push(Unseen {
                what: format!("what the {kind} objects ({plural}.{group}) own"),
                why: "what a cluster-scoped object owns can be in any namespace, and a plan does not read them all".into(),
            });
        }
        let reads = roots
            .keys()
            .map(|namespace| kubernetes.namespace_read(namespace));
        let reads = join_all(reads).await;
        for ((_, uids), read) in roots.iter().zip(reads) {
            let read = read.as_ref().as_ref().map_err(again)?;
            self.unseen(&read.unseen);
            self.name(read.owned_by(uids)).await?;
        }
        Ok(())
    }
}

/// The error a shared read failed with, for one of those who shared it.
fn again(error: &Error) -> Error {
    Error::new(error.kind(), error.to_string())
}

impl Kubernetes {
    /// A read of `namespace`: the one in flight, or a new one. Joining
    /// happens at once, before any await, so that what a plan asks about
    /// together shares one read.
    pub(crate) fn namespace_read(&self, namespace: &str) -> Read {
        let mut reads = self.reads.lock().unwrap();
        if let Some(read) = reads.get(namespace) {
            return read.clone();
        }
        let (this, name) = (self.clone(), namespace.to_owned());
        let read = async move {
            let result = match this.session().await {
                Ok(session) => read(session.client.clone(), name.clone()).await,
                Err(error) => Err(error),
            };
            this.reads.lock().unwrap().remove(&name);
            Arc::new(result)
        }
        .boxed()
        .shared();
        reads.insert(namespace.to_owned(), read.clone());
        read
    }

    /// What Kubernetes deletes along with the object of the generation
    /// `owner`. An object that is no longer that generation's is not
    /// deleted for it, and nothing goes.
    pub(crate) async fn contents_of(
        &self,
        props: &ObjectProps,
        owner: crate::object::Owner<'_>,
        attrs: Option<&ObjectAttrs>,
    ) -> Result<Contents> {
        let manifest = &props.manifest;
        let (group, kind) = (manifest.group_version().0, manifest.kind());
        // Joined before anything else is awaited.
        let shared = match (group, kind, manifest.namespace()) {
            ("", "Namespace", _) => Some(self.namespace_read(manifest.name())),
            (_, _, Some(namespace)) => Some(self.namespace_read(namespace)),
            _ => None,
        };
        if !self.definition_present(props).await? {
            return Ok(Contents::default());
        }
        let api = self.api(manifest).await?;
        let Some(live) = api.get_opt(manifest.name()).await.map_err(classify)? else {
            return Ok(Contents::default());
        };
        if !crate::object::owned(&live, owner.instance, attrs) {
            return Ok(Contents::default());
        }
        let uid = live.metadata.uid.clone().unwrap_or_default();
        let mut going = Going {
            client: self.session().await?.client.clone(),
            objects: Vec::new(),
            addresses: BTreeSet::new(),
            unseen: Vec::new(),
        };
        if (group, kind) == ("apiextensions.k8s.io", "CustomResourceDefinition") {
            going.definition(self, &manifest.as_json()["spec"]).await?;
        } else if let Some(shared) = shared {
            let read = shared.await;
            let read = read.as_ref().as_ref().map_err(again)?;
            going.unseen(&read.unseen);
            if (group, kind) == ("", "Namespace") {
                going.name(read.everything()).await?;
            } else {
                going.name(read.owned_by(&BTreeSet::from([uid]))).await?;
                // A claim takes its own volume.
                if (group, kind) == ("", "PersistentVolumeClaim")
                    && let Some(volume) = live.data["spec"]["volumeName"].as_str()
                {
                    going
                        .volumes(vec![(volume.to_owned(), manifest.key())])
                        .await?;
                }
            }
        }
        let own = manifest.key();
        Ok(Contents {
            objects: going
                .objects
                .into_iter()
                .filter(|inside| inside.address != own)
                .collect(),
            unseen: going.unseen,
        })
    }

    /// What Kubernetes deletes along with an object of `read`'s namespace
    /// whose UID is `uid`: what its owner references lead to.
    pub(crate) async fn owned_contents(&self, read: Read, uid: &str) -> Result<Contents> {
        let read = read.await;
        let read = read.as_ref().as_ref().map_err(again)?;
        let mut going = Going {
            client: self.session().await?.client.clone(),
            objects: Vec::new(),
            addresses: BTreeSet::new(),
            unseen: Vec::new(),
        };
        going.unseen(&read.unseen);
        going
            .name(read.owned_by(&BTreeSet::from([uid.to_owned()])))
            .await?;
        Ok(Contents {
            objects: going.objects,
            unseen: going.unseen,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;

    /// An owner reference as a controller writes it.
    fn controlled_by(kind: &str, api_version: &str, name: &str) -> OwnerReference {
        OwnerReference {
            api_version: api_version.into(),
            kind: kind.into(),
            name: name.into(),
            uid: format!("{name}-uid"),
            controller: Some(true),
            block_owner_deletion: Some(true),
        }
    }

    fn meta(name: &str, owners: Vec<OwnerReference>) -> ObjectMeta {
        ObjectMeta {
            name: Some(name.to_owned()),
            uid: Some(format!("{name}-uid")),
            owner_references: (!owners.is_empty()).then_some(owners),
            ..ObjectMeta::default()
        }
    }

    /// Every row of the table leaves out what it says and nothing more:
    /// the same kind made by a person, or owned without being controlled,
    /// is named.
    #[test]
    fn each_row_leaves_out_what_it_says_and_nothing_more() {
        let pod = controlled_by("Pod", "v1", "web-7d9-abc");
        let set = controlled_by("ReplicaSet", "apps/v1", "web-7d9");
        let deployment = controlled_by("Deployment", "apps/v1", "web");
        let cron = controlled_by("CronJob", "batch/v1", "nightly");
        let mut loose = controlled_by("Deployment", "apps/v1", "web");
        loose.controller = None;
        let cases: Vec<(&str, &str, ObjectMeta, bool)> = vec![
            ("", "Event", meta("pod.1", vec![]), true),
            ("events.k8s.io", "Event", meta("pod.1", vec![]), true),
            ("", "Endpoints", meta("api", vec![]), true),
            (
                "discovery.k8s.io",
                "EndpointSlice",
                meta("api-x1", vec![]),
                true,
            ),
            ("coordination.k8s.io", "Lease", meta("leader", vec![]), true),
            ("apps", "ControllerRevision", meta("db-1", vec![]), true),
            ("metrics.k8s.io", "PodMetrics", meta("api-1", vec![]), true),
            ("", "ServiceAccount", meta("default", vec![]), true),
            ("", "ServiceAccount", meta("builder", vec![]), false),
            ("", "ConfigMap", meta("kube-root-ca.crt", vec![]), true),
            ("", "ConfigMap", meta("settings", vec![]), false),
            // A long-lived token made by hand is named.
            ("", "Secret", meta("builder-token", vec![]), false),
            ("", "Pod", meta("web-7d9-abc", vec![set.clone()]), true),
            ("", "Pod", meta("debug", vec![]), false),
            (
                "apps",
                "ReplicaSet",
                meta("web-7d9", vec![deployment.clone()]),
                true,
            ),
            ("apps", "ReplicaSet", meta("by-hand", vec![]), false),
            ("batch", "Job", meta("nightly-1", vec![cron]), true),
            ("batch", "Job", meta("migrate", vec![]), false),
            (
                "",
                "PersistentVolumeClaim",
                meta("web-7d9-abc-scratch", vec![pod.clone()]),
                true,
            ),
            // A claim a pod owns but its ephemeral volume did not make.
            ("", "PersistentVolumeClaim", meta("data", vec![pod]), false),
            (
                "",
                "PersistentVolumeClaim",
                meta("files-db-0", vec![]),
                false,
            ),
            // Owned, but not by its controller: named.
            ("", "Secret", meta("precious", vec![loose.clone()]), false),
            ("", "Pod", meta("adopted", vec![loose]), false),
            ("apps", "StatefulSet", meta("db", vec![]), false),
            ("probe.example", "Widget", meta("kept", vec![]), false),
        ];
        for (group, kind, meta, left_out) in &cases {
            assert_eq!(
                unnamed(group, kind, meta).is_some(),
                *left_out,
                "{group}/{kind} {:?}",
                meta.name
            );
        }
        // Each row is exercised above, and only whole kinds go unlisted.
        for row in UNNAMED {
            assert!(
                cases.iter().any(|(group, kind, meta, left_out)| {
                    *left_out && unnamed(group, kind, meta).is_some_and(|r| std::ptr::eq(r, row))
                }),
                "{row:?}"
            );
            assert_eq!(
                listed(row.group, row.kind),
                row.when != When::Always,
                "{row:?}"
            );
        }
        assert!(listed("", "Secret") && listed("", "PersistentVolumeClaim"));
    }

    fn listed_object(name: &str, kind: &str, owners: &[&str], unnamed: bool) -> Listed {
        Listed {
            group: String::new(),
            kind: kind.into(),
            address: key("", kind, Some("shop"), name),
            uid: format!("{name}-uid"),
            owners: owners.iter().map(|owner| format!("{owner}-uid")).collect(),
            unnamed,
            volume: None,
        }
    }

    /// What a deletion takes is found through any number of links, and
    /// through what is not named, in whatever order a namespace lists its
    /// objects: here each one comes before what owns it. The root itself
    /// and what only another object owns are not found.
    #[test]
    fn owner_references_are_followed_through_every_link() {
        let read = Namespaced {
            objects: vec![
                listed_object("note-copy", "ConfigMap", &["note"], false),
                listed_object("note", "Secret", &["web-1-a"], false),
                listed_object(
                    "web-1-a-scratch",
                    "PersistentVolumeClaim",
                    &["web-1-a"],
                    true,
                ),
                listed_object("web-1-a", "Pod", &["web-1"], true),
                listed_object("web-1", "ReplicaSet", &["web"], true),
                listed_object("web", "Deployment", &[], false),
                listed_object("other", "Secret", &["elsewhere"], false),
                listed_object("shared", "Secret", &["elsewhere", "web"], false),
            ],
            unseen: Vec::new(),
        };
        let found: Vec<&str> = read
            .owned_by(&BTreeSet::from(["web-uid".to_owned()]))
            .iter()
            .map(|object| object.uid.as_str())
            .collect();
        assert_eq!(
            found,
            [
                "note-copy-uid",
                "note-uid",
                "web-1-a-scratch-uid",
                "web-1-a-uid",
                "web-1-uid",
                "shared-uid"
            ]
        );
    }

    #[test]
    fn an_object_found_has_the_address_its_own_physical_key_has() {
        let claim = crate::Manifest::new(serde_json::json!({"apiVersion":"v1",
            "kind":"PersistentVolumeClaim","metadata":{"name":"data","namespace":"shop"}}))
        .unwrap();
        assert_eq!(
            key("", "PersistentVolumeClaim", Some("shop"), "data"),
            claim.key()
        );
        let widget = crate::Manifest::new(serde_json::json!({"apiVersion":"probe.example/v1",
            "kind":"Widget","metadata":{"name":"kept","namespace":"shop"}}))
        .unwrap();
        assert_eq!(
            key("probe.example", "Widget", Some("shop"), "kept"),
            widget.key()
        );
    }
}
