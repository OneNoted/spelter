//! Every object in the cluster, by UID, read over and over by one watcher
//! that every scenario shares.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use k8s_openapi::api::core::v1::PersistentVolume;
use kube::{
    Api, Client,
    api::{ApiResource, DynamicObject, ListParams},
};

#[derive(Clone, Debug)]
pub struct Owner {
    pub uid: String,
    pub kind: String,
    pub controller: bool,
}

#[derive(Clone, Debug)]
pub struct Obj {
    pub uid: String,
    pub group: String,
    pub kind: String,
    /// The plural resource name, for kubectl.
    pub resource: String,
    pub version: String,
    pub ns: Option<String>,
    pub name: String,
    pub owners: Vec<Owner>,
    pub deleting: bool,
    pub reclaiming: bool,
    pub finalizers: Vec<String>,
    pub labels: BTreeMap<String, String>,
    /// The `spelter.run/stack` annotation.
    pub stack: Option<String>,
    /// A volume's claim.
    pub claim: Option<(String, String)>,
    /// The namespace of an IP address's parent.
    pub parent: Option<String>,
}

impl Obj {
    /// The address the provider gives an object.
    pub fn address(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            if self.group.is_empty() {
                "core"
            } else {
                &self.group
            },
            self.kind,
            self.ns.as_deref().unwrap_or("-"),
            self.name
        )
    }

    pub async fn record_adoption(&mut self, client: Client) {
        use futures_util::{TryStreamExt, pin_mut};
        use kube::api::{WatchEvent, WatchParams};
        let resource = match (self.group.as_str(), self.kind.as_str()) {
            ("", "Pod") => ApiResource::erase::<k8s_openapi::api::core::v1::Pod>(&()),
            ("apps", "ReplicaSet") => {
                ApiResource::erase::<k8s_openapi::api::apps::v1::ReplicaSet>(&())
            }
            _ => return,
        };
        let Some(ns) = &self.ns else { return };
        let api = Api::<DynamicObject>::namespaced_with(client, ns, &resource);
        let params = WatchParams::default()
            .fields(&format!("metadata.name={}", self.name))
            .timeout(5);
        let Ok(stream) = api.watch(&params, &self.version).await else {
            return;
        };
        pin_mut!(stream);
        while let Ok(Some(event)) = stream.try_next().await {
            let item = match event {
                WatchEvent::Modified(item) | WatchEvent::Deleted(item) => item,
                _ => continue,
            };
            if item.metadata.uid.as_deref() != Some(&self.uid) {
                break;
            }
            if let Some(owner) = item
                .metadata
                .owner_references
                .into_iter()
                .flatten()
                .find(|r| r.controller == Some(true))
            {
                self.owners.push(Owner {
                    uid: owner.uid,
                    kind: owner.kind,
                    controller: true,
                });
                break;
            }
        }
    }

    pub fn label(&self, key: &str) -> Option<&str> {
        self.labels.get(key).map(String::as_str)
    }

    /// Whether the scenario `tag` made this object, or what it made did:
    /// by its namespace, its name, its label, its API group, or what it
    /// was made for.
    pub fn belongs(&self, tag: &str) -> bool {
        let prefix = format!("{tag}-");
        let group = format!(".{tag}.");
        self.ns.as_deref().is_some_and(|ns| ns.starts_with(&prefix))
            || (self.ns.is_none() && self.name.starts_with(&prefix))
            || self.name.contains(&group)
            || self.group == format!("{tag}.review.example")
            || self.label("review-scenario") == Some(tag)
            || self
                .claim
                .as_ref()
                .is_some_and(|(ns, _)| ns.starts_with(&prefix))
            || self
                .parent
                .as_deref()
                .is_some_and(|ns| ns.starts_with(&prefix))
    }
}

pub type Snapshot = BTreeMap<String, Obj>;

