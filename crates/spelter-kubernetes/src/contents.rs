//! What Kubernetes deletes along with an object, read from the cluster:
//! everything someone made in a namespace, every custom resource of a
//! definition, the claims a StatefulSet deletes with it, the claims whose
//! owner references lead to the object, and the volume a claim's deletion
//! takes. Only a report: the engine decides what a plan may delete.

use std::collections::{BTreeSet, HashMap};

use futures_util::future::join_all;
use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use kube::{
    Api, Client, ResourceExt,
    api::{ApiResource, DynamicObject, ListParams},
    core::GroupVersionKind,
    discovery::{Discovery, Scope, pinned_kind, verbs},
};
use spelter::{Contents, Inside, Result};

use crate::manifest::{holds, key};
use crate::object::classify;
use crate::{Kubernetes, ObjectAttrs, ObjectProps};

/// Whole kinds that Kubernetes writes by itself in a namespace, which
/// nobody misses when the namespace goes. They are not even listed.
fn made_by_kubernetes_kind(group: &str, kind: &str) -> bool {
    matches!(
        (group, kind),
        // What happened, as every controller records it. Events expire
        // by themselves.
        ("", "Event") | ("events.k8s.io", "Event")
        // The endpoints controllers write these for every Service.
        | ("", "Endpoints") | ("discovery.k8s.io", "EndpointSlice")
        // Leader election and heartbeats.
        | ("coordination.k8s.io", "Lease")
        // The revisions a StatefulSet or a DaemonSet keeps of its template.
        | ("apps", "ControllerRevision")
    ) || VIEWS.contains(&group)
}

/// API groups whose kinds are views of other objects, not objects.
const VIEWS: &[&str] = &[
    // Usage that the metrics server reports for pods and nodes.
    "metrics.k8s.io",
];

/// Single objects that Kubernetes makes in every namespace, or derives
/// from another object, which nobody misses when the namespace goes.
fn made_by_kubernetes(group: &str, kind: &str, meta: &ObjectMeta) -> bool {
    let name = meta.name.as_deref().unwrap_or_default();
    match (group, kind) {
        // The service account every namespace is given.
        ("", "ServiceAccount") => name == "default",
        // The cluster's certificate authority, published into every
        // namespace for pods to trust the API server.
        ("", "ConfigMap") => name == "kube-root-ca.crt",
        // A token Kubernetes writes for a service account; only such a
        // Secret names its service account this way.
        ("", "Secret") => meta.annotations.as_ref().is_some_and(|annotations| {
            annotations.contains_key("kubernetes.io/service-account.name")
        }),
        _ => made_by_kubernetes_kind(group, kind),
    }
}

