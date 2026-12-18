//! What Kubernetes deletes along with an object, read from the cluster.
//! Only a report: the engine decides what a plan may delete.
//!
//! - A namespace takes everything in it, owned or not. What names it as
//!   owner outside it stays: Spelter deletes it with
//!   `propagationPolicy: Orphan`, which the namespace's own finalization
//!   does not change.
//! - A namespaced object takes every object in its namespace whose owner
//!   references lead to it, of every kind that can be listed, through any
//!   number of links; each goes only once all its owners go.
//! - A ServiceAccount takes its long-lived token Secrets, and a Service
//!   the Endpoints of its name: their controllers delete them by name, not
//!   by owner reference.
//! - A definition takes its custom resources everywhere, and what they
//!   take. What names the definition itself as owner stays: Spelter sets
//!   the `orphan` finalizer on it first, since the API server does not
//!   honour `Orphan` on a definition's deletion.
//! - Any other cluster-scoped object takes nothing: Spelter deletes it
//!   with `propagationPolicy: Orphan`. What names it as owner can be in
//!   any namespace, and a plan does not read them all.
//! - A claim that goes takes its volume when the volume's reclaim policy
//!   is Delete, and a VolumeSnapshot its content when the content's
//!   deletion policy is Delete.
//! - A rolling Deployment that makes way for its replacement is deleted
//!   with `Orphan`: what names it as owner stays, and only what its
//!   ReplicaSets and pods take goes, once the replacement retires them.
//!
//! What a controller makes for a workload or a Service by itself, and what
//! Kubernetes puts in every namespace, is not named; see [`UNNAMED`]. A
//! claim and a VolumeSnapshot whose content goes hold data. A kind whose
//! list is forbidden, an API group whose discovery is stale, and a
//! finalizer that no part of Kubernetes sets ([`FINALIZERS`]) could not be
//! looked into. A namespaced object other than a namespace that has
//! something in its namespace that could not be looked into is deleted so
//! that nothing it cannot see follows: it and what is named with it each
//! with `Orphan`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures_util::future::{BoxFuture, FutureExt, Shared, join_all};
use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim, Pod};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::{
    Api, Client,
    api::{ApiResource, DeleteParams, DynamicObject, ListParams, Preconditions},
};
use spelter::{Contents, DeleteReason, Error, Inside, Result, Unseen};

use crate::manifest::{STACK, key};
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