/// Every listable kind, once each, at its preferred version.
async fn kinds(client: &Client) -> Vec<ApiResource> {
    let mut found: BTreeMap<(String, String), ApiResource> = BTreeMap::new();
    if let Ok(core) = client.list_core_api_resources("v1").await {
        for r in core.resources {
            if r.name.contains('/') || !r.verbs.iter().any(|v| v == "list") {
                continue;
            }
            found
                .entry((String::new(), r.kind.clone()))
                .or_insert(ApiResource {
                    group: String::new(),
                    version: "v1".into(),
                    api_version: "v1".into(),
                    kind: r.kind,
                    plural: r.name,
                });
        }
    }
    if let Ok(groups) = client.list_api_groups().await {
        let mut versions = Vec::new();
        for group in groups.groups {
            let preferred = group
                .preferred_version
                .as_ref()
                .map(|v| v.group_version.clone());
            let mut ordered: Vec<String> = group
                .versions
                .iter()
                .map(|v| v.group_version.clone())
                .collect();
            ordered.sort_by_key(|v| Some(v) != preferred.as_ref());
            for v in ordered {
                versions.push((group.name.clone(), v));
            }
        }
        let lists = join_all(
            versions
                .iter()
                .map(|(_, gv)| client.list_api_group_resources(gv)),
        )
        .await;
        for ((group, gv), list) in versions.iter().zip(lists) {
            let Ok(list) = list else { continue };
            let version = gv.split('/').nth(1).unwrap_or_default().to_owned();
            for r in list.resources {
                if r.name.contains('/') || !r.verbs.iter().any(|v| v == "list") {
                    continue;
                }
                found
                    .entry((group.clone(), r.kind.clone()))
                    .or_insert(ApiResource {
                        group: group.clone(),
                        version: version.clone(),
                        api_version: gv.clone(),
                        kind: r.kind,
                        plural: r.name,
                    });
            }
        }
    }
    found
        .into_values()
        // Events come and go by themselves, expiring after the API
        // server's --event-ttl, an hour by default; nobody keeps them:
        // https://kubernetes.io/docs/reference/command-line-tools-reference/kube-apiserver/
        // https://kubernetes.io/docs/tasks/debug/debug-cluster/resource-metrics-pipeline/
        .filter(|r| {
            !(r.kind == "Event" && matches!(r.group.as_str(), "" | "events.k8s.io"))
                && r.group != "metrics.k8s.io"
        })
        .collect()
}

pub async fn take(client: &Client) -> Snapshot {
    let kinds = kinds(client).await;
    let lists = join_all(kinds.iter().map(|resource| {
        let api = Api::<DynamicObject>::all_with(client.clone(), resource);
        async move { api.list_metadata(&ListParams::default()).await }
    }))
    .await;
    let mut claims: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut reclaiming = BTreeSet::new();
    if let Ok(volumes) = Api::<PersistentVolume>::all(client.clone())
        .list(&ListParams::default())
        .await
    {
        for v in volumes.items {
            if let (Some(uid), Some(claim)) = (
                v.metadata.uid.clone(),
                v.spec.as_ref().and_then(|s| s.claim_ref.clone()),
            ) {
                if v.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Released")
                    && v.spec
                        .as_ref()
                        .and_then(|s| s.persistent_volume_reclaim_policy.as_deref())
                        == Some("Delete")
                {
                    reclaiming.insert(uid.clone());
                }
                claims.insert(
                    uid,
                    (
                        claim.namespace.unwrap_or_default(),
                        claim.name.unwrap_or_default(),
                    ),
                );
            }
        }
    }
    // What an IP address was given to, for which scenario it belongs to.
    let mut parents: BTreeMap<String, String> = BTreeMap::new();
    if let Some(resource) = kinds
        .iter()
        .find(|r| r.group == "networking.k8s.io" && r.kind == "IPAddress")
        && let Ok(list) = Api::<DynamicObject>::all_with(client.clone(), resource)
            .list(&ListParams::default())
            .await
    {
        for item in list.items {
            if let (Some(uid), Some(ns)) = (
                item.metadata.uid.clone(),
                item.data["spec"]["parentRef"]["namespace"].as_str(),
            ) {
                parents.insert(uid, ns.to_owned());
            }
        }
    }
    let mut snapshot = Snapshot::new();
    for (resource, list) in kinds.iter().zip(lists) {
        let Ok(list) = list else { continue };
        for item in list.items {
            let meta = item.metadata;
            let Some(uid) = meta.uid.clone() else {
                continue;
            };
            snapshot.insert(
                uid.clone(),
                Obj {
                    uid: uid.clone(),
                    version: meta.resource_version.clone().unwrap_or_default(),
                    group: resource.group.clone(),
                    kind: resource.kind.clone(),
                    resource: if resource.group.is_empty() {
                        resource.plural.clone()
                    } else {
                        format!("{}.{}", resource.plural, resource.group)
                    },
                    ns: meta.namespace.clone(),
                    name: meta.name.clone().unwrap_or_default(),
                    owners: meta
                        .owner_references
                        .iter()
                        .flatten()
                        .map(|o| Owner {
                            uid: o.uid.clone(),
                            kind: o.kind.clone(),
                            controller: o.controller == Some(true),
                        })
                        .collect(),
                    deleting: meta.deletion_timestamp.is_some(),
                    finalizers: meta.finalizers.clone().unwrap_or_default(),
                    labels: meta.labels.clone().unwrap_or_default(),
                    stack: meta
                        .annotations
                        .as_ref()
                        .and_then(|a| a.get("spelter.run/stack").cloned()),
                    claim: claims.get(&uid).cloned(),
                    reclaiming: reclaiming.contains(&uid),
                    parent: parents.get(&uid).cloned(),
                },
            );
        }
    }
    snapshot
}

/// One snapshot, and when the reads that made it started.
#[derive(Clone)]
pub struct Taken {
    pub at: Instant,
    pub objects: Arc<Snapshot>,
}

