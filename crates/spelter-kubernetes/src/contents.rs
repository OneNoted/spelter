use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures_util::future::join_all;
use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim};
use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::{
    CustomResourceDefinition, CustomResourceDefinitionSpec,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::{
    Api, Client,
    api::{ApiResource, DeleteParams, DynamicObject, ListParams, Preconditions},
};
use spelter::{Contents, DeleteReason, Error, Inside, Result, Unseen};

use crate::cascade::{Found, Going, Graph, Listing, Node, Outside, Owner, Stored, Wants};
use crate::manifest::{STACK, key};
use crate::object::classify;
use crate::{Kubernetes, ObjectAttrs, ObjectProps};

#[derive(Debug)]
pub(crate) struct Unnamed {
    group: &'static str,
    kind: &'static str,
    when: When,
    #[allow(dead_code)]
    why: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
enum When {
    Always,
    Named(&'static str),
    Controlled,
    Labeled(&'static str, &'static [&'static str]),
}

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
];

#[derive(Debug)]
pub(crate) struct Finalizer {
    name: &'static str,
    prefix: bool,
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

fn act(finalizer: &str) -> String {
    format!("finalizer {finalizer}")
}

pub(crate) fn acting(finalizers: &[String], deleting: bool) -> Vec<String> {
    if deleting {
        return Vec::new();
    }
    foreign(finalizers)
        .map(|finalizer| act(finalizer))
        .collect()
}

pub(crate) fn held(marks: Option<&str>, ours: &str) -> Option<String> {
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

fn listed(group: &str, kind: &str) -> bool {
    !UNNAMED
        .iter()
        .any(|row| row.when == When::Always && row.kind_is(group, kind))
}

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
                When::Labeled(label, values) => meta
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get(label))
                    .is_some_and(|value| values.contains(&value.as_str())),
            }
    })
}

fn resource_name(resource: &ApiResource) -> String {
    if resource.group.is_empty() {
        resource.plural.clone()
    } else {
        format!("{}.{}", resource.plural, resource.group)
    }
}

fn objects_of(resource: &ApiResource) -> String {
    format!(
        "the {} objects ({})",
        resource.kind,
        resource_name(resource)
    )
}

pub(crate) fn kind_of(group: &str, kind: &str) -> String {
    format!("{}/{kind}", if group.is_empty() { "core" } else { group })
}

const LIST_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

async fn list_kind<T, F: std::future::Future<Output = std::result::Result<T, kube::Error>>>(
    list: impl Fn() -> F,
) -> std::result::Result<std::result::Result<T, kube::Error>, tokio::time::error::Elapsed> {
    tokio::time::timeout(LIST_LIMIT, async {
        for delay in [100, 400, 1000] {
            match list().await {
                Err(kube::Error::Api(status)) if matches!(status.code, 429 | 503) => {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
                answer => return answer,
            }
        }
        list().await
    })
    .await
}

fn read_list<T>(
    result: std::result::Result<
        std::result::Result<Vec<T>, kube::Error>,
        tokio::time::error::Elapsed,
    >,
    resource: &ApiResource,
    namespace: Option<&str>,
    unseen: &mut Vec<Unseen>,
) -> Result<Option<Vec<T>>> {
    let scope =
        || namespace.map_or_else(|| "every namespace".into(), |ns| format!("namespace {ns}"));
    let what = || format!("{} in {}", objects_of(resource), scope());
    unseen.push(match result {
        Ok(Ok(items)) => return Ok(Some(items)),
        Ok(Err(kube::Error::Api(status))) if status.code==404 || (status.code==405 && namespace.is_some()) => return Ok(Some(Vec::new())),
        Ok(Err(error)) => {
            let what = match namespace {
                Some(ns) if resource.group.is_empty() && resource.kind == "PersistentVolumeClaim" => format!("the PersistentVolumeClaims in namespace {ns}"),
                _ => what(),
            };
            refused(error,what)?
        },
        Err(_) => Unseen {
            what: what(),
            why: format!("the API server did not answer the list request within {}s. Check the kind's storage and conversion webhook",LIST_LIMIT.as_secs()),
        }
    });
    Ok(None)
}

fn refused(error: kube::Error, what: String) -> std::result::Result<Unseen, Error> {
    match &error {
        kube::Error::Api(status) if status.code == 403 => Ok(Unseen {
            what,
            why: "this identity may not list them".into(),
        }),
        kube::Error::Api(status) if status.code == 429 => Ok(Unseen {
            what,
            why: "the API server is not ready to list this kind (429 Too Many Requests). Check its storage and conversion webhook".into(),
        }),
        kube::Error::Api(status) if status.code == 503 => Ok(Unseen {
            what,
            why: "the API server could not serve this kind (503 Service Unavailable). Check its storage and conversion webhook".into(),
        }),
        _ => Err(classify(error)),
    }
}

#[derive(Default)]
pub(crate) struct Discovered {
    kinds: Vec<ApiResource>,
    cluster: Vec<ApiResource>,
    unseen: Vec<Unseen>,
    stale: BTreeSet<String>,
}

pub(crate) fn node(group: &str, kind: &str, meta: &ObjectMeta, data: &serde_json::Value) -> Node {
    let name = meta.name.clone().unwrap_or_default();
    let volumes = data["spec"]["volumes"].as_array().into_iter().flatten();
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
    Node {
        uid: meta.uid.clone().unwrap_or_default(),
        at: key(group, kind, meta.namespace.as_deref(), &name),
        owners: meta
            .owner_references
            .iter()
            .flatten()
            .map(|owner| Owner {
                uid: owner.uid.clone(),
                controller: owner.controller == Some(true),
                group: group_of(&owner.api_version),
                kind: owner.kind.clone(),
                name: owner.name.clone(),
            })
            .collect(),
        finalizers: meta.finalizers.clone().unwrap_or_default(),
        deleting: meta.deletion_timestamp.is_some(),
        machinery: unnamed(group, kind, meta).is_some(),
        marks: meta
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get(STACK).cloned()),
        mounts: volumes
            .clone()
            .filter_map(|volume| text(&volume["persistentVolumeClaim"]["claimName"]))
            .collect(),
        scratch: volumes
            .filter(|volume| volume["ephemeral"].is_object())
            .filter_map(|volume| text(&volume["name"]))
            .collect(),
        binds: text(&data["spec"]["volumeName"])
            .or_else(|| text(&data["status"]["boundVolumeSnapshotContentName"])),
        group: group.to_owned(),
        kind: kind.to_owned(),
        name,
        resource: 0,
    }
}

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

/// The aggregator returns 503 for an unavailable APIService.
/// <https://github.com/kubernetes/kubernetes/blob/v1.36.0/staging/src/k8s.io/kube-aggregator/pkg/apiserver/handler_proxy.go#L123-L126>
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

fn stale(group: &str, version: &str) -> Unseen {
    Unseen {
        what: format!("the objects of API {}", api_version(group, version)),
        why: "its API service is not available, so its discovery is stale".into(),
    }
}

fn group_of(api_version: &str) -> String {
    api_version
        .rsplit_once('/')
        .map(|(group, _)| group.to_owned())
        .unwrap_or_default()
}

const SNAPSHOTS: &str = "snapshot.storage.k8s.io";

async fn read(client: Client, namespace: String) -> Result<Listing> {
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
    let whole = |resource: &ApiResource| {
        (resource.group.is_empty()
            && matches!(resource.kind.as_str(), "PersistentVolumeClaim" | "Pod"))
            || (resource.group == SNAPSHOTS && resource.kind == "VolumeSnapshot")
    };
    let lists = kinds.iter().map(|resource| {
        let api = Api::<DynamicObject>::namespaced_with(client.clone(), &namespace, resource);
        let whole = whole(resource);
        list_kind(move || {
            let api = api.clone();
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
        })
    });
    let lists = join_all(lists).await;
    let mut nodes = Vec::new();
    for (index, (resource, list)) in kinds.iter().zip(lists).enumerate() {
        let Some(items) = read_list(list, resource, Some(&namespace), &mut unseen)
            .map_err(|error| error.context(format!("reading namespace {namespace}")))?
        else {
            forbidden.insert((resource.group.clone(), resource.kind.clone()));
            continue;
        };
        for (meta, data) in items {
            nodes.push(Node {
                resource: index,
                ..node(&resource.group, &resource.kind, &meta, &data)
            });
        }
    }
    nodes.sort_by(|a, b| a.at.cmp(&b.at));
    Ok(Listing {
        namespace,
        nodes,
        blind: unseen,
        refused: forbidden,
        stale,
        kinds,
        cluster,
    })
}

fn snapshot_contents() -> ApiResource {
    ApiResource {
        group: SNAPSHOTS.into(),
        version: "v1".into(),
        api_version: format!("{SNAPSHOTS}/v1"),
        kind: "VolumeSnapshotContent".into(),
        plural: "volumesnapshotcontents".into(),
    }
}

async fn storage(
    client: &Client,
    resource: &ApiResource,
    names: Vec<String>,
) -> Result<Vec<(String, Stored)>> {
    let names: BTreeSet<String> = names.into_iter().collect();
    let api = Api::<DynamicObject>::all_with(client.clone(), resource);
    let volume = resource.group.is_empty();
    let reads = join_all(names.iter().map(|name| api.get_opt(name))).await;
    let mut stored = Vec::new();
    for (name, found) in names.into_iter().zip(reads) {
        let answer = match found {
            Ok(Some(found)) => {
                let spec = &found.data["spec"];
                let loses = if volume {
                    reclaimed(spec["persistentVolumeReclaimPolicy"].as_str())
                } else {
                    (spec["deletionPolicy"] == "Delete").then_some("the snapshot it holds")
                };
                match loses {
                    Some(loses) => Stored::Reclaimed(
                        Box::new(node(
                            &resource.group,
                            &resource.kind,
                            &found.metadata,
                            &found.data,
                        )),
                        loses,
                    ),
                    None => Stored::Kept,
                }
            }
            Ok(None) => Stored::Kept,
            Err(kube::Error::Api(status))
                if status.code == 403 || (!volume && status.code == 404) =>
            {
                Stored::Unreadable
            }
            Err(error) => return Err(classify(error)),
        };
        stored.push((name, answer));
    }
    Ok(stored)
}

#[derive(Default)]
struct Instances {
    blind: Vec<Unseen>,
    nodes: Vec<Node>,
    listings: Vec<(Arc<Listing>, BTreeSet<String>)>,
}

impl Instances {
    fn name(&self, going: &mut Going<'_>) -> Result<()> {
        going.unseen.extend(self.blind.iter().cloned());
        for node in &self.nodes {
            going.add(going.inside(node));
        }
        for (listing, uids) in &self.listings {
            going.unseen(&listing.blind);
            going.name(listing, listing.owned_by(uids), Some(uids))?;
        }
        Ok(())
    }
}

impl Kubernetes {
    async fn fill(&self, graph: &mut Graph, wants: Wants) -> Result<()> {
        let client = self.session().await?.client.clone();
        let mut owners = BTreeMap::new();
        for (owner, resource) in wants.owners {
            owners.entry(owner.uid.clone()).or_insert((owner, resource));
        }
        let reads = owners.values().map(|(owner, resource)| {
            let api = Api::<DynamicObject>::all_with(client.clone(), resource);
            async move {
                let address = key(&owner.group, &owner.kind, None, &owner.name);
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
        graph.owners.extend(owners.into_keys().zip(answers));
        let volumes = ApiResource::erase::<PersistentVolume>(&());
        graph
            .volumes
            .extend(storage(&client, &volumes, wants.volumes).await?);
        graph
            .contents
            .extend(storage(&client, &snapshot_contents(), wants.contents).await?);
        Ok(())
    }

    pub(crate) async fn settle(
        &self,
        stack: &str,
        run: impl Fn(&mut Going<'_>) -> Result<()>,
    ) -> Result<Found> {
        let mut graph = Graph::default();
        let wants = {
            let mut going = Going::new(&graph, stack);
            run(&mut going)?;
            going.wants
        };
        if !wants.is_empty() {
            self.fill(&mut graph, wants).await?;
        }
        let mut going = Going::new(&graph, stack);
        run(&mut going)?;
        Ok(going.finish())
    }

    async fn instances(&self, spec: CustomResourceDefinitionSpec) -> Result<Instances> {
        let mut found = Instances::default();
        let namespaced = spec.scope != "Cluster";
        let Some(resource) = served(spec) else {
            return Ok(found);
        };
        let (group, kind, plural) = (&resource.group, &resource.kind, &resource.plural);
        let api = Api::<DynamicObject>::all_with(self.session().await?.client.clone(), &resource);
        let result = list_kind(|| async {
            api.list_metadata(&ListParams::default())
                .await
                .map(|l| l.items)
        })
        .await;
        let Some(mut list) = read_list(result, &resource, None, &mut found.blind)? else {
            return Ok(found);
        };
        list.sort_by_key(|o| (o.metadata.namespace.clone(), o.metadata.name.clone()));
        let mut roots: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for object in &list {
            let meta = &object.metadata;
            found
                .nodes
                .push(node(group, kind, meta, &serde_json::Value::Null));
            if let (Some(namespace), Some(uid)) =
                (meta.namespace.as_deref().filter(|_| namespaced), &meta.uid)
            {
                roots
                    .entry(namespace.to_owned())
                    .or_default()
                    .insert(uid.clone());
            }
        }
        if !namespaced && !list.is_empty() {
            found.blind.push(Unseen {
                what: format!("what the {kind} objects ({plural}.{group}) own"),
                why: "what a cluster-scoped object owns can be in any namespace, and a plan does not read them all".into(),
            });
        }
        let reads = join_all(roots.keys().map(|namespace| self.listing(namespace))).await;
        for ((_, uids), listing) in roots.into_iter().zip(reads) {
            found.listings.push((listing?, uids));
        }
        Ok(found)
    }
}

/// A volume's reclaim policy:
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

fn served(spec: CustomResourceDefinitionSpec) -> Option<ApiResource> {
    let version = spec
        .versions
        .iter()
        .find(|v| v.served && v.storage)
        .or_else(|| spec.versions.iter().find(|v| v.served))?;
    Some(ApiResource {
        version: version.name.clone(),
        api_version: format!("{}/{}", spec.group, version.name),
        group: spec.group,
        kind: spec.names.kind,
        plural: spec.names.plural,
    })
}

fn released_volume(live: &serde_json::Value, spec: &serde_json::Value) -> bool {
    matches!(
        live["status"]["phase"].as_str(),
        Some("Released" | "Failed")
    ) && live["spec"]["persistentVolumeReclaimPolicy"] != "Delete"
        && spec["persistentVolumeReclaimPolicy"] == "Delete"
}

fn replicas(spec: &serde_json::Value) -> u64 {
    spec["replicas"].as_u64().unwrap_or(1)
}

pub(crate) fn bounds_set(spec: &serde_json::Value) -> bool {
    let target = &spec["scaleTargetRef"];
    target["kind"] == "StatefulSet"
        && group_of(target["apiVersion"].as_str().unwrap_or_default()) == "apps"
}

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

struct Taken<'r> {
    found: Vec<&'r Node>,
    by_name: Vec<&'r Node>,
}

impl<'r> Taken<'r> {
    fn of(
        read: &'r Listing,
        (group, kind, name, uid): (&str, &str, &str, &str),
        tokens: &[String],
        handover: bool,
    ) -> Self {
        let mut roots = BTreeSet::from([uid.to_owned()]);
        roots.extend(tokens.iter().cloned());
        if handover {
            roots = read
                .nodes
                .iter()
                .filter(|node| node.unnamed() && node.owners.iter().any(|o| o.uid == uid))
                .map(|node| node.uid.clone())
                .collect();
        }
        let found = read.owned_by(&roots);
        let mut by_name = Vec::new();
        if !handover {
            by_name.extend(tokens.iter().filter_map(|token| read.by_uid(token)));
        }
        if (group, kind) == ("", "Service") {
            by_name.extend(
                read.nodes
                    .iter()
                    .filter(|node| node.is("", "Endpoints") && node.name == name),
            );
        }
        Taken { found, by_name }
    }
}

impl Kubernetes {
    pub(crate) async fn listing(&self, namespace: &str) -> Result<Arc<Listing>> {
        let session = self.session().await?;
        crate::cluster::per_pass(&session.listings, namespace, async {
            Ok(Arc::new(
                read(session.client.clone(), namespace.to_owned()).await?,
            ))
        })
        .await
    }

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

    async fn bound_claim(&self, live: &DynamicObject) -> Result<Vec<Inside>> {
        let claim = &live.data["spec"]["claimRef"];
        let (Some(namespace), Some(name), Some(uid)) = (
            claim["namespace"].as_str(),
            claim["name"].as_str(),
            claim["uid"].as_str(),
        ) else {
            return Ok(Vec::new());
        };
        let client = self.session().await?.client.clone();
        let api = Api::<PersistentVolumeClaim>::namespaced(client, namespace);
        Ok(match api.get_metadata_opt(name).await.map_err(classify)? {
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

    pub(crate) async fn contents_of(
        &self,
        props: &ObjectProps,
        owner: crate::object::Owner<'_>,
        attrs: Option<&ObjectAttrs>,
        reason: DeleteReason,
    ) -> Result<Contents> {
        let manifest = &props.manifest;
        let (group, kind) = (manifest.group_version().0, manifest.kind());
        if !self.definition_present(props).await? {
            return Ok(Contents::default());
        }
        let api = self.api(manifest).await?;
        let Some(live) = crate::object::existing(&api, manifest.name()).await? else {
            return Ok(Contents::default());
        };
        if !crate::object::owned(&live, owner.instance, attrs) {
            return Ok(Contents::default());
        }
        let uid = live.metadata.uid.clone().unwrap_or_default();
        let own = manifest.key();
        let stack = owner.stack();
        let mut spared = Vec::new();
        let found = if (group, kind) == ("apiextensions.k8s.io", "CustomResourceDefinition") {
            let instances = self
                .instances(serde_json::from_value(manifest.as_json()["spec"].clone())?)
                .await?;
            self.settle(&stack, |going| instances.name(going)).await?
        } else if (group, kind) == ("", "Namespace") {
            let read = self.listing(manifest.name()).await?;
            self.settle(&stack, |going| {
                going.unseen(&read.blind);
                going.name(&read, read.nodes.iter().collect(), None)
            })
            .await?
        } else if let Some(namespace) = manifest.namespace() {
            let read = self.listing(namespace).await?;
            let mut hidden = None;
            let tokens = if (group, kind) == ("", "ServiceAccount") {
                match self.tokens(namespace, manifest.name(), &uid).await? {
                    Some(tokens) => tokens,
                    None => {
                        hidden = Some(Unseen {
                            what: format!("the long-lived tokens of {own}"),
                            why: "this identity may not list Secrets".into(),
                        });
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            let handover =
                crate::rollout::rolling_deployment(manifest) && reason == DeleteReason::MakingWay;
            let claim = (group, kind) == ("", "PersistentVolumeClaim");
            let volume = live.data["spec"]["volumeName"].as_str();
            let content = live.data["status"]["boundVolumeSnapshotContentName"].as_str();
            spared = read.blind.clone();
            self.settle(&stack, |going| {
                going.unseen.extend(hidden.clone());
                let taken = Taken::of(
                    &read,
                    (group, kind, manifest.name(), &uid),
                    &tokens,
                    handover,
                );
                going.name(&read, taken.by_name, None)?;
                going.name(&read, taken.found, Some(&BTreeSet::from([uid.clone()])))?;
                if claim && let Some(volume) = volume {
                    going.stored(true, volume, &own, false);
                }
                if (group, kind) == (SNAPSHOTS, "VolumeSnapshot")
                    && let Some(content) = content
                {
                    going.stored(false, content, &own, false);
                }
                if claim {
                    let waits = going.mounting(&read, manifest.name(), &BTreeSet::new())?;
                    going.waits.extend(waits);
                }
                Ok(())
            })
            .await?
        } else if (group, kind) == ("", "PersistentVolume") {
            Found {
                waits: self.bound_claim(&live).await?,
                ..Found::default()
            }
        } else {
            Found::default()
        };
        let mut objects: Vec<Inside> = found
            .objects
            .into_iter()
            .filter(|inside| inside.address != own)
            .collect();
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
            recheck: false,
            objects,
            unseen: found.unseen,
            spared,
            waits: found.waits,
            acts: acting(
                live.metadata.finalizers.as_deref().unwrap_or_default(),
                live.metadata.deletion_timestamp.is_some(),
            ),
        })
    }

    pub(crate) async fn written(
        &self,
        manifest: &crate::Manifest,
        owner: crate::object::Owner<'_>,
        spec: &serde_json::Value,
        live: Option<&DynamicObject>,
    ) -> Result<(Contents, Option<String>)> {
        let none = || (Contents::default(), None);
        let mut contents = Contents::default();
        let kind = (manifest.group_version().0, manifest.kind());
        if kind == ("", "PersistentVolume") {
            let before = live.map_or(&serde_json::Value::Null, |v| &v.data["spec"]["claimRef"]);
            let after = &spec["claimRef"];
            if before != after
                && [before, after]
                    .iter()
                    .any(|r| r["uid"].as_str().is_some_and(|uid| !uid.is_empty()))
            {
                return Err(Error::conflict(format!(
                    "changing claimRef on {} under Delete can delete the volume and its data. Keep claimRef unchanged or set persistentVolumeReclaimPolicy to Retain",
                    manifest.key()
                )));
            }
            if !live.is_some_and(|v| released_volume(&v.data, spec)) {
                return Ok(none());
            }
            contents.objects.push(Inside {
                loses: Some("the data in it".into()),
                ..Inside::at(manifest.key())
            });
            return Ok((
                contents,
                Some("the released volume's reclaim policy changes to Delete".into()),
            ));
        }
        let Some(namespace) = manifest.namespace() else {
            return Ok(none());
        };
        let mut target = None;
        let (name, before, after, uid) = match kind {
            ("apps", "StatefulSet") => {
                let prior = live.map(|o| &o.data["spec"]);
                if spec["persistentVolumeClaimRetentionPolicy"]["whenScaled"] != "Delete"
                    || !spec["volumeClaimTemplates"].is_array()
                {
                    return Ok(none());
                }
                let before = prior.unwrap_or(spec);
                let mut after = spec.clone();
                if prior.is_none()
                    || before["persistentVolumeClaimRetentionPolicy"]["whenScaled"] != "Delete"
                    || replicas(spec) > replicas(before)
                {
                    let api = Api::<k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler>::namespaced(self.session().await?.client.clone(),namespace);
                    let autoscalers = match api.list(&ListParams::default()).await {
                        Ok(list) => list,
                        Err(err) => {
                            contents.unseen.push(refused(
                                err,
                                format!("the autoscalers that can scale {} down", manifest.key()),
                            )?);
                            return Ok((contents, None));
                        }
                    };
                    for scaler in autoscalers {
                        if let Some(bound) = scaler.spec
                            && bound.scale_target_ref.kind == "StatefulSet"
                            && bound.scale_target_ref.name == manifest.name()
                            && bound
                                .scale_target_ref
                                .api_version
                                .as_deref()
                                .is_none_or(|v| group_of(v) == "apps")
                            && (bound.max_replicas as u64) < replicas(&after)
                        {
                            target = scaler.metadata.name;
                            after["replicas"] = bound.max_replicas.into();
                        }
                    }
                }
                (
                    manifest.name(),
                    before.clone(),
                    after,
                    live.and_then(|o| o.metadata.uid.clone()),
                )
            }
            ("autoscaling", "HorizontalPodAutoscaler") if bounds_set(spec) => {
                let (Some(name), Some(most)) = (
                    spec["scaleTargetRef"]["name"].as_str(),
                    spec["maxReplicas"].as_u64(),
                ) else {
                    return Ok(none());
                };
                let sets = Api::<DynamicObject>::namespaced_with(
                    self.session().await?.client.clone(),
                    namespace,
                    &ApiResource::erase::<k8s_openapi::api::apps::v1::StatefulSet>(&()),
                );
                let Some(set) = sets.get_opt(name).await.map_err(classify)? else {
                    return Ok(none());
                };
                let before = &set.data["spec"];
                if replicas(before) <= most {
                    return Ok(none());
                }
                target = Some(manifest.name().to_owned());
                let mut after = before.clone();
                after["replicas"] = most.into();
                (name, before.clone(), after, set.metadata.uid)
            }
            _ => return Ok(none()),
        };
        let mut removed = condemned(&after, &before, name);
        let mut from = replicas(&before);
        if target.is_some() && kind == ("apps", "StatefulSet") {
            removed.extend(condemned(&after, spec, name));
            from = from.max(replicas(spec));
        }
        if removed.is_empty() {
            return Ok(none());
        }
        let read = self.listing(namespace).await?;
        let named: Vec<_> = read
            .nodes
            .iter()
            .filter(|o| {
                o.is("", "PersistentVolumeClaim") && removed.contains(&o.name) && !o.deleting
            })
            .collect();
        let roots: BTreeSet<_> = named.iter().map(|o| o.uid.clone()).collect();
        let mut first = roots.clone();
        if let Some(uid) = uid {
            for pod in &read.nodes {
                if pod.kind == "Pod"
                    && pod
                        .owners
                        .iter()
                        .any(|owner| owner.controller && owner.uid == uid)
                    && removed
                        .iter()
                        .any(|claim| claim.ends_with(&format!("-{}", pod.name)))
                {
                    first.insert(pod.uid.clone());
                }
            }
            first.insert(uid);
        }
        let found = self
            .settle(&owner.stack(), |going| {
                going.unseen(&read.blind);
                going.name(&read, named.clone(), Some(&first))?;
                going.name(&read, read.owned_by(&roots), Some(&roots))
            })
            .await?;
        contents.objects = found.objects;
        contents.unseen = found.unseen;
        contents.waits = found.waits;
        let start = |s: &serde_json::Value| s["ordinals"]["start"].as_u64().unwrap_or(0);
        let mut cause = if let Some(scaler) = target {
            format!(
                "autoscaler {scaler} scales StatefulSet {name} from {from} to {} replicas",
                replicas(&after)
            )
        } else {
            format!(
                "StatefulSet {name} scales from {} to {} replicas",
                replicas(&before),
                replicas(&after)
            )
        };
        if start(&before) != start(&after) {
            cause = format!(
                "StatefulSet {name} moves its first ordinal from {} to {}",
                start(&before),
                start(&after)
            );
        }
        Ok((
            contents,
            Some(format!(
                "{cause} and its whenScaled policy deletes the claims of removed replicas"
            )),
        ))
    }

    pub(crate) async fn owned_contents(
        &self,
        namespace: &str,
        stack: String,
        (uid, finalizers): (&str, &[String]),
    ) -> Result<Contents> {
        let read = self.listing(namespace).await?;
        let roots = BTreeSet::from([uid.to_owned()]);
        let found = self
            .settle(&stack, |going| {
                going.name(&read, read.owned_by(&roots), Some(&roots))
            })
            .await?;
        Ok(Contents {
            recheck: false,
            objects: found.objects,
            unseen: found.unseen,
            spared: read.blind.clone(),
            waits: found.waits,
            acts: acting(finalizers, false),
        })
    }

    pub(crate) async fn delete_alone(
        &self,
        namespace: &str,
        (group, kind, name, uid): (&str, &str, &str, &str),
        delete: impl AsyncFnOnce() -> Result<()>,
    ) -> Result<bool> {
        let read = self.listing(namespace).await?;
        if read.blind.is_empty() {
            return Ok(false);
        }
        let tokens = if (group, kind) == ("", "ServiceAccount") {
            self.tokens(namespace, name, uid).await?.unwrap_or_default()
        } else {
            Vec::new()
        };
        let taken = Taken::of(&read, (group, kind, name, uid), &tokens, false);
        let mut going: BTreeSet<&str> = BTreeSet::from([uid]);
        going.extend(taken.by_name.iter().map(|object| object.uid.as_str()));
        loop {
            let before = going.len();
            for object in &taken.found {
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
        let uids: BTreeSet<String> = going.iter().map(|uid| (*uid).to_owned()).collect();
        self.orphan_safe(&uids, &key(group, kind, Some(namespace), name))
            .await?;
        delete().await?;
        let client = self.session().await?.client.clone();
        let mut order: Vec<&Node> = taken
            .by_name
            .iter()
            .chain(&taken.found)
            .copied()
            .filter(|object| object.uid != uid && going.contains(object.uid.as_str()))
            .collect();
        order.dedup_by(|a, b| a.uid == b.uid);
        let depth = |object: &Node| {
            let mut depth = 0;
            let mut at = object;
            while let Some(owner) = at.owners.iter().find_map(|owner| read.by_uid(&owner.uid)) {
                depth += 1;
                at = owner;
                if depth > read.nodes.len() {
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
/// owner.
pub(crate) const UNWATCHED: std::time::Duration = std::time::Duration::from_secs(65);

impl Kubernetes {
    pub(crate) async fn definition_safe(&self, object: &DynamicObject) -> Result<()> {
        let definition: CustomResourceDefinition =
            serde_json::from_value(serde_json::to_value(object)?)?;
        let Some(age) = established_age(&definition) else {
            return Ok(());
        };
        let remaining = UNWATCHED.as_secs().saturating_sub(age);
        if remaining == 0 {
            return Ok(());
        }
        let spec = definition.spec;
        let instance = kind_of(&spec.group, &spec.names.kind);
        let name = format!("{}.{}", spec.names.plural, spec.group);
        let instances = self.instances(spec).await?;
        let found = self.settle("", |going| instances.name(going)).await?;
        if let Some(child) = found
            .objects
            .iter()
            .find(|inside| inside.kind.as_ref() != Some(&instance) && inside.with.is_empty())
        {
            return Err(Error::not_ready(format!(
                "waiting up to {remaining}s for the garbage collector to watch {name} before deleting its definition. Otherwise {} could survive its owner",
                child.address
            )));
        }
        Ok(())
    }

    pub(crate) async fn orphan_safe(&self, uids: &BTreeSet<String>, what: &str) -> Result<()> {
        let client = self.session().await?.client.clone();
        let candidates: Vec<_> = match Api::<CustomResourceDefinition>::all(client.clone())
            .list(&ListParams::default())
            .await
        {
            Ok(list) => list
                .items
                .into_iter()
                .filter_map(|definition| {
                    let age = established_age(&definition);
                    if age.is_some_and(|age| age >= UNWATCHED.as_secs()) {
                        return None;
                    }
                    Some((served(definition.spec)?, age))
                })
                .collect(),
            Err(kube::Error::Api(status)) if status.code == 403 => {
                let discovered = discover(&client).await?;
                discovered
                    .kinds
                    .into_iter()
                    .chain(discovered.cluster)
                    .filter(|r| !builtin(&r.group))
                    .map(|r| (r, None))
                    .collect()
            }
            Err(error) => return Err(classify(error)),
        };
        for (resource, age) in candidates {
            let api = Api::<DynamicObject>::all_with(client.clone(), &resource);
            let name = resource_name(&resource);
            let Ok(result) =
                list_kind(|| async { api.list_metadata(&ListParams::default()).await }).await
            else {
                return Err(Error::conflict(format!(
                    "could not check {name} for dependents of {what} within {}s. Check the kind's storage and conversion webhook",
                    LIST_LIMIT.as_secs()
                )));
            };
            let (dependent, age) = match result {
                Ok(list) => {
                    let Some(object) = list.items.iter().find(|o| {
                        let m = &o.metadata;
                        m.deletion_timestamp.is_none()
                            && !m.namespace.as_ref().is_some_and(|ns| {
                                what.strip_prefix("core/Namespace/-/") == Some(ns)
                            })
                            && m.owner_references
                                .iter()
                                .flatten()
                                .any(|owner| uids.contains(&owner.uid))
                    }) else {
                        continue;
                    };
                    let m = &object.metadata;
                    let age = age.or_else(|| {
                        m.creation_timestamp.as_ref().map(|t| {
                            k8s_openapi::jiff::Timestamp::now()
                                .duration_since(t.0)
                                .as_secs()
                                .max(0) as u64
                        })
                    });
                    (
                        key(
                            &resource.group,
                            &resource.kind,
                            m.namespace.as_deref(),
                            m.name.as_deref().unwrap_or_default(),
                        ),
                        age,
                    )
                }
                Err(kube::Error::Api(status)) if status.code == 404 => continue,
                Err(kube::Error::Api(status))
                    if matches!(status.code, 403 | 429 | 503) && age.is_some() =>
                {
                    (format!("an unreadable {name} object"), age)
                }
                Err(kube::Error::Api(status)) if matches!(status.code, 403 | 429 | 503) => continue,
                Err(error) => return Err(classify(error)),
            };
            let Some(age) = age else {
                return Err(Error::conflict(format!(
                    "cannot tell when {dependent} was created. Check its owner before deleting {what}"
                )));
            };
            let remaining = UNWATCHED.as_secs().saturating_sub(age);
            if remaining > 0 {
                return Err(Error::not_ready(format!(
                    "waiting up to {remaining}s for the garbage collector to watch {name} before deleting {what} with Orphan. Otherwise {dependent} could be deleted with its owner"
                )));
            }
        }
        Ok(())
    }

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

pub(crate) fn builtin(group: &str) -> bool {
    matches!(
        group,
        "" | "apps"
            | "batch"
            | "autoscaling"
            | "policy"
            | "admissionregistration.k8s.io"
            | "apiextensions.k8s.io"
            | "apiregistration.k8s.io"
            | "authentication.k8s.io"
            | "authorization.k8s.io"
            | "certificates.k8s.io"
            | "coordination.k8s.io"
            | "discovery.k8s.io"
            | "events.k8s.io"
            | "flowcontrol.apiserver.k8s.io"
            | "networking.k8s.io"
            | "node.k8s.io"
            | "rbac.authorization.k8s.io"
            | "resource.k8s.io"
            | "scheduling.k8s.io"
            | "storage.k8s.io"
            | "storagemigration.k8s.io"
    )
}

fn established_age(definition: &CustomResourceDefinition) -> Option<u64> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cascade::tests::{node, shop};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;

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
                false,
            ),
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
            ("resource.k8s.io", "ResourceClaim", pod_claim, false),
            (
                "resource.k8s.io",
                "ResourceClaim",
                meta("gpu", vec![pod]),
                false,
            ),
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

    #[test]
    fn what_controllers_delete_by_name_is_apart() {
        let mut read = shop();
        read.nodes.extend([
            node("db", "Endpoints", &["keep"], false),
            node("builder-token", "Secret", &["keep"], false),
            node("token-note", "ConfigMap", &["builder-token"], false),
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
        let names = |list: &[&Node]| list.iter().map(|o| o.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&account.by_name), ["builder-token"]);
        assert_eq!(names(&account.found), ["token-note"]);
    }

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

    #[test]
    fn a_volume_loses_data_by_its_reclaim_policy() {
        assert_eq!(reclaimed(Some("Delete")), Some("the data in it"));
        assert!(reclaimed(Some("Recycle")).is_some_and(|loss| loss.contains("Recycle")));
        assert_eq!(reclaimed(Some("Retain")), None);
        assert_eq!(reclaimed(None), None);
    }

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
    fn only_a_released_volume_becoming_delete_is_at_risk() {
        let volume = |phase: &str, policy: &str| serde_json::json!({"status":{"phase":phase},"spec":{"persistentVolumeReclaimPolicy":policy}});
        let delete = &volume("Released", "Delete")["spec"];
        let retain = &volume("Released", "Retain")["spec"];
        for phase in ["Released", "Failed"] {
            assert!(released_volume(&volume(phase, "Retain"), delete));
        }
        assert!(!released_volume(&volume("Bound", "Retain"), delete));
        assert!(!released_volume(&volume("Released", "Delete"), delete));
        assert!(!released_volume(&volume("Released", "Retain"), retain));
    }

    #[test]
    fn the_autoscaler_must_target_the_builtin_stateful_set() {
        let scaler = |api: &str, kind: &str| serde_json::json!({"scaleTargetRef":{"apiVersion":api,"kind":kind}});
        assert!(bounds_set(&scaler("apps/v1", "StatefulSet")));
        assert!(!bounds_set(&scaler("apps/v1", "Deployment")));
        assert!(!bounds_set(&scaler("operators.example/v1", "StatefulSet")));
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