/// Which objects of a kind are not named, by the evidence on each.
#[derive(Debug, PartialEq, Eq)]
enum When {
    /// Every one. The kind is not even listed: nothing of it owns another.
    Always,
    /// The one of this name that Kubernetes puts in every namespace.
    Named(&'static str),
    /// One that a controller made and owns, as its controller owner
    /// reference says, which the controller would make again.
    Controlled,
    /// One whose label names the controller that made it, with one of
    /// these values.
    Labeled(&'static str, &'static [&'static str]),
    /// A claim that a pod's generic ephemeral volume made: its controller
    /// is the pod, and its name is the pod's and the volume's.
    Ephemeral,
    /// A resource claim made for a pod from its template: its controller
    /// is the pod, and an annotation names the pod's claim.
    PodClaim,
}

/// What goes with a deletion and is not named. It trims noise and decides
/// nothing else: what is not here is named, or refused if it holds data.
/// Each row is decided by what is on the object, not by its kind alone.
pub(crate) static UNNAMED: &[Unnamed] = &[
    Unnamed {
        group: "",
        kind: "Event",
        when: When::Always,
        why: "a record of what happened, which expires by itself within the hour",
    },
    Unnamed {
        group: "events.k8s.io",
        kind: "Event",
        when: When::Always,
        why: "a record of what happened, which expires by itself within the hour",
    },
    Unnamed {
        group: "metrics.k8s.io",
        kind: "*",
        when: When::Always,
        why: "usage the metrics server reports: views of pods and nodes, not stored objects",
    },
    Unnamed {
        group: "",
        kind: "Endpoints",
        when: When::Labeled(
            "endpoints.kubernetes.io/managed-by",
            &["endpoint-controller"],
        ),
        why: "the endpoints controller writes them for a Service with a selector",
    },
    Unnamed {
        group: "discovery.k8s.io",
        kind: "EndpointSlice",
        when: When::Labeled(
            "endpointslice.kubernetes.io/managed-by",
            &[
                "endpointslice-controller.k8s.io",
                "endpointslicemirroring-controller.k8s.io",
            ],
        ),
        why: "the endpoint slice controllers write them for a Service, from its selector or its Endpoints",
    },
    Unnamed {
        group: "networking.k8s.io",
        kind: "IPAddress",
        when: When::Labeled(
            "ipaddress.kubernetes.io/managed-by",
            &["ipallocator.k8s.io"],
        ),
        why: "the address the API server allocated to a Service, released with it",
    },
    Unnamed {
        group: "apiregistration.k8s.io",
        kind: "APIService",
        when: When::Labeled(
            "kube-aggregator.kubernetes.io/automanaged",
            &["true", "onstart"],
        ),
        why: "the API service the aggregator registers for a group that definitions serve, removed with the last of them",
    },
    Unnamed {
        group: "coordination.k8s.io",
        kind: "Lease",
        when: When::Controlled,
        why: "a heartbeat its owner renews",
    },
    Unnamed {
        group: "apps",
        kind: "ControllerRevision",
        when: When::Controlled,
        why: "the revisions a StatefulSet or a DaemonSet keeps of its template",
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
    Unnamed {
        group: "resource.k8s.io",
        kind: "ResourceClaim",
        when: When::PodClaim,
        why: "a device claim made for its pod from a template, and deleted with it",
    },
];

/// A finalizer that a part of Kubernetes sets, and what its controller
/// does when the object goes. Any other finalizer has a controller that
/// acts when the object goes, and no plan can see what that does.
#[derive(Debug)]
pub(crate) struct Finalizer {
    /// The finalizer, or the start of it, for one that names a driver.
    name: &'static str,
    prefix: bool,
    /// What its controller does, which a plan foresees or which deletes
    /// nothing anyone would miss.
    #[allow(dead_code)]
    why: &'static str,
}

/// Kubernetes' own finalizers: the API server, its controllers, and the
/// storage sidecars of SIG Storage, as of 1.36. See
/// <https://kubernetes.io/docs/concepts/overview/working-with-objects/finalizers/>
/// and <https://kubernetes.io/docs/concepts/storage/persistent-volumes/#storage-object-in-use-protection>.
pub(crate) static FINALIZERS: &[Finalizer] = &[
    Finalizer {
        name: "orphan",
        prefix: false,
        why: "the garbage collector leaves what names the object as owner, which a plan does not name",
    },
    Finalizer {
        name: "foregroundDeletion",
        prefix: false,
        why: "the garbage collector deletes what names the object as owner first, which a plan names",
    },
    Finalizer {
        name: "kubernetes",
        prefix: false,
        why: "the namespace controller deletes what is in a namespace, which a plan names",
    },
    Finalizer {
        name: "kubernetes.io/pvc-protection",
        prefix: false,
        why: "keeps a claim while a pod uses it; a plan refuses to wait for a pod it keeps",
    },
    Finalizer {
        name: "kubernetes.io/pv-protection",
        prefix: false,
        why: "keeps a volume while a claim is bound to it; a plan refuses to wait for a claim it keeps",
    },
    Finalizer {
        name: "kubernetes.io/pv-controller",
        prefix: false,
        why: "the volume controller deletes the storage by the reclaim policy, which a plan reads",
    },
    Finalizer {
        name: "external-provisioner.volume.kubernetes.io/finalizer",
        prefix: false,
        why: "the CSI provisioner deletes the storage by the reclaim policy, which a plan reads",
    },
    Finalizer {
        name: "external-attacher/",
        prefix: true,
        why: "the CSI attacher detaches the volume from its node",
    },
    Finalizer {
        name: "customresourcecleanup.apiextensions.k8s.io",
        prefix: false,
        why: "deletes a definition's custom resources, which a plan names",
    },
    Finalizer {
        name: "service.kubernetes.io/load-balancer-cleanup",
        prefix: false,
        why: "the service controller removes the load balancer it made for the Service",
    },
    Finalizer {
        name: "batch.kubernetes.io/job-tracking",
        prefix: false,
        why: "the job controller counts the pod before it goes",
    },
    Finalizer {
        name: "resource.kubernetes.io/delete-protection",
        prefix: false,
        why: "keeps a device claim while a pod uses it",
    },
    Finalizer {
        name: "networking.k8s.io/service-cidr-finalizer",
        prefix: false,
        why: "keeps a service range while an address in it is allocated",
    },
    Finalizer {
        name: "snapshot.storage.kubernetes.io/volumesnapshot-bound-protection",
        prefix: false,
        why: "the snapshot controller deletes the content by its deletion policy, which a plan reads",
    },
    Finalizer {
        name: "snapshot.storage.kubernetes.io/volumesnapshot-as-source-protection",
        prefix: false,
        why: "keeps a snapshot while a claim is restored from it",
    },
    Finalizer {
        name: "snapshot.storage.kubernetes.io/volumesnapshotcontent-bound-protection",
        prefix: false,
        why: "keeps a snapshot's content while its snapshot is bound to it",
    },
    Finalizer {
        name: "snapshot.storage.kubernetes.io/pvc-as-source-protection",
        prefix: false,
        why: "keeps a claim while a snapshot is taken of it",
    },
];

/// The finalizers on an object that no part of Kubernetes sets.
fn foreign(finalizers: &[String]) -> impl Iterator<Item = &String> {
    finalizers.iter().filter(|finalizer| {
        !FINALIZERS.iter().any(|known| {
            if known.prefix {
                finalizer.starts_with(known.name)
            } else {
                *finalizer == known.name
            }
        })
    })
}

/// A finalizer's controller, as a plan names it: "finalizer
/// example.org/drop".
fn act(finalizer: &str) -> String {
    format!("finalizer {finalizer}")
}

/// The controllers of the finalizers on an object that no part of
/// Kubernetes sets, unless it is being deleted already: they act whatever
/// a plan does.
fn acting(finalizers: &[String], deleting: bool) -> Vec<String> {
    if deleting {
        return Vec::new();
    }
    foreign(finalizers)
        .map(|finalizer| act(finalizer))
        .collect()
}

/// Who holds an object, by the stack and stage its annotations name, as a
/// plan says it, when that is not `ours`: another stack's object.
fn held(marks: Option<&str>, ours: &str) -> Option<String> {
    let marks = marks.filter(|marks| *marks != ours)?;
    Some(match marks.rsplit_once('/') {
        Some((stack, stage)) => format!("stack {stack}, stage {stage}"),
        None => format!("stack {marks}"),
    })
}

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
    let pod = controller.filter(|owner| owner.kind == "Pod" && owner.api_version == "v1");
    UNNAMED.iter().find(|row| {
        row.kind_is(group, kind)
            && match row.when {
                When::Always => true,
                When::Named(only) => name == only,
                When::Controlled => controller.is_some(),
                When::Labeled(label, values) => meta
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get(label))
                    .is_some_and(|value| values.contains(&value.as_str())),
                When::Ephemeral => {
                    pod.is_some_and(|pod| name.starts_with(&format!("{}-", pod.name)))
                }
                When::PodClaim => {
                    pod.is_some()
                        && meta.annotations.as_ref().is_some_and(|annotations| {
                            annotations.contains_key("resource.kubernetes.io/pod-claim-name")
                        })
                }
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

/// The kind as a plan counts it: `core/Secret`.
fn kind_of(group: &str, kind: &str) -> String {
    format!("{}/{kind}", if group.is_empty() { "core" } else { group })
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

/// An owner reference, as an object names its owner.
#[derive(Clone, Debug)]
struct OwnerRef {
    uid: String,
    group: String,
    kind: String,
    name: String,
}

/// One object found in a namespace.
#[derive(Clone, Debug)]
struct Listed {
    group: String,
    kind: String,
    name: String,
    address: String,
    uid: String,
    owners: Vec<OwnerRef>,
    /// Not named when it goes; what it takes still is. What is being
    /// deleted already goes whatever a plan does, and is not named either.
    unnamed: bool,
    /// A claim's volume, by name.
    volume: Option<String>,
    /// A snapshot's content, by name.
    content: Option<String>,
    finalizers: Vec<String>,
    /// It is being deleted already: its controller acts whatever a plan
    /// does.
    deleting: bool,
    /// The stack and stage its annotations name, as `stack/stage`.
    marks: Option<String>,
    /// Its kind, as discovery serves it.
    resource: usize,
}

/// One read of a namespace: everything in it that is listed, in the same
/// order every time, and what could not be looked into.
#[derive(Debug, Default)]
pub(crate) struct Namespaced {
    namespace: String,
    objects: Vec<Listed>,
    unseen: Vec<Unseen>,
    /// The namespaced kinds, by group and kind, that could not be listed,
    /// and the groups whose discovery is stale.
    refused: BTreeSet<(String, String)>,
    stale: BTreeSet<String>,
    /// The namespaced kinds read, and the cluster-scoped ones, for owners
    /// outside the namespace.
    kinds: Vec<ApiResource>,
    cluster: Vec<ApiResource>,
}

/// A read of a namespace that every deletion in it asked about at the same
/// time shares, once it has started.
type Read = Shared<BoxFuture<'static, Arc<Result<Namespaced>>>>;

/// Reads in flight, by namespace. A read leaves once it is done, so the
/// next question reads the cluster again: the check just before a
/// deletion sees what is there then.
pub(crate) type Reads = Arc<Mutex<HashMap<String, Read>>>;

/// The kinds the API server serves.
#[derive(Default)]
pub(crate) struct Discovered {
    /// Every namespaced kind that can be listed.
    kinds: Vec<ApiResource>,
    /// Every cluster-scoped kind that can be read.
    cluster: Vec<ApiResource>,
    /// What could not be discovered.
    unseen: Vec<Unseen>,
    /// The groups whose discovery is stale.
    stale: BTreeSet<String>,
}

/// The kinds the API server serves: every namespaced kind that can be
/// listed, every cluster-scoped kind that can be read, and what could not
/// be discovered.
pub(crate) async fn discover(client: &Client) -> Result<Discovered> {
    let (apis, core) = tokio::join!(
        client.list_api_groups_aggregated(),
        client.list_core_api_versions_aggregated()
    );
    let (Ok(apis), Ok(core)) = (apis, core) else {
        return discover_by_group(client).await;
    };
    let mut kinds = BTreeMap::new();
    let mut cluster = BTreeMap::new();
    let mut unseen = Vec::new();
    let mut stale_groups = BTreeSet::new();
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
                stale_groups.insert(name.clone());
                continue;
            }
            for resource in version.resources {
                let (Some(plural), Some(kind)) = (
                    resource.resource,
                    resource.response_kind.and_then(|kind| kind.kind),
                ) else {
                    continue;
                };
                let api = || ApiResource {
                    group: name.clone(),
                    version: number.clone(),
                    api_version: api_version(&name, &number),
                    kind: kind.clone(),
                    plural: plural.clone(),
                };
                if resource.scope.as_deref() == Some("Namespaced") {
                    if resource.verbs.iter().any(|verb| verb == "list") {
                        kinds
                            .entry((name.clone(), kind.clone()))
                            .or_insert_with(api);
                    }
                } else if resource.verbs.iter().any(|verb| verb == "get") {
                    cluster
                        .entry((name.clone(), kind.clone()))
                        .or_insert_with(api);
                }
            }
        }
    }
    Ok(Discovered {
        kinds: kinds.into_values().collect(),
        cluster: cluster.into_values().collect(),
        unseen,
        stale: stale_groups,
    })
}

/// Discovery one group at a time, for an API server that does not serve
/// it aggregated. A group version whose service is not available answers
/// 503, and could not be looked into.
async fn discover_by_group(client: &Client) -> Result<Discovered> {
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
    let mut cluster = BTreeMap::new();
    let mut unseen = Vec::new();
    let mut stale_groups = BTreeSet::new();
    for ((group, version), list) in versions.iter().zip(join_all(lists).await) {
        let list = match list {
            Ok(list) => list,
            Err(kube::Error::Api(status)) if status.code == 503 => {
                unseen.push(stale(group, version));
                stale_groups.insert(group.clone());
                continue;
            }
            Err(error) => return Err(classify(error)),
        };
        for resource in list.resources {
            if resource.name.contains('/') {
                continue;
            }
            let api = ApiResource {
                group: group.clone(),
                version: version.clone(),
                api_version: api_version(group, version),
                kind: resource.kind.clone(),
                plural: resource.name.clone(),
            };
            if resource.namespaced {
                if resource.verbs.iter().any(|verb| verb == "list") {
                    kinds
                        .entry((group.clone(), resource.kind.clone()))
                        .or_insert(api);
                }
            } else if resource.verbs.iter().any(|verb| verb == "get") {
                cluster
                    .entry((group.clone(), resource.kind.clone()))
                    .or_insert(api);
            }
        }
    }
    Ok(Discovered {
        kinds: kinds.into_values().collect(),
        cluster: cluster.into_values().collect(),
        unseen,
        stale: stale_groups,
    })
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

/// The group of an owner reference's API version.
fn group_of(api_version: &str) -> String {
    api_version
        .rsplit_once('/')
        .map(|(group, _)| group.to_owned())
        .unwrap_or_default()
}

const SNAPSHOTS: &str = "snapshot.storage.k8s.io";

/// Read everything in a namespace that someone could miss or that can own
/// another object, kind by kind, at once.
async fn read(client: Client, namespace: String) -> Result<Namespaced> {
    let Discovered {
        kinds: resources,
        cluster,
        mut unseen,
        stale,
    } = discover(&client).await?;
    let mut forbidden = BTreeSet::new();
    let kinds: Vec<ApiResource> = resources
        .into_iter()
        .filter(|resource| listed(&resource.group, &resource.kind))
        .collect();
    // Claims are read whole, for the volumes they are bound to, and
    // snapshots for their contents.
    let whole = |resource: &ApiResource| {
        (resource.group.is_empty() && resource.kind == "PersistentVolumeClaim")
            || (resource.group == SNAPSHOTS && resource.kind == "VolumeSnapshot")
    };
    let lists = kinds.iter().map(|resource| {
        let api = Api::<DynamicObject>::namespaced_with(client.clone(), &namespace, resource);
        let whole = whole(resource);
        async move {
            let every = ListParams::default();
            if whole {
                api.list(&every).await.map(|list| {
                    list.items
                        .into_iter()
                        .map(|item| (item.metadata, item.data))
                        .collect::<Vec<_>>()
                })
            } else {
                api.list_metadata(&every).await.map(|list| {
                    list.items
                        .into_iter()
                        .map(|item| (item.metadata, serde_json::Value::Null))
                        .collect()
                })
            }
        }
    });
    let lists = join_all(lists).await;
    let mut objects = Vec::new();
    for (index, (resource, list)) in kinds.iter().zip(lists).enumerate() {
        let items = match list {
            Ok(items) => items,
            // Not served, or not listable after all.
            Err(kube::Error::Api(status)) if matches!(status.code, 404 | 405) => continue,
            Err(error) => {
                forbidden.insert((resource.group.clone(), resource.kind.clone()));
                let what = if resource.group.is_empty() && resource.kind == "PersistentVolumeClaim"
                {
                    format!("the PersistentVolumeClaims in namespace {namespace}")
                } else {
                    format!("{} in namespace {namespace}", objects_of(resource))
                };
                unseen
                    .push(refused(error, what).map_err(|error| {
                        error.context(format!("reading namespace {namespace}"))
                    })?);
                continue;
            }
        };
        for (meta, data) in items {
            let (group, kind) = (&resource.group, &resource.kind);
            let name = meta.name.clone().unwrap_or_default();
            let row = unnamed(group, kind, &meta);
            objects.push(Listed {
                group: group.clone(),
                kind: kind.clone(),
                address: key(group, kind, Some(&namespace), &name),
                name,
                uid: meta.uid.clone().unwrap_or_default(),
                owners: meta
                    .owner_references
                    .iter()
                    .flatten()
                    .map(|owner| OwnerRef {
                        uid: owner.uid.clone(),
                        group: group_of(&owner.api_version),
                        kind: owner.kind.clone(),
                        name: owner.name.clone(),
                    })
                    .collect(),
                unnamed: row.is_some() || meta.deletion_timestamp.is_some(),
                deleting: meta.deletion_timestamp.is_some(),
                marks: meta
                    .annotations
                    .as_ref()
                    .and_then(|annotations| annotations.get(STACK).cloned()),
                volume: data["spec"]["volumeName"].as_str().map(str::to_owned),
                content: data["status"]["boundVolumeSnapshotContentName"]
                    .as_str()
                    .map(str::to_owned),
                finalizers: meta.finalizers.clone().unwrap_or_default(),
                resource: index,
            });
        }
    }
    // In the same order every time: a saved plan compares what its review
    // showed with what applying it reads, and the cluster's groups are
    // discovered in no order.
    objects.sort_by(|a, b| a.address.cmp(&b.address));
    Ok(Namespaced {
        namespace,
        objects,
        unseen,
        refused: forbidden,
        stale,
        kinds,
        cluster,
    })
}

impl Namespaced {
    fn by_uid(&self, uid: &str) -> Option<&Listed> {
        self.objects.iter().find(|object| object.uid == uid)
    }

    /// Every object whose owner references lead to one of `roots`,
    /// through any number of links, in the order read.
    fn owned_by(&self, roots: &BTreeSet<String>) -> Vec<&Listed> {
        let mut reached = roots.clone();
        loop {
            let before = reached.len();
            for object in &self.objects {
                if object
                    .owners
                    .iter()
                    .any(|owner| reached.contains(&owner.uid))
                {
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

    /// The owners that what is found names and that this read did not
    /// find, by UID: through what is not named, as the conditions on each
    /// object follow them.
    fn outside<'a>(&'a self, found: &[&'a Listed]) -> Vec<&'a OwnerRef> {
        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        let mut queue: VecDeque<&OwnerRef> =
            found.iter().flat_map(|object| &object.owners).collect();
        while let Some(owner) = queue.pop_front() {
            if !seen.insert(owner.uid.clone()) {
                continue;
            }
            match self.by_uid(&owner.uid) {
                Some(found) if passes(found) => queue.extend(found.owners.iter()),
                Some(_) => {}
                None => missing.push(owner),
            }
        }
        missing
    }

    /// Whether an owner of the kind `group/kind`, which this read did not
    /// find, could be here unseen: its kind could not be listed, its
    /// group's discovery is stale, or the server does not serve it, so
    /// that the garbage collector cannot tell it is gone either.
    fn unseen_owner(&self, group: &str, kind: &str) -> bool {
        self.refused.contains(&(group.to_owned(), kind.to_owned()))
            || self.stale.contains(group)
            || !self
                .kinds
                .iter()
                .chain(&self.cluster)
                .any(|resource| resource.group == group && resource.kind == kind)
    }
}

/// Whether what names `owner` goes with what owns it: an owner that is not
/// named, that a controller made and the garbage collector takes with its
/// own owners. One that names no owner, such as what Kubernetes puts in
/// every namespace, goes by its own controller's rule, only with the
/// namespace, and is a condition itself.
fn passes(owner: &Listed) -> bool {
    owner.unnamed && !owner.deleting && !owner.owners.is_empty()
}

/// An owner that this read did not find, as the cluster has it now.
enum Outside {
    /// It exists, at this address.
    At(String),
    /// It is gone, or another object has its name: the reference dangles,
    /// and the garbage collector treats the owner as gone.
    Gone,
    /// It could not be read: whether it still exists could not be looked
    /// into.
    Unknown(String),
    /// Its kind could not be listed in the namespace, or is not served:
    /// it may be there, and what names it stays while it may.
    Stays(String),
}

/// What has been found going with one object.
struct Going {
    client: Client,
    /// The stack and stage of the deletion, as `stack/stage`: an object
    /// that names another is that stack's.
    stack: String,
    objects: Vec<Inside>,
    addresses: BTreeSet<String>,
    unseen: Vec<Unseen>,
    waits: Vec<Inside>,
}

impl Going {
    async fn new(kubernetes: &Kubernetes, stack: String) -> Result<Self> {
        Ok(Going {
            client: kubernetes.session().await?.client.clone(),
            stack,
            objects: Vec::new(),
            addresses: BTreeSet::new(),
            unseen: Vec::new(),
            waits: Vec::new(),
        })
    }

    fn add(&mut self, inside: Inside) {
        if self.addresses.insert(inside.address.clone()) {
            self.objects.push(inside);
        }
    }

    fn unseen(&mut self, unseen: &[Unseen]) {
        for what in unseen {
            if !self.unseen.iter().any(|seen| seen.what == what.what) {
                self.unseen.push(what.clone());
            }
        }
    }

    /// Read each owner that what is found names and the read of its
    /// namespace did not find.
    async fn outside(&mut self, read: &Namespaced, found: &[&Listed]) -> HashMap<String, Outside> {
        let owners = read.outside(found);
        let reads = owners.iter().map(|owner| {
            let resource = read
                .cluster
                .iter()
                .find(|resource| resource.group == owner.group && resource.kind == owner.kind);
            let client = self.client.clone();
            let unseen = read.unseen_owner(&owner.group, &owner.kind);
            let namespace = read.namespace.clone();
            async move {
                let Some(resource) = resource else {
                    if unseen {
                        return Outside::Stays(key(
                            &owner.group,
                            &owner.kind,
                            Some(&namespace),
                            &owner.name,
                        ));
                    }
                    // A namespaced kind listed in full that has no object
                    // of this UID: it is gone.
                    return Outside::Gone;
                };
                let address = key(&owner.group, &owner.kind, None, &owner.name);
                let api = Api::<DynamicObject>::all_with(client, resource);
                match api.get_metadata_opt(&owner.name).await {
                    Ok(Some(found)) if found.metadata.uid.as_deref() == Some(&owner.uid) => {
                        Outside::At(address)
                    }
                    Ok(_) => Outside::Gone,
                    Err(_) => Outside::Unknown(address),
                }
            }
        });
        let answers = join_all(reads).await;
        let mut outside = HashMap::new();
        for (owner, answer) in owners.into_iter().zip(answers) {
            if let Outside::Unknown(address) = &answer {
                self.unseen.push(Unseen {
                    what: format!("whether {address} still exists"),
                    why: "this identity may not read it, and what names it as owner goes only once it is gone".into(),
                });
            }
            outside.insert(owner.uid.clone(), answer);
        }
        outside
    }

    /// Name what is found, with what else must go for each to go, and the
    /// volumes its claims and the contents its snapshots take. `freely`
    /// says that each goes whatever else stays, as what is in a deleted
    /// namespace does; otherwise an owner in `going` is taken to go, and
    /// any other is a condition. What the cluster makes for a workload by
    /// itself is told apart here: it is not named, and what it takes still
    /// is, and what acts on it as it goes could not be looked into.
    async fn name(
        &mut self,
        read: &Namespaced,
        found: Vec<&Listed>,
        freely: bool,
        going: &BTreeSet<String>,
    ) -> Result<()> {
        let outside = if freely {
            HashMap::new()
        } else {
            self.outside(read, &found).await
        };
        let mut volumes = Vec::new();
        let mut contents = Vec::new();
        for object in found {
            let acts = acting(&object.finalizers, object.deleting);
            if object.unnamed {
                for act in &acts {
                    self.unseen(&[Unseen::acting(act, &object.address)]);
                }
                continue;
            }
            let with = if freely {
                Vec::new()
            } else {
                conditions(read, object, &outside, going)
            };
            self.add(Inside {
                address: object.address.clone(),
                destination: None,
                loses: None,
                with,
                kind: Some(kind_of(&object.group, &object.kind)),
                held: held(object.marks.as_deref(), &self.stack),
                acts,
            });
            if let Some(volume) = &object.volume {
                volumes.push((volume.clone(), object.address.clone()));
            }
            if let Some(content) = &object.content {
                contents.push((content.clone(), object.address.clone()));
            }
        }
        self.volumes(volumes).await?;
        self.contents(contents).await
    }

    /// The volumes that deleting their claims deletes: those whose reclaim
    /// policy is Delete, or Recycle, which scrubs them. A volume goes only
    /// with its claim, and holds the data: it says the loss, and the claim
    /// does not. One whose read is forbidden could not be looked into.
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
                    let Some(loses) = reclaimed(policy) else {
                        continue;
                    };
                    let meta = &found.metadata;
                    self.add(Inside {
                        address: key("", "PersistentVolume", None, volume),
                        destination: None,
                        loses: Some(loses.into()),
                        with: vec![claim.clone()],
                        kind: Some(kind_of("", "PersistentVolume")),
                        held: held(
                            meta.annotations
                                .as_ref()
                                .and_then(|annotations| annotations.get(STACK))
                                .map(String::as_str),
                            &self.stack,
                        ),
                        acts: acting(
                            meta.finalizers.as_deref().unwrap_or_default(),
                            meta.deletion_timestamp.is_some(),
                        ),
                    });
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

    /// The contents that deleting their snapshots deletes: those whose
    /// deletion policy is Delete. The content holds what the snapshot
    /// took, and says the loss.
    async fn contents(&mut self, contents: Vec<(String, String)>) -> Result<()> {
        if contents.is_empty() {
            return Ok(());
        }
        let resource = ApiResource {
            group: SNAPSHOTS.into(),
            version: "v1".into(),
            api_version: format!("{SNAPSHOTS}/v1"),
            kind: "VolumeSnapshotContent".into(),
            plural: "volumesnapshotcontents".into(),
        };
        let api = Api::<DynamicObject>::all_with(self.client.clone(), &resource);
        let reads = contents.iter().map(|(content, _)| api.get_opt(content));
        for ((content, snapshot), found) in contents.iter().zip(join_all(reads).await) {
            match found {
                Ok(Some(found)) if found.data["spec"]["deletionPolicy"] == "Delete" => {
                    let meta = &found.metadata;
                    self.add(Inside {
                        address: key(SNAPSHOTS, "VolumeSnapshotContent", None, content),
                        destination: None,
                        loses: Some("the snapshot it holds".into()),
                        with: vec![snapshot.clone()],
                        kind: Some(kind_of(SNAPSHOTS, "VolumeSnapshotContent")),
                        held: held(
                            meta.annotations
                                .as_ref()
                                .and_then(|annotations| annotations.get(STACK))
                                .map(String::as_str),
                            &self.stack,
                        ),
                        acts: acting(
                            meta.finalizers.as_deref().unwrap_or_default(),
                            meta.deletion_timestamp.is_some(),
                        ),
                    });
                }
                Ok(_) => {}
                Err(kube::Error::Api(status)) if matches!(status.code, 403 | 404) => {
                    self.unseen.push(Unseen {
                        what: format!("the VolumeSnapshotContent {content} bound to {snapshot}"),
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
            let address = key(group, kind, namespace, name);
            self.add(Inside {
                address,
                destination: None,
                loses: None,
                with: Vec::new(),
                kind: Some(kind_of(group, kind)),
                held: held(
                    meta.annotations
                        .as_ref()
                        .and_then(|annotations| annotations.get(STACK))
                        .map(String::as_str),
                    &self.stack,
                ),
                acts: acting(
                    meta.finalizers.as_deref().unwrap_or_default(),
                    meta.deletion_timestamp.is_some(),
                ),
            });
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
            self.name(read, read.owned_by(uids), false, uids).await?;
        }
        Ok(())
    }
}

/// What a volume's reclaim policy loses when its claim goes, if anything:
/// Delete deletes the storage, and Recycle scrubs it. Kubernetes' own
/// default applies where the volume says nothing: one made by hand is
/// retained. See
/// <https://kubernetes.io/docs/concepts/storage/persistent-volumes/#reclaiming>.
pub(crate) fn reclaimed(policy: Option<&str>) -> Option<&'static str> {
    match policy.unwrap_or("Retain") {
        "Delete" => Some("the data in it"),
        "Recycle" => Some("the data on it, which Recycle scrubs"),
        _ => None,
    }
}

/// What else must go for `object` to go: each of its owners, an owner
/// that is not named standing for its own owners in turn, except an owner
/// in `going`, which goes. An owner whose reference dangles is gone
/// already; one that may be there unseen stays.
fn conditions(
    read: &Namespaced,
    object: &Listed,
    outside: &HashMap<String, Outside>,
    going: &BTreeSet<String>,
) -> Vec<String> {
    let mut with = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut queue: VecDeque<&OwnerRef> = object.owners.iter().collect();
    while let Some(owner) = queue.pop_front() {
        if going.contains(&owner.uid) || !seen.insert(owner.uid.clone()) {
            continue;
        }
        match read.by_uid(&owner.uid) {
            // What is being deleted goes whatever the plan does.
            Some(found) if found.deleting => {}
            Some(found) if passes(found) => queue.extend(found.owners.iter()),
            Some(found) => {
                with.insert(found.address.clone());
            }
            None => {
                if let Some(
                    Outside::At(address) | Outside::Unknown(address) | Outside::Stays(address),
                ) = outside.get(&owner.uid)
                {
                    with.insert(address.clone());
                }
            }
        }
    }
    with.into_iter().collect()
}

/// The claims that a StatefulSet named `name` deletes when its spec goes
/// from `before` to `after`: those of each claim template for each ordinal
/// it no longer has, when the new policy deletes claims on a scale-down.
fn condemned(
    after: &serde_json::Value,
    before: &serde_json::Value,
    name: &str,
) -> BTreeSet<String> {
    let policy = &after["persistentVolumeClaimRetentionPolicy"]["whenScaled"];
    if policy != "Delete" {
        return BTreeSet::new();
    }
    let range = |spec: &serde_json::Value| {
        let start = spec["ordinals"]["start"].as_u64().unwrap_or(0);
        let replicas = spec["replicas"].as_u64().unwrap_or(1);
        start..start + replicas
    };
    let (was, now) = (range(before), range(after));
    let templates: Vec<&str> = before["volumeClaimTemplates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|template| template["metadata"]["name"].as_str())
        .collect();
    was.filter(|ordinal| !now.contains(ordinal))
        .flat_map(|ordinal| {
            templates
                .iter()
                .map(move |template| format!("{template}-{name}-{ordinal}"))
        })
        .collect()
}

/// The error a shared read failed with, for one of those who shared it.
fn again(error: &Error) -> Error {
    Error::new(error.kind(), error.to_string())
}

/// What a deletion of the object `uid` in `read`'s namespace takes, before
/// the reason or what could not be looked into changes how it is deleted.
struct Taken<'r> {
    /// What owner references lead to it.
    found: Vec<&'r Listed>,
    /// What its controllers delete by name, whatever else owns it: a
    /// ServiceAccount's long-lived tokens, a Service's Endpoints.
    by_name: Vec<&'r Listed>,
}

impl<'r> Taken<'r> {
    /// What deleting the namespaced object of kind `group/kind`, name
    /// `name` and UID `uid` takes: what names it as owner, a
    /// ServiceAccount's long-lived tokens and what names them, a
    /// Service's Endpoints. `handover` keeps what names it as owner
    /// itself, as a Deployment that makes way for its replacement does.
    fn of(
        read: &'r Namespaced,
        (group, kind, name, uid): (&str, &str, &str, &str),
        tokens: &[String],
        handover: bool,
    ) -> Self {
        let mut roots = BTreeSet::from([uid.to_owned()]);
        roots.extend(tokens.iter().cloned());
        if handover {
            // Only what its ReplicaSets and pods take goes, once its
            // replacement retires them.
            roots = read
                .objects
                .iter()
                .filter(|object| object.unnamed && object.owners.iter().any(|o| o.uid == uid))
                .map(|object| object.uid.clone())
                .collect();
        }
        let found = read.owned_by(&roots);
        let mut by_name = Vec::new();
        if !handover {
            // The token controller deletes a ServiceAccount's long-lived
            // tokens by their annotation, whatever else owns them; see
            // <https://kubernetes.io/docs/concepts/security/service-accounts/#manual-secret-management-for-serviceaccounts>.
            by_name.extend(tokens.iter().filter_map(|token| read.by_uid(token)));
        }
        if (group, kind) == ("", "Service") {
            // The endpoints controller deletes the Endpoints of a Service's
            // name when the Service goes, even one made by hand, whatever
            // else owns them: its syncService deletes them by name once the
            // Service is gone,
            // <https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/endpoint/endpoints_controller.go>.
            by_name.extend(read.objects.iter().filter(|object| {
                object.group.is_empty() && object.kind == "Endpoints" && object.name == name
            }));
        }
        Taken { found, by_name }
    }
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

    /// The long-lived token Secrets of the ServiceAccount `name`, whose UID
    /// is `uid`, in `namespace`: the token controller deletes them when it
    /// goes. By UID, as the read of the namespace has them.
    async fn tokens(&self, namespace: &str, name: &str, uid: &str) -> Result<Option<Vec<String>>> {
        let api = Api::<k8s_openapi::api::core::v1::Secret>::namespaced(
            self.session().await?.client.clone(),
            namespace,
        );
        let only = ListParams::default().fields("type=kubernetes.io/service-account-token");
        let list = match api.list_metadata(&only).await {
            Ok(list) => list,
            Err(kube::Error::Api(status)) if status.code == 403 => return Ok(None),
            Err(error) => return Err(classify(error)),
        };
        Ok(Some(
            list.items
                .into_iter()
                .filter(|secret| {
                    let annotations = secret.metadata.annotations.clone().unwrap_or_default();
                    annotations.get("kubernetes.io/service-account.name") == Some(&name.to_owned())
                        && annotations
                            .get("kubernetes.io/service-account.uid")
                            .is_none_or(|owner| owner == uid)
                })
                .filter_map(|secret| secret.metadata.uid)
                .collect(),
        ))
    }

    /// What deleting the object `live` waits for: a volume, the claim bound
    /// to it; a claim, what owns the pods that use it, or such a pod.
    async fn waits(
        &self,
        manifest: &crate::Manifest,
        live: &DynamicObject,
        read: Option<&Namespaced>,
    ) -> Result<Vec<Inside>> {
        let client = self.session().await?.client.clone();
        match (manifest.group_version().0, manifest.kind()) {
            ("", "PersistentVolume") => {
                let claim = &live.data["spec"]["claimRef"];
                let (Some(namespace), Some(name), Some(uid)) = (
                    claim["namespace"].as_str(),
                    claim["name"].as_str(),
                    claim["uid"].as_str(),
                ) else {
                    return Ok(Vec::new());
                };
                let api = Api::<PersistentVolumeClaim>::namespaced(client, namespace);
                Ok(match api.get_metadata_opt(name).await.map_err(classify)? {
                    // A claim being deleted goes whatever the plan does.
                    Some(found)
                        if found.metadata.uid.as_deref() == Some(uid)
                            && found.metadata.deletion_timestamp.is_none() =>
                    {
                        vec![Inside::at(key(
                            "",
                            "PersistentVolumeClaim",
                            Some(namespace),
                            name,
                        ))]
                    }
                    _ => Vec::new(),
                })
            }
            ("", "PersistentVolumeClaim") => {
                let (Some(namespace), Some(read)) = (manifest.namespace(), read) else {
                    return Ok(Vec::new());
                };
                let api = Api::<Pod>::namespaced(client, namespace);
                let pods = api.list(&ListParams::default()).await.map_err(classify)?;
                let mut waits = BTreeSet::new();
                for pod in pods.items {
                    let uses = pod
                        .spec
                        .iter()
                        .flat_map(|spec| spec.volumes.iter().flatten())
                        .any(|volume| {
                            volume
                                .persistent_volume_claim
                                .as_ref()
                                .is_some_and(|claim| claim.claim_name == manifest.name())
                        });
                    // A pod being deleted goes whatever the plan does.
                    let going = pod.metadata.deletion_timestamp.is_some();
                    let Some(uid) = pod.metadata.uid.as_deref().filter(|_| uses && !going) else {
                        continue;
                    };
                    // What keeps the pod: itself, or what makes it again.
                    let mut at = read.by_uid(uid);
                    while let Some(object) = at.filter(|object| object.unnamed) {
                        at = object
                            .owners
                            .first()
                            .and_then(|owner| read.by_uid(&owner.uid));
                    }
                    let address = match at {
                        Some(object) => object.address.clone(),
                        None => key(
                            "",
                            "Pod",
                            Some(namespace),
                            &pod.metadata.name.unwrap_or_default(),
                        ),
                    };
                    waits.insert(address);
                }
                Ok(waits.into_iter().map(Inside::at).collect())
            }
            _ => Ok(Vec::new()),
        }
    }

    /// What Kubernetes deletes along with the object of the generation
    /// `owner`, deleted for `reason`. An object that is no longer that
    /// generation's is not deleted for it, and nothing goes.
    pub(crate) async fn contents_of(
        &self,
        props: &ObjectProps,
        owner: crate::object::Owner<'_>,
        attrs: Option<&ObjectAttrs>,
        reason: DeleteReason,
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
        let own = manifest.key();
        let mut going = Going::new(self, owner.stack()).await?;
        let mut spared = Vec::new();
        if (group, kind) == ("apiextensions.k8s.io", "CustomResourceDefinition") {
            going.definition(self, &manifest.as_json()["spec"]).await?;
        } else if let Some(shared) = shared {
            let read = shared.await;
            let read = read.as_ref().as_ref().map_err(again)?;
            if (group, kind) == ("", "Namespace") {
                going.unseen(&read.unseen);
                going
                    .name(read, read.objects.iter().collect(), true, &BTreeSet::new())
                    .await?;
            } else {
                let tokens = if (group, kind) == ("", "ServiceAccount") {
                    match self
                        .tokens(
                            manifest.namespace().unwrap_or_default(),
                            manifest.name(),
                            &uid,
                        )
                        .await?
                    {
                        Some(tokens) => tokens,
                        None => {
                            going.unseen.push(Unseen {
                                what: format!("the long-lived tokens of {own}"),
                                why: "this identity may not list Secrets".into(),
                            });
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };
                let handover = crate::rollout::rolling_deployment(manifest)
                    && reason == DeleteReason::MakingWay;
                let taken = Taken::of(
                    read,
                    (group, kind, manifest.name(), &uid),
                    &tokens,
                    handover,
                );
                // What a controller deletes by name goes whatever else
                // owns it, so it is named first, freely.
                going
                    .name(read, taken.by_name, true, &BTreeSet::new())
                    .await?;
                let roots = BTreeSet::from([uid.clone()]);
                going.name(read, taken.found, false, &roots).await?;
                // A claim takes its own volume, and a snapshot its content.
                if (group, kind) == ("", "PersistentVolumeClaim")
                    && let Some(volume) = live.data["spec"]["volumeName"].as_str()
                {
                    going
                        .volumes(vec![(volume.to_owned(), own.clone())])
                        .await?;
                }
                if (group, kind) == (SNAPSHOTS, "VolumeSnapshot")
                    && let Some(content) =
                        live.data["status"]["boundVolumeSnapshotContentName"].as_str()
                {
                    going
                        .contents(vec![(content.to_owned(), own.clone())])
                        .await?;
                }
                // What could not be looked into in the namespace does not
                // follow it: it is deleted so that only what is named goes.
                spared = read.unseen.clone();
                going.waits = self.waits(manifest, &live, Some(read)).await?;
            }
        } else {
            going.waits = self.waits(manifest, &live, None).await?;
        }
        let mut objects: Vec<Inside> = going
            .objects
            .into_iter()
            .filter(|inside| inside.address != own)
            .collect();
        // A volume whose reclaim policy deletes or scrubs its storage
        // holds data of its own: deleting it is decided like any loss.
        if (group, kind) == ("", "PersistentVolume")
            && let Some(loses) =
                reclaimed(live.data["spec"]["persistentVolumeReclaimPolicy"].as_str())
        {
            objects.push(Inside {
                loses: Some(loses.into()),
                ..Inside::at(own.clone())
            });
        }
        Ok(Contents {
            objects,
            unseen: going.unseen,
            spared,
            waits: going.waits,
            acts: acting(
                live.metadata.finalizers.as_deref().unwrap_or_default(),
                live.metadata.deletion_timestamp.is_some(),
            ),
        })
    }

    /// What the service deletes because of a write that leaves the object
    /// as `after`, the API server's dry run of it, where `live` is what is
    /// there now: what a declared object's own controller deletes on a
    /// change to its spec, read from what the server would leave, not
    /// from the program's manifest. A field the program leaves to someone
    /// else stays as it is.
    ///
    /// - A StatefulSet whose claims retention policy deletes on a
    ///   scale-down deletes the claims of each ordinal it no longer has,
    ///   with their volumes, and keeps as many old revisions of its
    ///   template as its history limit allows;
    ///   <https://kubernetes.io/docs/concepts/workloads/controllers/statefulset/#persistentvolumeclaim-retention>.
    /// - A DaemonSet keeps as many old revisions as its history limit
    ///   allows.
    /// - A Deployment keeps as many old ReplicaSets as its history limit
    ///   allows;
    ///   <https://kubernetes.io/docs/concepts/workloads/controllers/deployment/#clean-up-policy>.
    /// - A CronJob keeps as many finished Jobs as its history limits
    ///   allow;
    ///   <https://kubernetes.io/docs/concepts/workloads/controllers/cron-jobs/#jobs-history-limits>.
    /// - A finished Job given a time to live is deleted by the TTL
    ///   controller, itself;
    ///   <https://kubernetes.io/docs/concepts/workloads/controllers/ttlafterfinished/>.
    /// - A HorizontalPodAutoscaler whose most is below its StatefulSet's
    ///   replicas scales it down, whatever the metrics say, and the
    ///   StatefulSet's policy decides what goes with the ordinals it
    ///   gives up;
    ///   <https://kubernetes.io/docs/tasks/run-application/horizontal-pod-autoscale/#algorithm-details>.
    /// - A released volume whose reclaim policy becomes Delete or Recycle
    ///   is reclaimed by the volume controller, itself;
    ///   <https://kubernetes.io/docs/concepts/storage/persistent-volumes/#reclaiming>.
    ///
    /// Whatever these delete takes what names it as owner too.
    pub(crate) async fn written(
        &self,
        manifest: &crate::Manifest,
        owner: crate::object::Owner<'_>,
        after: &DynamicObject,
        live: Option<&DynamicObject>,
    ) -> Result<Contents> {
        let spec = &after.data["spec"];
        let (group, kind) = (manifest.group_version().0, manifest.kind());
        if (group, kind) == ("", "PersistentVolume") {
            let Some(live) = live else {
                return Ok(Contents::default());
            };
            let released = matches!(
                live.data["status"]["phase"].as_str(),
                Some("Released" | "Failed")
            );
            let was = reclaimed(live.data["spec"]["persistentVolumeReclaimPolicy"].as_str());
            let now = reclaimed(spec["persistentVolumeReclaimPolicy"].as_str());
            return Ok(match now {
                Some(loses) if released && was.is_none() => Contents {
                    objects: vec![Inside {
                        loses: Some(loses.into()),
                        ..Inside::at(manifest.key())
                    }],
                    ..Contents::default()
                },
                _ => Contents::default(),
            });
        }
        let Some(namespace) = manifest.namespace() else {
            return Ok(Contents::default());
        };
        let shared = self.namespace_read(namespace);
        let client = self.session().await?.client.clone();
        // The objects a controller deletes, by UID, and the owners each
        // controller lets go of as it does, which are not conditions.
        let mut roots = BTreeSet::new();
        let mut released = BTreeSet::new();
        // The object itself, deleted by its own controller.
        let mut itself = false;
        match (group, kind, live) {
            ("apps", "StatefulSet", Some(live)) => {
                let condemned = condemned(spec, &live.data["spec"], manifest.name());
                let read = shared.clone().await;
                let read = read.as_ref().as_ref().map_err(again)?;
                roots.extend(
                    read.objects
                        .iter()
                        .filter(|object| {
                            object.group.is_empty()
                                && object.kind == "PersistentVolumeClaim"
                                && condemned.contains(&object.name)
                                && !object.deleting
                        })
                        .map(|object| object.uid.clone()),
                );
                released.extend(live.metadata.uid.clone());
                roots.extend(revisions(&client, namespace, after, live).await?);
            }
            ("apps", "DaemonSet", Some(live)) => {
                roots.extend(revisions(&client, namespace, after, live).await?);
            }
            ("apps", "Deployment", Some(live)) => {
                roots.extend(replica_sets(&client, namespace, after, live).await?);
            }
            ("batch", "CronJob", Some(live)) => {
                roots.extend(runs(&client, namespace, after, live).await?);
            }
            ("batch", "Job", Some(live)) => {
                let finished = ["Complete", "Failed"]
                    .iter()
                    .any(|kind| crate::object::finished(&live.data["status"], kind));
                let ttl = &spec["ttlSecondsAfterFinished"];
                if finished
                    && !ttl.is_null()
                    && *ttl != live.data["spec"]["ttlSecondsAfterFinished"]
                {
                    itself = true;
                    roots.extend(live.metadata.uid.clone());
                }
            }
            ("autoscaling", "HorizontalPodAutoscaler", _) => {
                let target = &spec["scaleTargetRef"];
                let most = spec["maxReplicas"].as_u64();
                if target["kind"] == "StatefulSet"
                    && group_of(target["apiVersion"].as_str().unwrap_or_default()) == "apps"
                    && let (Some(name), Some(most)) = (target["name"].as_str(), most)
                {
                    let sets = Api::<DynamicObject>::namespaced_with(
                        client.clone(),
                        namespace,
                        &ApiResource::erase::<k8s_openapi::api::apps::v1::StatefulSet>(&()),
                    );
                    if let Some(set) = sets.get_opt(name).await.map_err(classify)? {
                        let mut bounded = set.data["spec"].clone();
                        let replicas = bounded["replicas"].as_u64().unwrap_or(1);
                        if replicas > most {
                            bounded["replicas"] = most.into();
                        }
                        let condemned = condemned(&bounded, &set.data["spec"], name);
                        let read = shared.clone().await;
                        let read = read.as_ref().as_ref().map_err(again)?;
                        roots.extend(
                            read.objects
                                .iter()
                                .filter(|object| {
                                    object.group.is_empty()
                                        && object.kind == "PersistentVolumeClaim"
                                        && condemned.contains(&object.name)
                                        && !object.deleting
                                })
                                .map(|object| object.uid.clone()),
                        );
                        released.extend(set.metadata.uid.clone());
                    }
                }
            }
            _ => {}
        }
        if roots.is_empty() {
            return Ok(Contents::default());
        }
        let read = shared.await;
        let read = read.as_ref().as_ref().map_err(again)?;
        let mut going = Going::new(self, owner.stack()).await?;
        going.unseen(&read.unseen);
        let named: Vec<&Listed> = read
            .objects
            .iter()
            .filter(|object| {
                roots.contains(&object.uid) && (!itself || object.uid != live_uid(live))
            })
            .collect();
        let mut first = roots.clone();
        first.extend(released);
        going.name(read, named, false, &first).await?;
        going
            .name(read, read.owned_by(&roots), false, &roots)
            .await?;
        let mut objects = going.objects;
        if itself {
            objects.insert(0, Inside::at(manifest.key()));
        }
        Ok(Contents {
            objects,
            unseen: going.unseen,
            ..Contents::default()
        })
    }

    /// What Kubernetes deletes along with an object of `read`'s namespace
    /// whose UID is `uid` and address `address`, for the stack and stage
    /// `stack`: what its owner references lead to.
    pub(crate) async fn owned_contents(
        &self,
        read: Read,
        stack: String,
        (uid, address, finalizers): (&str, &str, &[String]),
    ) -> Result<Contents> {
        let _ = address;
        let read = read.await;
        let read = read.as_ref().as_ref().map_err(again)?;
        let mut going = Going::new(self, stack).await?;
        let roots = BTreeSet::from([uid.to_owned()]);
        going
            .name(read, read.owned_by(&roots), false, &roots)
            .await?;
        Ok(Contents {
            objects: going.objects,
            unseen: going.unseen,
            spared: read.unseen.clone(),
            waits: Vec::new(),
            acts: acting(finalizers, false),
        })
    }

    /// Delete the namespaced object `uid` of `namespace` so that nothing in
    /// the namespace that could not be looked into follows it, if anything
    /// could not: it, and everything that goes with it as a plan names it,
    /// each with `Orphan`, owners before what they own. `Ok(false)` when
    /// everything could be looked into, and an ordinary deletion follows
    /// only what was seen.
    pub(crate) async fn delete_alone(
        &self,
        namespace: &str,
        (group, kind, name, uid): (&str, &str, &str, &str),
        delete: impl AsyncFnOnce() -> Result<()>,
    ) -> Result<bool> {
        let read = self.namespace_read(namespace).await;
        let read = read.as_ref().as_ref().map_err(again)?;
        if read.unseen.is_empty() {
            return Ok(false);
        }
        let tokens = if (group, kind) == ("", "ServiceAccount") {
            self.tokens(namespace, name, uid).await?.unwrap_or_default()
        } else {
            Vec::new()
        };
        let taken = Taken::of(read, (group, kind, name, uid), &tokens, false);
        // What a controller deletes by name goes; anything else only once
        // all its owners go, as the garbage collector would have it.
        let mut going: BTreeSet<&str> = BTreeSet::from([uid]);
        going.extend(taken.by_name.iter().map(|object| object.uid.as_str()));
        loop {
            let before = going.len();
            for object in &taken.found {
                // An owner this read did not find is taken to stay: never
                // delete more than the garbage collector would.
                let all = object
                    .owners
                    .iter()
                    .all(|owner| going.contains(owner.uid.as_str()));
                if !object.owners.is_empty() && all && !going.contains(object.uid.as_str()) {
                    going.insert(&object.uid);
                }
            }
            if going.len() == before {
                break;
            }
        }
        // Each is deleted with Orphan: what names it as owner must stay,
        // so the garbage collector must know every kind that might.
        let uids: BTreeSet<String> = going.iter().map(|uid| (*uid).to_owned()).collect();
        self.orphan_safe(&uids, &key(group, kind, Some(namespace), name))
            .await?;
        delete().await?;
        let client = self.session().await?.client.clone();
        // Owners first, so that no controller makes again what goes.
        let mut order: Vec<&Listed> = taken
            .by_name
            .iter()
            .chain(&taken.found)
            .copied()
            .filter(|object| object.uid != uid && going.contains(object.uid.as_str()))
            .collect();
        order.dedup_by(|a, b| a.uid == b.uid);
        let depth = |object: &Listed| {
            let mut depth = 0;
            let mut at = object;
            while let Some(owner) = at.owners.iter().find_map(|owner| read.by_uid(&owner.uid)) {
                depth += 1;
                at = owner;
                if depth > read.objects.len() {
                    break;
                }
            }
            depth
        };
        order.sort_by_key(|object| depth(object));
        for object in order {
            let api = Api::<DynamicObject>::namespaced_with(
                client.clone(),
                namespace,
                &read.kinds[object.resource],
            );
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    uid: Some(object.uid.clone()),
                    resource_version: None,
                }),
                ..DeleteParams::orphan()
            };
            match api.delete(&object.name, &params).await {
                Ok(_) => {}
                Err(kube::Error::Api(status)) if matches!(status.code, 404 | 409) => {}
                Err(error) => return Err(classify(error)),
            }
        }
        Ok(true)
    }
}

/// How long after a kind is served the garbage collector may still not
/// watch it. kube-controller-manager rereads discovery for the garbage
/// collector every 30 seconds, counted from the end of the last read and
/// sync (`const syncPeriod = 30 * time.Second`, run by
/// `wait.UntilWithContext`, which slides), and a sync that starts watching
/// new kinds waits up to one more period for their caches:
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.4/cmd/kube-controller-manager/app/core.go#L734-L746>,
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/garbagecollector/garbagecollector.go#L190-L264>.
/// Until it watches a kind, its objects are not in the garbage
/// collector's graph: deleting their owner with `Orphan` does not orphan
/// them, and once it watches the kind it deletes them for a dangling
/// owner. Two periods, and a few seconds for the read and the first list.
pub(crate) const UNWATCHED: std::time::Duration = std::time::Duration::from_secs(65);

impl Kubernetes {
    /// Wait, while any definition was served less than [`UNWATCHED`]
    /// ago and one of its objects names one of `uids` as owner, before
    /// `what` is deleted with `Orphan`: until the garbage collector
    /// watches that kind, the object would go with its owner rather than
    /// stay. One that could not be listed may: the deletion waits for it
    /// too. Only a definition that young costs a wait; a deployer that may
    /// not list definitions cannot tell, and does not wait.
    pub(crate) async fn orphan_safe(&self, uids: &BTreeSet<String>, what: &str) -> Result<()> {
        use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
        let client = self.session().await?.client.clone();
        let definitions = match Api::<CustomResourceDefinition>::all(client.clone())
            .list(&ListParams::default())
            .await
        {
            Ok(list) => list.items,
            Err(kube::Error::Api(status)) if status.code == 403 => return Ok(()),
            Err(error) => return Err(classify(error)),
        };
        for definition in definitions {
            let Some(age) = established_age(&definition) else {
                continue;
            };
            if age >= UNWATCHED.as_secs() {
                continue;
            }
            let spec = &definition.spec;
            let Some(version) = spec
                .versions
                .iter()
                .find(|version| version.served && version.storage)
                .or_else(|| spec.versions.iter().find(|version| version.served))
            else {
                continue;
            };
            let resource = ApiResource {
                group: spec.group.clone(),
                version: version.name.clone(),
                api_version: format!("{}/{}", spec.group, version.name),
                kind: spec.names.kind.clone(),
                plural: spec.names.plural.clone(),
            };
            let named = match Api::<DynamicObject>::all_with(client.clone(), &resource)
                .list_metadata(&ListParams::default())
                .await
            {
                Ok(list) => list.items.iter().any(|object| {
                    object
                        .metadata
                        .owner_references
                        .iter()
                        .flatten()
                        .any(|owner| uids.contains(&owner.uid))
                }),
                Err(kube::Error::Api(status)) if status.code == 404 => false,
                Err(_) => true,
            };
            if named {
                let name = definition.metadata.name.unwrap_or_default();
                return Err(Error::not_ready(format!(
                    "deleting {what} with Orphan waits {}s more: the garbage collector starts to watch a kind up to {}s after it is served, and {name}, served {age}s ago, has objects that may name it as owner, which would go with it rather than stay",
                    UNWATCHED.as_secs() - age,
                    UNWATCHED.as_secs(),
                )));
            }
        }
        Ok(())
    }

    /// Wait, while the definition `name` was served less than
    /// [`UNWATCHED`] ago and has custom resources, before it is deleted:
    /// its custom resources go with it, but what they own goes only with
    /// them once the garbage collector watches their kind, and a kind that
    /// stops being served first is never watched, so what they own would
    /// stay for good.
    pub(crate) async fn definition_safe(&self, name: &str, spec: &serde_json::Value) -> Result<()> {
        use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
        let client = self.session().await?.client.clone();
        let Some(definition) = Api::<CustomResourceDefinition>::all(client.clone())
            .get_opt(name)
            .await
            .map_err(classify)?
        else {
            return Ok(());
        };
        let Some(age) = established_age(&definition) else {
            return Ok(());
        };
        if age >= UNWATCHED.as_secs() {
            return Ok(());
        }
        let mut found = Going::new(self, String::new()).await?;
        found.definition(self, spec).await?;
        if found.objects.is_empty() && found.unseen.is_empty() {
            return Ok(());
        }
        Err(Error::not_ready(format!(
            "deleting {name} waits {}s more: the garbage collector starts to watch a kind up to {}s after it is served, and deletes what a custom resource owns only once it does",
            UNWATCHED.as_secs() - age,
            UNWATCHED.as_secs(),
        )))
    }

    /// Whether each object at `addresses`, as [`key`] gives them, is still
    /// there and not being deleted. A kind the server no longer serves has
    /// no objects; one that may not be read may still be there.
    pub(crate) async fn present(&self, addresses: &[String]) -> Result<Vec<bool>> {
        let client = self.session().await?.client.clone();
        let discovered = discover(&client).await?;
        let mut there = Vec::new();
        for address in addresses {
            let mut parts = address.splitn(4, '/');
            let (Some(group), Some(kind), Some(namespace), Some(name)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                there.push(true);
                continue;
            };
            let group = if group == "core" { "" } else { group };
            let namespaced = namespace != "-";
            let resource = discovered
                .kinds
                .iter()
                .filter(|_| namespaced)
                .chain(discovered.cluster.iter().filter(|_| !namespaced))
                .find(|resource| resource.group == group && resource.kind == kind);
            let Some(resource) = resource else {
                there.push(discovered.stale.contains(group));
                continue;
            };
            let api = if namespaced {
                Api::<DynamicObject>::namespaced_with(client.clone(), namespace, resource)
            } else {
                Api::<DynamicObject>::all_with(client.clone(), resource)
            };
            there.push(match api.get_metadata_opt(name).await {
                Ok(Some(found)) => found.metadata.deletion_timestamp.is_none(),
                Ok(None) => false,
                Err(_) => true,
            });
        }
        Ok(there)
    }
}

/// How many seconds ago a definition was established, by the API server's
/// clock as its condition says it and this machine's now.
fn established_age(
    definition: &k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition,
) -> Option<u64> {
    let established = definition
        .status
        .as_ref()?
        .conditions
        .iter()
        .flatten()
        .find(|condition| condition.type_ == "Established" && condition.status == "True")?;
    let since = established.last_transition_time.clone()?;
    let now = k8s_openapi::jiff::Timestamp::now();
    Some(now.duration_since(since.0).as_secs().max(0) as u64)
}

/// The UID of `live`, if there is one.
fn live_uid(live: Option<&DynamicObject>) -> String {
    live.and_then(|live| live.metadata.uid.clone())
        .unwrap_or_default()
}

/// The old revisions of a StatefulSet's or a DaemonSet's template that its
/// controller deletes once a write leaves it as `after`: those beyond its
/// history limit, oldest first, that no current or updating pod uses. A
/// write that changes the template makes every revision there now old.
/// See the StatefulSet controller's truncateHistory,
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/statefulset/stateful_set_control.go>,
/// and the DaemonSet controller's cleanupHistory,
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/daemon/update.go>.
async fn revisions(
    client: &Client,
    namespace: &str,
    after: &DynamicObject,
    live: &DynamicObject,
) -> Result<Vec<String>> {
    let uid = live_uid(Some(live));
    let api = Api::<k8s_openapi::api::apps::v1::ControllerRevision>::namespaced(
        client.clone(),
        namespace,
    );
    let mut revisions: Vec<_> = api
        .list(&ListParams::default())
        .await
        .map_err(classify)?
        .items
        .into_iter()
        .filter(|revision| controlled_by(&revision.metadata, &uid))
        .filter(|revision| revision.metadata.deletion_timestamp.is_none())
        .collect();
    revisions.sort_by(|a, b| (a.revision, &a.metadata.name).cmp(&(b.revision, &b.metadata.name)));
    let changed = after.data["spec"]["template"] != live.data["spec"]["template"];
    let mut kept: BTreeSet<String> = BTreeSet::new();
    if !changed {
        let status = &live.data["status"];
        for field in ["currentRevision", "updateRevision"] {
            kept.extend(status[field].as_str().map(str::to_owned));
        }
        let pods = Api::<Pod>::namespaced(client.clone(), namespace)
            .list(&ListParams::default())
            .await
            .map_err(classify)?;
        let hashes: BTreeSet<String> = pods
            .items
            .iter()
            .filter(|pod| controlled_by(&pod.metadata, &uid))
            .filter_map(|pod| {
                pod.metadata
                    .labels
                    .as_ref()?
                    .get("controller-revision-hash")
                    .cloned()
            })
            .collect();
        for revision in &revisions {
            let name = revision.metadata.name.clone().unwrap_or_default();
            let hash = revision
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get("controller-revision-hash"));
            if hashes.contains(&name) || hash.is_some_and(|hash| hashes.contains(hash)) {
                kept.insert(name);
            }
        }
        // The newest revision is the one the template has now.
        if let Some(newest) = revisions.last() {
            kept.insert(newest.metadata.name.clone().unwrap_or_default());
        }
    }
    let history: Vec<_> = revisions
        .iter()
        .filter(|revision| !kept.contains(revision.metadata.name.as_deref().unwrap_or_default()))
        .collect();
    let limit = after.data["spec"]["revisionHistoryLimit"]
        .as_u64()
        .unwrap_or(10) as usize;
    Ok(history
        .iter()
        .take(history.len().saturating_sub(limit))
        .filter_map(|revision| revision.metadata.uid.clone())
        .collect())
}

/// Whether `meta` names `uid` as its controller.
fn controlled_by(meta: &ObjectMeta, uid: &str) -> bool {
    meta.owner_references
        .iter()
        .flatten()
        .any(|owner| owner.controller == Some(true) && owner.uid == uid)
}

/// The old ReplicaSets of a Deployment that its controller deletes once a
/// write leaves it as `after`: those beyond its history limit, oldest
/// revision first. The ReplicaSet whose template the new one has stays as
/// the new one; every other is old, and goes once scaled to nothing. See
/// cleanupDeployment,
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/deployment/sync.go>.
async fn replica_sets(
    client: &Client,
    namespace: &str,
    after: &DynamicObject,
    live: &DynamicObject,
) -> Result<Vec<String>> {
    let uid = live_uid(Some(live));
    let api = Api::<k8s_openapi::api::apps::v1::ReplicaSet>::namespaced(client.clone(), namespace);
    let template = &after.data["spec"]["template"];
    let mut old: Vec<_> = api
        .list(&ListParams::default())
        .await
        .map_err(classify)?
        .items
        .into_iter()
        .filter(|set| controlled_by(&set.metadata, &uid))
        .filter(|set| set.metadata.deletion_timestamp.is_none())
        .filter(|set| {
            let Some(mut own) = set
                .spec
                .as_ref()
                .and_then(|spec| spec.template.as_ref())
                .and_then(|template| serde_json::to_value(template).ok())
            else {
                return true;
            };
            if let Some(labels) = own["metadata"]["labels"].as_object_mut() {
                labels.remove("pod-template-hash");
            }
            !same_template(&own, template)
        })
        .collect();
    let revision = |set: &k8s_openapi::api::apps::v1::ReplicaSet| {
        set.metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get("deployment.kubernetes.io/revision"))
            .and_then(|revision| revision.parse::<u64>().ok())
            .unwrap_or(0)
    };
    old.sort_by_key(revision);
    let limit = after.data["spec"]["revisionHistoryLimit"]
        .as_u64()
        .unwrap_or(10) as usize;
    Ok(old
        .iter()
        .take(old.len().saturating_sub(limit))
        .filter_map(|set| set.metadata.uid.clone())
        .collect())
}

/// Whether two pod templates are the same, as the server stores them:
/// what one leaves out and the other has empty is the same.
fn same_template(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    fn bare(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.iter()
                    .filter(|(_, value)| {
                        !matches!(value, serde_json::Value::Null)
                            && value.as_object().is_none_or(|map| !map.is_empty())
                            && value.as_array().is_none_or(|list| !list.is_empty())
                    })
                    .map(|(key, value)| (key.clone(), bare(value)))
                    .collect(),
            ),
            serde_json::Value::Array(list) => {
                serde_json::Value::Array(list.iter().map(bare).collect())
            }
            other => other.clone(),
        }
    }
    bare(a) == bare(b)
}

/// The finished Jobs of a CronJob that its controller deletes once a
/// write leaves it as `after`: the oldest by start beyond each history
/// limit, the successful and the failed apart. See removeOldestJobs,
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/cronjob/cronjob_controllerv2.go>.
async fn runs(
    client: &Client,
    namespace: &str,
    after: &DynamicObject,
    live: &DynamicObject,
) -> Result<Vec<String>> {
    let uid = live_uid(Some(live));
    let api = Api::<k8s_openapi::api::batch::v1::Job>::namespaced(client.clone(), namespace);
    let jobs: Vec<_> = api
        .list(&ListParams::default())
        .await
        .map_err(classify)?
        .items
        .into_iter()
        .filter(|job| controlled_by(&job.metadata, &uid))
        .filter(|job| job.metadata.deletion_timestamp.is_none())
        .collect();
    let mut condemned = Vec::new();
    for (status, field, default) in [
        ("Complete", "successfulJobsHistoryLimit", 3),
        ("Failed", "failedJobsHistoryLimit", 1),
    ] {
        let mut finished: Vec<_> = jobs
            .iter()
            .filter(|job| {
                let value = serde_json::to_value(&job.status).unwrap_or_default();
                crate::object::finished(&value, status)
            })
            .collect();
        // The oldest start first, and one that never started last.
        finished.sort_by(|a, b| {
            let start = |job: &k8s_openapi::api::batch::v1::Job| {
                job.status
                    .as_ref()
                    .and_then(|status| status.start_time.clone())
            };
            match (start(a), start(b)) {
                (Some(a_start), Some(b_start)) if a_start != b_start => a_start.0.cmp(&b_start.0),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                _ => a.metadata.name.cmp(&b.metadata.name),
            }
        });
        let limit = after.data["spec"][field].as_u64().unwrap_or(default) as usize;
        condemned.extend(
            finished
                .iter()
                .take(finished.len().saturating_sub(limit))
                .filter_map(|job| job.metadata.uid.clone()),
        );
    }
    Ok(condemned)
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

    fn labeled(name: &str, label: &str, value: &str) -> ObjectMeta {
        ObjectMeta {
            labels: Some(BTreeMap::from([(label.to_owned(), value.to_owned())])),
            ..meta(name, vec![])
        }
    }

    /// Every row of the table leaves out what it says and nothing more: the
    /// same kind made by a person, or owned without being controlled, or
    /// without the label of the controller that makes it, is named.
    #[test]
    fn each_row_leaves_out_what_it_says_and_nothing_more() {
        let pod = controlled_by("Pod", "v1", "web-7d9-abc");
        let set = controlled_by("ReplicaSet", "apps/v1", "web-7d9");
        let deployment = controlled_by("Deployment", "apps/v1", "web");
        let cron = controlled_by("CronJob", "batch/v1", "nightly");
        let stateful = controlled_by("StatefulSet", "apps/v1", "db");
        let node = controlled_by("Node", "v1", "node-1");
        let mut loose = controlled_by("Deployment", "apps/v1", "web");
        loose.controller = None;
        let mut pod_claim = meta("web-7d9-abc-gpu", vec![pod.clone()]);
        pod_claim.annotations = Some(BTreeMap::from([(
            "resource.kubernetes.io/pod-claim-name".to_owned(),
            "gpu".to_owned(),
        )]));
        let slices = "endpointslice.kubernetes.io/managed-by";
        let cases: Vec<(&str, &str, ObjectMeta, bool)> = vec![
            ("", "Event", meta("pod.1", vec![]), true),
            ("events.k8s.io", "Event", meta("pod.1", vec![]), true),
            ("metrics.k8s.io", "PodMetrics", meta("api-1", vec![]), true),
            (
                "",
                "Endpoints",
                labeled(
                    "api",
                    "endpoints.kubernetes.io/managed-by",
                    "endpoint-controller",
                ),
                true,
            ),
            // The Endpoints of a Service without a selector, made by hand.
            ("", "Endpoints", meta("db", vec![]), false),
            (
                "discovery.k8s.io",
                "EndpointSlice",
                labeled("api-x1", slices, "endpointslice-controller.k8s.io"),
                true,
            ),
            (
                "discovery.k8s.io",
                "EndpointSlice",
                labeled("db-x1", slices, "endpointslicemirroring-controller.k8s.io"),
                true,
            ),
            (
                "discovery.k8s.io",
                "EndpointSlice",
                meta("db-external", vec![]),
                false,
            ),
            (
                "networking.k8s.io",
                "IPAddress",
                labeled(
                    "10.96.0.10",
                    "ipaddress.kubernetes.io/managed-by",
                    "ipallocator.k8s.io",
                ),
                true,
            ),
            (
                "networking.k8s.io",
                "IPAddress",
                meta("10.96.0.11", vec![]),
                false,
            ),
            (
                "apiregistration.k8s.io",
                "APIService",
                labeled(
                    "v1.probe.example",
                    "kube-aggregator.kubernetes.io/automanaged",
                    "true",
                ),
                true,
            ),
            (
                "apiregistration.k8s.io",
                "APIService",
                meta("v1.metrics", vec![]),
                false,
            ),
            (
                "coordination.k8s.io",
                "Lease",
                meta("node-1", vec![node]),
                true,
            ),
            (
                "coordination.k8s.io",
                "Lease",
                meta("leader", vec![]),
                false,
            ),
            (
                "apps",
                "ControllerRevision",
                meta("db-1", vec![stateful]),
                true,
            ),
            ("apps", "ControllerRevision", meta("by-hand", vec![]), false),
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
            (
                "",
                "PersistentVolumeClaim",
                meta("data", vec![pod.clone()]),
                false,
            ),
            (
                "",
                "PersistentVolumeClaim",
                meta("files-db-0", vec![]),
                false,
            ),
            ("resource.k8s.io", "ResourceClaim", pod_claim, true),
            (
                "resource.k8s.io",
                "ResourceClaim",
                meta("gpu", vec![pod]),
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

    /// Kubernetes' own finalizers are known, a driver's attacher by its
    /// prefix; any other is someone's controller.
    #[test]
    fn only_kubernetes_own_finalizers_are_known() {
        let finalizers: Vec<String> = [
            "kubernetes.io/pvc-protection",
            "external-attacher/ebs-csi-aws-com",
            "foregroundDeletion",
            "review.example/drop-database",
            "kubernetes.io/pvc-protection-extra",
        ]
        .map(str::to_owned)
        .to_vec();
        let found: Vec<&String> = foreign(&finalizers).collect();
        assert_eq!(
            found,
            [
                "review.example/drop-database",
                "kubernetes.io/pvc-protection-extra"
            ]
        );
    }

    fn listed_object(name: &str, kind: &str, owners: &[&str], unnamed: bool) -> Listed {
        Listed {
            group: String::new(),
            kind: kind.into(),
            name: name.into(),
            address: key("", kind, Some("shop"), name),
            uid: format!("{name}-uid"),
            owners: owners
                .iter()
                .map(|owner| OwnerRef {
                    uid: format!("{owner}-uid"),
                    group: String::new(),
                    kind: "Thing".into(),
                    name: (*owner).into(),
                })
                .collect(),
            unnamed,
            volume: None,
            content: None,
            finalizers: Vec::new(),
            deleting: false,
            marks: None,
            resource: 0,
        }
    }

    fn shop() -> Namespaced {
        Namespaced {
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
                listed_object("direct", "Secret", &["web"], false),
            ],
            ..Namespaced::default()
        }
    }

    /// What a deletion takes is found through any number of links, and
    /// through what is not named, in whatever order a namespace lists its
    /// objects: here each one comes before what owns it. The root itself
    /// and what only another object owns are not found.
    #[test]
    fn owner_references_are_followed_through_every_link() {
        let read = shop();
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
                "shared-uid",
                "direct-uid",
            ]
        );
    }

    /// Each object goes with its owners: through what is not named, to the
    /// first that is, and with an owner outside the namespace only while
    /// that owner exists.
    #[test]
    fn what_else_must_go_is_each_owner_that_is_named() {
        let read = shop();
        let at = |name: &str| read.objects.iter().find(|o| o.name == name).unwrap();
        let none = HashMap::new();
        assert_eq!(
            conditions(&read, at("note"), &none, &BTreeSet::new()),
            ["core/Deployment/shop/web"]
        );
        assert_eq!(
            conditions(&read, at("note-copy"), &none, &BTreeSet::new()),
            ["core/Secret/shop/note"]
        );
        // An owner that is gone does not hold it back; one that exists does.
        assert_eq!(
            conditions(&read, at("shared"), &none, &BTreeSet::new()),
            ["core/Deployment/shop/web"]
        );
        let outside = HashMap::from([(
            "elsewhere-uid".to_owned(),
            Outside::At("core/Thing/-/elsewhere".to_owned()),
        )]);
        assert_eq!(
            conditions(&read, at("shared"), &outside, &BTreeSet::new()),
            ["core/Deployment/shop/web", "core/Thing/-/elsewhere"]
        );
    }

    /// What Kubernetes puts in every namespace, and an owner that may be
    /// there unseen, keep what they own: each is a condition, never
    /// passed through. What is being deleted already is none, and nor is
    /// what the deletion itself takes.
    #[test]
    fn some_owners_keep_what_they_own() {
        let mut read = shop();
        let account = listed_object("default", "ServiceAccount", &[], true);
        let mut leaving = listed_object("leaving", "ConfigMap", &[], false);
        leaving.deleting = true;
        leaving.unnamed = true;
        read.objects.extend([
            account,
            leaving,
            listed_object("parent", "ConfigMap", &[], false),
            listed_object("both", "Secret", &["parent", "default", "leaving"], false),
            listed_object("hidden", "Secret", &["parent", "widget"], false),
        ]);
        let at = |name: &str| read.objects.iter().find(|o| o.name == name).unwrap();
        let none = HashMap::new();
        assert_eq!(
            conditions(&read, at("both"), &none, &BTreeSet::new()),
            [
                "core/ConfigMap/shop/parent",
                "core/ServiceAccount/shop/default"
            ]
        );
        let parent = BTreeSet::from(["parent-uid".to_owned()]);
        assert_eq!(
            conditions(&read, at("both"), &none, &parent),
            ["core/ServiceAccount/shop/default"]
        );
        let unseen = HashMap::from([(
            "widget-uid".to_owned(),
            Outside::Stays("x.example/Widget/shop/widget".to_owned()),
        )]);
        assert_eq!(
            conditions(&read, at("hidden"), &unseen, &parent),
            ["x.example/Widget/shop/widget"]
        );
        let kind = |group: &str, kind: &str| ApiResource {
            group: group.into(),
            version: "v1".into(),
            api_version: api_version(group, "v1"),
            kind: kind.into(),
            plural: format!("{}s", kind.to_lowercase()),
        };
        read.kinds.extend([
            kind("", "ConfigMap"),
            kind("x.example", "Widget"),
            kind("z.example", "Thing"),
        ]);
        // Served and listed in full: an owner not found is gone.
        assert!(!read.unseen_owner("", "ConfigMap"));
        assert!(!read.unseen_owner("x.example", "Widget"));
        // Its list was refused, its group's discovery is stale, or it is
        // not served: it may be there.
        read.refused
            .insert(("x.example".to_owned(), "Widget".to_owned()));
        read.stale.insert("z.example".to_owned());
        assert!(read.unseen_owner("x.example", "Widget"));
        assert!(read.unseen_owner("z.example", "Thing"));
        assert!(read.unseen_owner("y.example", "Gadget"));
    }

    /// What a Service's and a ServiceAccount's controllers delete by name
    /// is kept apart from what owner references lead to, so that it goes
    /// whatever else owns it.
    #[test]
    fn what_controllers_delete_by_name_is_apart() {
        let mut read = shop();
        read.objects.extend([
            listed_object("db", "Endpoints", &["keep"], false),
            listed_object("builder-token", "Secret", &["keep"], false),
            listed_object("token-note", "ConfigMap", &["builder-token"], false),
        ]);
        let service = Taken::of(&read, ("", "Service", "db", "db-svc-uid"), &[], false);
        assert_eq!(
            service
                .by_name
                .iter()
                .map(|o| o.name.as_str())
                .collect::<Vec<_>>(),
            ["db"]
        );
        assert!(service.found.is_empty());
        let tokens = ["builder-token-uid".to_owned()];
        let account = Taken::of(
            &read,
            ("", "ServiceAccount", "builder", "builder-uid"),
            &tokens,
            false,
        );
        let names = |list: &[&Listed]| list.iter().map(|o| o.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&account.by_name), ["builder-token"]);
        assert_eq!(names(&account.found), ["token-note"]);
    }

    /// Another stack's marks name it; this stack's do not.
    #[test]
    fn only_another_stacks_marks_hold() {
        assert_eq!(held(Some("shop/prod"), "shop/prod"), None);
        assert_eq!(held(None, "shop/prod"), None);
        assert_eq!(
            held(Some("orders/prod"), "shop/prod").as_deref(),
            Some("stack orders, stage prod")
        );
        assert_eq!(
            held(Some("shop/test"), "shop/prod").as_deref(),
            Some("stack shop, stage test")
        );
    }

    /// A volume holds data when its reclaim policy deletes or scrubs it;
    /// a volume made by hand says nothing and is retained.
    #[test]
    fn a_volume_loses_data_by_its_reclaim_policy() {
        assert_eq!(reclaimed(Some("Delete")), Some("the data in it"));
        assert!(reclaimed(Some("Recycle")).is_some_and(|loss| loss.contains("Recycle")));
        assert_eq!(reclaimed(Some("Retain")), None);
        assert_eq!(reclaimed(None), None);
    }

    /// Only a finalizer no part of Kubernetes sets acts, and not on what is
    /// being deleted already.
    #[test]
    fn only_foreign_finalizers_act() {
        let finalizers = [
            "kubernetes.io/pvc-protection".to_owned(),
            "ingress.k8s.aws/resources".to_owned(),
        ];
        assert_eq!(
            acting(&finalizers, false),
            ["finalizer ingress.k8s.aws/resources"]
        );
        assert!(acting(&finalizers, true).is_empty());
    }

    /// Two pod templates are the same as the server stores them: an empty
    /// list or map, or a null, is the same as none, and any value differs.
    #[test]
    fn templates_compare_as_stored() {
        let a = serde_json::json!({"metadata":{"labels":{"app":"web"},"annotations":{}},
            "spec":{"containers":[{"name":"c","image":"x","env":[]}]}});
        let b = serde_json::json!({"metadata":{"labels":{"app":"web"}},
            "spec":{"containers":[{"name":"c","image":"x","args":null}]}});
        assert!(same_template(&a, &b));
        let c = serde_json::json!({"metadata":{"labels":{"app":"web"}},
            "spec":{"containers":[{"name":"c","image":"y"}]}});
        assert!(!same_template(&a, &c));
    }

    /// A rolling Deployment that makes way for its replacement takes only
    /// what its ReplicaSets and pods take: what names it as owner itself
    /// stays.
    #[test]
    fn a_handover_takes_only_what_its_replica_sets_take() {
        let read = shop();
        let names = |taken: Taken<'_>| -> Vec<String> {
            taken.found.iter().map(|o| o.name.clone()).collect()
        };
        let removed = Taken::of(&read, ("apps", "Deployment", "web", "web-uid"), &[], false);
        assert!(names(removed).contains(&"direct".to_owned()));
        let handover = names(Taken::of(
            &read,
            ("apps", "Deployment", "web", "web-uid"),
            &[],
            true,
        ));
        assert!(!handover.contains(&"direct".to_owned()), "{handover:?}");
        assert!(!handover.contains(&"shared".to_owned()), "{handover:?}");
        assert!(handover.contains(&"note".to_owned()), "{handover:?}");
    }

    /// A scale-down under `whenScaled: Delete` condemns the claims of each
    /// ordinal the set no longer has, of every template; a move of its
    /// ordinals too; under `Retain`, or growing, nothing.
    #[test]
    fn a_scale_down_condemns_the_claims_of_the_ordinals_it_drops() {
        let spec = |replicas: u64, start: u64, scaled: &str| {
            serde_json::json!({"replicas": replicas, "ordinals": {"start": start},
                "persistentVolumeClaimRetentionPolicy": {"whenScaled": scaled},
                "volumeClaimTemplates": [{"metadata": {"name": "files"}},
                    {"metadata": {"name": "logs"}}]})
        };
        let names = |set: BTreeSet<String>| set.into_iter().collect::<Vec<_>>();
        assert_eq!(
            names(condemned(
                &spec(1, 0, "Delete"),
                &spec(3, 0, "Delete"),
                "db"
            )),
            ["files-db-1", "files-db-2", "logs-db-1", "logs-db-2"]
        );
        assert_eq!(
            names(condemned(
                &spec(2, 1, "Delete"),
                &spec(2, 0, "Retain"),
                "db"
            )),
            ["files-db-0", "logs-db-0"]
        );
        assert!(condemned(&spec(1, 0, "Retain"), &spec(3, 0, "Delete"), "db").is_empty());
        assert!(condemned(&spec(3, 0, "Delete"), &spec(1, 0, "Delete"), "db").is_empty());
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