/// An object as it was last seen, and when it was first and last seen:
/// the start of the reads that saw it.
#[derive(Clone)]
pub struct Seen {
    pub object: Obj,
    pub first: Instant,
    pub last: Instant,
}

/// Reads the whole cluster again and again, for every scenario at once,
/// and keeps every object it ever saw, so that what was made and went
/// between two snapshots a scenario compares is judged too.
#[derive(Clone, Default)]
pub struct Watcher {
    last: Arc<Mutex<Vec<Taken>>>,
    seen: Arc<Mutex<BTreeMap<String, Seen>>>,
}

impl Watcher {
    /// Start reading, on a thread of its own, until the process ends.
    pub fn start(context: String) -> Self {
        let watcher = Watcher::default();
        let shared = watcher.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let client = super::client(&context).await;
                loop {
                    let at = Instant::now();
                    let objects = Arc::new(take(&client).await);
                    {
                        let mut seen = shared.seen.lock().unwrap();
                        for (uid, object) in objects.iter() {
                            seen.entry(uid.clone())
                                .and_modify(|seen| {
                                    // A volume's claim and an address's
                                    // parent are read apart from the rest,
                                    // and can be missed when it goes
                                    // between the reads.
                                    let mut object = object.clone();
                                    object.claim = object.claim.or(seen.object.claim.take());
                                    object.parent = object.parent.or(seen.object.parent.take());
                                    seen.object = object;
                                    seen.last = at;
                                })
                                .or_insert_with(|| Seen {
                                    object: object.clone(),
                                    first: at,
                                    last: at,
                                });
                        }
                    }
                    {
                        let mut last = shared.last.lock().unwrap();
                        last.push(Taken { at, objects });
                        // Keep only what a scenario still waiting may need.
                        let keep = last.len().saturating_sub(8);
                        last.drain(..keep);
                    }
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
            });
        });
        watcher
    }

    /// Every object seen by a read that started between `from` and `to`,
    /// as it was last seen, that `belongs` selects.
    pub fn seen_between(
        &self,
        from: Instant,
        to: Instant,
        belongs: impl Fn(&Obj) -> bool,
    ) -> Snapshot {
        self.seen
            .lock()
            .unwrap()
            .values()
            .filter(|seen| seen.first <= to && seen.last >= from && belongs(&seen.object))
            .map(|seen| (seen.object.uid.clone(), seen.object.clone()))
            .collect()
    }

    /// Every object ever seen, as it was last seen.
    pub fn every(&self) -> Snapshot {
        self.seen
            .lock()
            .unwrap()
            .values()
            .map(|seen| (seen.object.uid.clone(), seen.object.clone()))
            .collect()
    }

    /// The first snapshot whose reads started after `at`.
    pub async fn after(&self, at: Instant) -> Taken {
        loop {
            if let Some(taken) = self
                .last
                .lock()
                .unwrap()
                .iter()
                .find(|taken| taken.at > at)
                .cloned()
            {
                return taken;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// A snapshot once what `belongs` selects has settled: the same
    /// objects for `quiet`, over three reads at least, and none being
    /// deleted, and `done` holds of them, or they have stayed the same for
    /// twenty seconds whatever `done` says. What else the cluster does
    /// meanwhile does not matter: the garbage collector and a volume's
    /// provisioner take their time when many scenarios run at once.
    pub async fn settled(
        &self,
        limit: u64,
        quiet: Duration,
        belongs: impl Fn(&Obj) -> bool,
        done: impl Fn(&Snapshot) -> bool,
    ) -> Taken {
        let start = Instant::now();
        let mut since = start;
        let mut last: Option<(BTreeSet<String>, Instant)> = None;
        let mut same = 0;
        loop {
            let taken = self.after(since).await;
            since = taken.at;
            let mine = taken.objects.values().filter(|o| belongs(o));
            let ids: BTreeSet<String> = mine
                .clone()
                .filter(|o| o.kind != "Lease")
                .map(|o| o.uid.clone())
                .collect();
            let deleting = mine.clone().any(|o| o.deleting || o.reclaiming);
            match &last {
                Some((before, from)) if *before == ids && !deleting => {
                    same += 1;
                    let still = from.elapsed();
                    if same >= 2
                        && still >= quiet
                        && (done(&taken.objects) || still >= Duration::from_secs(20))
                    {
                        return taken;
                    }
                }
                _ => {
                    same = 0;
                    last = Some((ids, taken.at));
                }
            }
            if start.elapsed() > Duration::from_secs(limit) {
                let stuck: Vec<String> = mine
                    .filter(|o| o.deleting || o.reclaiming)
                    .map(|o| o.address())
                    .take(5)
                    .collect();
                eprintln!("  (did not settle in {limit}s; deleting: {stuck:?})");
                return taken;
            }
        }
    }
}