/// The group of an API version: `""` for `v1`, `apps` for `apps/v1`.
fn group_of(api_version: &str) -> &str {
    api_version.split_once('/').map_or("", |(group, _)| group)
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

/// Why a read failed, in words that finish "... which ...".
fn refused(error: kube::Error, what: &str) -> String {
    match &error {
        kube::Error::Api(status) if status.code == 403 => {
            format!("which this identity may not {what}")
        }
        _ => format!("whose read failed: {}", classify(error)),
    }
}

/// What has been found going with one object.
struct Reading {
    client: Client,
    /// In the order found: a claim before the volume it takes.
    objects: Vec<Inside>,
    addresses: BTreeSet<String>,
    unseen: Vec<String>,
    /// The claims found, to find the volumes their deletion takes.
    claims: Vec<PersistentVolumeClaim>,
    /// Owners read while following owner references, by API version and
    /// kind: the resource, and whether it is namespaced.
    kinds: HashMap<(String, String), Option<(ApiResource, bool)>>,
}

impl Reading {
    fn add(&mut self, address: String, loses: Option<String>) {
        if self.addresses.insert(address.clone()) {
            self.objects.push(Inside { address, loses });
        }
    }

    fn add_claim(&mut self, claim: PersistentVolumeClaim) {
        let address = key(
            "",
            "PersistentVolumeClaim",
            claim.metadata.namespace.as_deref(),
            &claim.name_any(),
        );
        if !self.addresses.contains(&address) {
            self.add(address, holds("", "PersistentVolumeClaim", None));
            self.claims.push(claim);
        }
    }

    /// The claims in a namespace, or in every namespace. A refused list is
    /// said, not failed.
    async fn list_claims(&mut self, namespace: Option<&str>) -> Vec<PersistentVolumeClaim> {
        let api = match namespace {
            Some(namespace) => {
                Api::<PersistentVolumeClaim>::namespaced(self.client.clone(), namespace)
            }
            None => Api::<PersistentVolumeClaim>::all(self.client.clone()),
        };
        match api.list(&ListParams::default()).await {
            Ok(list) => list.items,
            Err(error) => {
                let place = match namespace {
                    Some(namespace) => format!("in namespace {namespace}"),
                    None => "in every namespace".to_owned(),
                };
                self.unseen.push(format!(
                    "the PersistentVolumeClaims {place}, {}",
                    refused(error, "list")
                ));
                Vec::new()
            }
        }
    }

    /// Everything someone made in a namespace. Kubernetes deletes all of
    /// it with the namespace. Every claim is named, owned or not, since
    /// that is where the data is; what another object in the namespace
    /// owns follows from that object, and is left out.
    async fn namespace(&mut self, namespace: &str) {
        for claim in self.list_claims(Some(namespace)).await {
            self.add_claim(claim);
        }
        let discovery = match Discovery::new(self.client.clone()).run_aggregated().await {
            Ok(discovery) => Ok(discovery),
            Err(_) => Discovery::new(self.client.clone()).run().await,
        };
        let discovery = match discovery {
            Ok(discovery) => discovery,
            Err(error) => {
                self.unseen.push(format!(
                    "the other objects in namespace {namespace}, whose kinds could not be discovered: {}",
                    classify(error)
                ));
                return;
            }
        };
        let resources: Vec<_> = discovery
            .groups()
            .flat_map(|group| group.recommended_resources())
            .collect();
        let namespaced: BTreeSet<(String, String)> = resources
            .iter()
            .filter(|(_, capabilities)| capabilities.scope == Scope::Namespaced)
            .map(|(resource, _)| (resource.group.clone(), resource.kind.clone()))
            .collect();
        let listed = resources.into_iter().filter(|(resource, capabilities)| {
            capabilities.scope == Scope::Namespaced
                && capabilities.supports_operation(verbs::LIST)
                && !made_by_kubernetes_kind(&resource.group, &resource.kind)
                && !(resource.group.is_empty() && resource.kind == "PersistentVolumeClaim")
        });
        let lists = listed.map(|(resource, _)| {
            let api =
                Api::<DynamicObject>::namespaced_with(self.client.clone(), namespace, &resource);
            async move {
                let list = api.list_metadata(&ListParams::default()).await;
                (resource, list)
            }
        });
        for (resource, list) in join_all(lists).await {
            let items = match list {
                Ok(list) => list.items,
                // Not served, or not listable after all.
                Err(kube::Error::Api(status)) if matches!(status.code, 404 | 405) => continue,
                Err(error) => {
                    self.unseen.push(format!(
                        "the {} objects ({}) in namespace {namespace}, {}",
                        resource.kind,
                        resource_name(&resource),
                        refused(error, "list")
                    ));
                    continue;
                }
            };
            for object in items {
                let meta = &object.metadata;
                if made_by_kubernetes(&resource.group, &resource.kind, meta) {
                    continue;
                }
                let owned = meta.owner_references.iter().flatten().any(|owner| {
                    namespaced
                        .contains(&(group_of(&owner.api_version).to_owned(), owner.kind.clone()))
                });
                if owned {
                    continue;
                }
                let name = meta.name.as_deref().unwrap_or_default();
                self.add(
                    key(&resource.group, &resource.kind, Some(namespace), name),
                    holds(&resource.group, &resource.kind, None),
                );
            }
        }
    }

    /// Every custom resource of a definition, in every namespace, with the
    /// UIDs of each, for what they own.
    async fn definition(&mut self, spec: &serde_json::Value) -> BTreeSet<String> {
        let mut uids = BTreeSet::new();
        let (Some(group), Some(kind), Some(plural)) = (
            spec["group"].as_str(),
            spec["names"]["kind"].as_str(),
            spec["names"]["plural"].as_str(),
        ) else {
            return uids;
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
            return uids;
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
        match api.list_metadata(&ListParams::default()).await {
            Ok(list) => {
                for object in list.items {
                    let meta = object.metadata;
                    let namespace = meta.namespace.as_deref().filter(|_| namespaced);
                    let name = meta.name.as_deref().unwrap_or_default();
                    self.add(key(group, kind, namespace, name), None);
                    uids.extend(meta.uid);
                }
            }
            // A definition that is not established serves nothing yet.
            Err(kube::Error::Api(status)) if status.code == 404 => {}
            Err(error) => self.unseen.push(format!(
                "the {kind} objects ({}) in every namespace, {}",
                resource_name(&resource),
                refused(error, "list")
            )),
        }
        uids
    }

    /// The claims whose owner references lead to one of `roots`, directly
    /// or through other objects, in one namespace or in every namespace.
    async fn owned_claims(&mut self, namespace: Option<&str>, roots: &BTreeSet<String>) {
        for claim in self.list_claims(namespace).await {
            let Some(uid) = claim.metadata.uid.clone() else {
                continue;
            };
            if roots.contains(&uid) {
                continue;
            }
            if self.leads_to(&claim, roots).await {
                self.add_claim(claim);
            }
        }
    }

    /// Whether a claim's owner references lead to one of `roots`. An owner
    /// that cannot be read is said; the claim may go with it.
    async fn leads_to(&mut self, claim: &PersistentVolumeClaim, roots: &BTreeSet<String>) -> bool {
        let namespace = claim.metadata.namespace.clone();
        let mut frontier: Vec<OwnerReference> =
            claim.metadata.owner_references.clone().unwrap_or_default();
        let mut seen = BTreeSet::new();
        for _ in 0..8 {
            let mut next = Vec::new();
            for owner in frontier {
                if roots.contains(&owner.uid) {
                    return true;
                }
                if !seen.insert(owner.uid.clone()) {
                    continue;
                }
                match self.owner(&owner, namespace.as_deref()).await {
                    Ok(Some(meta)) => next.extend(meta.owner_references.unwrap_or_default()),
                    Ok(None) => {}
                    Err(why) => self.unseen.push(format!(
                        "what deleting {} {} takes, which owns claim {}/{}, {why}",
                        owner.kind,
                        owner.name,
                        namespace.as_deref().unwrap_or("-"),
                        claim.name_any()
                    )),
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        false
    }

    /// The metadata of an owner, if it is still the object it names.
    async fn owner(
        &mut self,
        owner: &OwnerReference,
        namespace: Option<&str>,
    ) -> std::result::Result<Option<ObjectMeta>, String> {
        let kind = (owner.api_version.clone(), owner.kind.clone());
        if !self.kinds.contains_key(&kind) {
            let (group, version) = owner
                .api_version
                .split_once('/')
                .unwrap_or(("", owner.api_version.as_str()));
            let gvk = GroupVersionKind::gvk(group, version, &owner.kind);
            let found =
                pinned_kind(&self.client, &gvk)
                    .await
                    .ok()
                    .map(|(resource, capabilities)| {
                        (resource, capabilities.scope == Scope::Namespaced)
                    });
            self.kinds.insert(kind.clone(), found);
        }
        let Some((resource, namespaced)) = self.kinds[&kind].clone() else {
            return Ok(None);
        };
        let api = match (namespaced, namespace) {
            (true, Some(namespace)) => {
                Api::<DynamicObject>::namespaced_with(self.client.clone(), namespace, &resource)
            }
            (true, None) => return Ok(None),
            (false, _) => Api::<DynamicObject>::all_with(self.client.clone(), &resource),
        };
        match api.get_metadata_opt(&owner.name).await {
            Ok(found) => Ok(found
                .map(|object| object.metadata)
                .filter(|meta| meta.uid.as_deref() == Some(owner.uid.as_str()))),
            Err(error) => Err(refused(error, "read")),
        }
    }

    /// The volume each claim found is bound to, where deleting the claim
    /// deletes it: its reclaim policy is Delete.
    async fn volumes(&mut self) {
        let api = Api::<PersistentVolume>::all(self.client.clone());
        for claim in std::mem::take(&mut self.claims) {
            let Some(volume) = claim
                .spec
                .as_ref()
                .and_then(|spec| spec.volume_name.clone())
            else {
                continue;
            };
            match api.get_opt(&volume).await {
                Ok(Some(found)) => {
                    let policy = found
                        .spec
                        .as_ref()
                        .and_then(|spec| spec.persistent_volume_reclaim_policy.as_deref());
                    if policy == Some("Delete") {
                        self.add(
                            key("", "PersistentVolume", None, &volume),
                            holds("", "PersistentVolume", policy),
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => self.unseen.push(format!(
                    "the PersistentVolume {volume} bound to claim {}/{}, {}",
                    claim.namespace().unwrap_or_default(),
                    claim.name_any(),
                    refused(error, "read")
                )),
            }
        }
    }
}

impl Kubernetes {
    /// What Kubernetes deletes along with this object.
    pub(crate) async fn contents_of(
        &self,
        props: &ObjectProps,
        attrs: Option<&ObjectAttrs>,
    ) -> Result<Contents> {
        let manifest = &props.manifest;
        if !self.definition_present(props).await? {
            return Ok(Contents::default());
        }
        let api = self.api(manifest).await?;
        let Some(live) = api
            .get_metadata_opt(manifest.name())
            .await
            .map_err(classify)?
        else {
            return Ok(Contents::default());
        };
        let uid = live.metadata.uid.clone().unwrap_or_default();
        if attrs.is_some_and(|attrs| attrs.uid != uid) {
            // Another object now: its owner check refuses the deletion.
            return Ok(Contents::default());
        }
        let mut reading = Reading {
            client: self.session().await?.client.clone(),
            objects: Vec::new(),
            addresses: BTreeSet::new(),
            unseen: Vec::new(),
            claims: Vec::new(),
            kinds: HashMap::new(),
        };
        let json = manifest.as_json();
        let mut roots = BTreeSet::from([uid]);
        match (manifest.group_version().0, manifest.kind()) {
            ("", "Namespace") => reading.namespace(manifest.name()).await,
            ("apiextensions.k8s.io", "CustomResourceDefinition") => {
                roots.extend(reading.definition(&json["spec"]).await);
            }
            ("apps", "StatefulSet")
                if json["spec"]["persistentVolumeClaimRetentionPolicy"]["whenDeleted"]
                    == "Delete" =>
            {
                // Its claims, by the names its templates give them, before
                // the controller has marked them as its own.
                let templates: Vec<String> = json["spec"]["volumeClaimTemplates"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|template| template["metadata"]["name"].as_str())
                    .map(|template| format!("{template}-{}-", manifest.name()))
                    .collect();
                for claim in reading.list_claims(manifest.namespace()).await {
                    let name = claim.name_any();
                    let ordinal = |prefix: &String| {
                        name.strip_prefix(prefix.as_str()).is_some_and(|rest| {
                            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                        })
                    };
                    if templates.iter().any(ordinal) {
                        reading.add_claim(claim);
                    }
                }
            }
            ("", "PersistentVolumeClaim") => {
                let claims = Api::<PersistentVolumeClaim>::namespaced(
                    reading.client.clone(),
                    manifest.namespace().unwrap_or_default(),
                );
                if let Some(claim) = claims.get_opt(manifest.name()).await.map_err(classify)? {
                    reading.claims.push(claim);
                }
            }
            _ => {}
        }
        // A namespace's claims are all named already, and nothing a claim
        // owns is a claim. What a cluster object or a definition's custom
        // resources own can be in any namespace.
        if !matches!(
            (manifest.group_version().0, manifest.kind()),
            ("", "Namespace" | "PersistentVolumeClaim")
        ) {
            reading.owned_claims(manifest.namespace(), &roots).await;
        }
        reading.volumes().await;
        let own = manifest.key();
        Ok(Contents {
            objects: reading
                .objects
                .into_iter()
                .filter(|inside| inside.address != own)
                .collect(),
            unseen: reading.unseen,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(name: &str, annotations: &[(&str, &str)]) -> ObjectMeta {
        ObjectMeta {
            name: Some(name.to_owned()),
            annotations: (!annotations.is_empty()).then(|| {
                annotations
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect()
            }),
            ..ObjectMeta::default()
        }
    }

    /// What Kubernetes makes by itself in a namespace is left out of what
    /// goes with it, and what a person made is named, even of the same
    /// kind.
    #[test]
    fn what_kubernetes_makes_by_itself_is_told_from_what_someone_made() {
        let token = [("kubernetes.io/service-account.name", "builder")];
        let cases: &[(&str, &str, ObjectMeta, bool)] = &[
            ("", "Event", meta("pod.1", &[]), true),
            ("events.k8s.io", "Event", meta("pod.1", &[]), true),
            ("", "Endpoints", meta("api", &[]), true),
            (
                "discovery.k8s.io",
                "EndpointSlice",
                meta("api-x1", &[]),
                true,
            ),
            ("coordination.k8s.io", "Lease", meta("leader", &[]), true),
            ("apps", "ControllerRevision", meta("db-1", &[]), true),
            ("metrics.k8s.io", "PodMetrics", meta("api-1", &[]), true),
            ("", "ServiceAccount", meta("default", &[]), true),
            ("", "ServiceAccount", meta("builder", &[]), false),
            ("", "ConfigMap", meta("kube-root-ca.crt", &[]), true),
            ("", "ConfigMap", meta("settings", &[]), false),
            ("", "Secret", meta("builder-token", &token), true),
            ("", "Secret", meta("api-key", &[]), false),
            ("", "PersistentVolumeClaim", meta("data", &[]), false),
            ("apps", "StatefulSet", meta("db", &[]), false),
            ("", "Pod", meta("debug", &[]), false),
            ("probe.example", "Widget", meta("kept", &[]), false),
        ];
        for (group, kind, meta, made) in cases {
            assert_eq!(
                made_by_kubernetes(group, kind, meta),
                *made,
                "{group}/{kind} {:?}",
                meta.name
            );
        }
        // Whole kinds that are never listed.
        assert!(made_by_kubernetes_kind("", "Event"));
        assert!(made_by_kubernetes_kind("metrics.k8s.io", "NodeMetrics"));
        assert!(!made_by_kubernetes_kind("", "ConfigMap"));
        assert!(!made_by_kubernetes_kind("", "ServiceAccount"));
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
        assert_eq!(group_of("v1"), "");
        assert_eq!(group_of("apps/v1"), "apps");
    }
}
