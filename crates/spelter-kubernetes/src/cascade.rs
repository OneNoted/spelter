//! After Spelter's own delete, Kubernetes 1.36 deletes in five ways:
//! - Owns: the [garbage collector](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/garbagecollector/garbagecollector.go#L559-L660)
//!   deletes a [dependent](https://kubernetes.io/docs/concepts/overview/working-with-objects/owners-dependents/#owner-references-in-object-specifications)
//!   once none of its owners is solid, through any number of links.
//! - Contains: deleting a [namespace](https://kubernetes.io/docs/tasks/administer-cluster/namespaces/#deleting-a-namespace)
//!   deletes everything in it. Deleting a CRD [adds a cleanup finalizer](https://github.com/kubernetes/kubernetes/blob/v1.36.4/staging/src/k8s.io/apiextensions-apiserver/pkg/registry/customresourcedefinition/etcd.go#L118-L150)
//!   even with `Orphan`, which [deletes its custom resources](https://github.com/kubernetes/kubernetes/blob/v1.36.4/staging/src/k8s.io/apiextensions-apiserver/pkg/controller/finalizer/crd_finalizer.go#L181-L225)
//!   in every namespace.
//! - Reclaims: with a `Delete` policy, deleting a claim deletes its [volume](https://kubernetes.io/docs/concepts/storage/persistent-volumes/#reclaiming),
//!   and deleting a snapshot deletes its [content](https://kubernetes.io/docs/concepts/storage/volume-snapshots/#delete).
//! - Names: controllers delete a ServiceAccount's [token Secrets](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/serviceaccount/tokens_controller.go#L334-L350)
//!   and a Service's [same-name Endpoints](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/endpoint/endpoints_controller.go#L359-L376),
//!   whatever else owns them.
//! - Blocks: [in-use protection](https://kubernetes.io/docs/concepts/storage/persistent-volumes/#storage-object-in-use-protection)
//!   keeps a claim while a pod uses it and a volume while a claim is bound to it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use kube::api::ApiResource;
use spelter::{Contents, Error, Inside, Result, Unseen};

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

use crate::contents::{acting, held, kind_of, node};
use crate::manifest::key;

#[derive(Clone, Debug, Default)]
pub(crate) struct Owner {
    pub(crate) uid: String,
    pub(crate) controller: bool,
    pub(crate) group: String,
    pub(crate) kind: String,
    pub(crate) name: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Node {
    pub(crate) uid: String,
    pub(crate) at: String,
    pub(crate) group: String,
    pub(crate) kind: String,
    pub(crate) namespace: Option<String>,
    pub(crate) name: String,
    pub(crate) owners: Vec<Owner>,
    pub(crate) finalizers: Vec<String>,
    pub(crate) deleting: bool,
    pub(crate) machinery: bool,
    pub(crate) marks: Option<String>,
    pub(crate) mounts: Vec<String>,
    pub(crate) scratch: Vec<String>,
    pub(crate) binds: Option<String>,
    pub(crate) loses: Option<&'static str>,
    pub(crate) resource: usize,
}

impl Node {
    pub(crate) fn is(&self, group: &str, kind: &str) -> bool {
        self.group == group && self.kind == kind
    }

    pub(crate) fn unnamed(&self) -> bool {
        self.machinery || self.deleting
    }

    fn passes(&self) -> bool {
        self.machinery && !self.deleting && !self.owners.is_empty()
    }
}

#[derive(Debug, Default)]
pub(crate) struct Listing {
    pub(crate) namespace: String,
    pub(crate) nodes: Vec<Node>,
    pub(crate) blind: Vec<Unseen>,
    pub(crate) refused: BTreeSet<(String, String)>,
    pub(crate) stale: BTreeSet<String>,
    pub(crate) kinds: Vec<ApiResource>,
    pub(crate) cluster: Vec<ApiResource>,
}

impl Listing {
    pub(crate) fn by_uid(&self, uid: &str) -> Option<&Node> {
        self.nodes.iter().find(|node| node.uid == uid)
    }

    pub(crate) fn hidden(&self, group: &str, kind: &str) -> bool {
        self.refused.contains(&(group.to_owned(), kind.to_owned()))
            || self.stale.contains(group)
            || !self
                .kinds
                .iter()
                .chain(&self.cluster)
                .any(|resource| resource.group == group && resource.kind == kind)
    }

    pub(crate) fn owned_by(&self, roots: &BTreeSet<String>) -> Vec<&Node> {
        let mut reached = roots.clone();
        loop {
            let before = reached.len();
            for node in &self.nodes {
                if node.owners.iter().any(|owner| reached.contains(&owner.uid)) {
                    reached.insert(node.uid.clone());
                }
            }
            if reached.len() == before {
                break;
            }
        }
        self.nodes
            .iter()
            .filter(|node| !roots.contains(&node.uid) && reached.contains(&node.uid))
            .collect()
    }

    fn outside<'a>(&'a self, found: &[&'a Node]) -> Vec<&'a Owner> {
        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        let mut queue: VecDeque<&Owner> = found.iter().flat_map(|node| &node.owners).collect();
        while let Some(owner) = queue.pop_front() {
            if !seen.insert(owner.uid.clone()) {
                continue;
            }
            match self.by_uid(&owner.uid) {
                Some(found) if found.passes() => queue.extend(found.owners.iter()),
                Some(_) => {}
                None => missing.push(owner),
            }
        }
        missing
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Outside {
    At(String),
    Gone,
    Unknown(String),
    Stays(String),
}

#[derive(Clone, Debug)]
pub(crate) enum Stored {
    Reclaimed(Box<Node>),
    Kept,
    Unreadable,
}

#[derive(Debug, Default)]
pub(crate) struct Graph {
    pub(crate) listings: Vec<Arc<Listing>>,
    pub(crate) instances: Vec<Node>,
    pub(crate) blind: Vec<Unseen>,
    pub(crate) tokens: Vec<String>,
    pub(crate) claim: Vec<Inside>,
    pub(crate) owners: BTreeMap<String, Outside>,
    pub(crate) volumes: BTreeMap<String, Stored>,
    pub(crate) contents: BTreeMap<String, Stored>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Takes {
    Owned,
    Handover,
    Contained,
    Instances,
    Nothing,
    Condemned(BTreeSet<String>),
}

#[derive(Clone, Debug)]
pub(crate) struct Root {
    pub(crate) node: Node,
    pub(crate) data: serde_json::Value,
    pub(crate) takes: Takes,
}

impl Root {
    pub(crate) fn of(
        group: &str,
        kind: &str,
        meta: &ObjectMeta,
        data: &serde_json::Value,
        handover: bool,
    ) -> Root {
        let takes = match (group, kind) {
            ("apiextensions.k8s.io", "CustomResourceDefinition") => Takes::Instances,
            ("", "Namespace") => Takes::Contained,
            _ if meta.namespace.is_none() => Takes::Nothing,
            _ if handover => Takes::Handover,
            _ => Takes::Owned,
        };
        Root {
            node: node(group, kind, meta, data),
            data: data.clone(),
            takes,
        }
    }
}

pub(crate) struct Closure {
    pub(crate) contents: Contents,
    pub(crate) wants: Wants,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Propagation {
    Cascade,
    Orphan,
    Finalizer,
}

#[derive(Clone, Debug)]
pub(crate) struct Deletion {
    pub(crate) root: Root,
    pub(crate) how: Propagation,
    pub(crate) later: Vec<Node>,
}

impl Graph {
    pub(crate) fn taken<'a>(
        &'a self,
        listing: &'a Listing,
        root: &Root,
    ) -> (Vec<&'a Node>, Vec<&'a Node>) {
        let node = &root.node;
        let handover = root.takes == Takes::Handover;
        let roots: BTreeSet<String> = if handover {
            listing
                .nodes
                .iter()
                .filter(|n| n.unnamed() && n.owners.iter().any(|o| o.uid == node.uid))
                .map(|n| n.uid.clone())
                .collect()
        } else {
            std::iter::once(node.uid.clone())
                .chain(self.tokens.iter().cloned())
                .collect()
        };
        let mut by_name = Vec::new();
        if !handover {
            by_name.extend(self.tokens.iter().filter_map(|token| listing.by_uid(token)));
        }
        if node.is("", "Service") {
            by_name.extend(
                listing
                    .nodes
                    .iter()
                    .filter(|n| n.is("", "Endpoints") && n.name == node.name),
            );
        }
        (by_name, listing.owned_by(&roots))
    }

    pub(crate) fn deletion(&self, root: Root) -> Deletion {
        let blind = root.takes == Takes::Owned
            && self
                .listings
                .first()
                .is_some_and(|listing| !listing.blind.is_empty());
        let how = match &root.takes {
            Takes::Instances => Propagation::Finalizer,
            Takes::Owned if !blind => Propagation::Cascade,
            _ => Propagation::Orphan,
        };
        let later = if blind { self.alone(&root) } else { Vec::new() };
        Deletion { root, how, later }
    }

    fn alone(&self, root: &Root) -> Vec<Node> {
        let listing = &self.listings[0];
        let (by_name, found) = self.taken(listing, root);
        let mut going: BTreeSet<&str> = std::iter::once(root.node.uid.as_str())
            .chain(by_name.iter().map(|node| node.uid.as_str()))
            .collect();
        loop {
            let before = going.len();
            for node in &found {
                if !node.owners.is_empty()
                    && node
                        .owners
                        .iter()
                        .all(|owner| going.contains(owner.uid.as_str()))
                {
                    going.insert(&node.uid);
                }
            }
            if going.len() == before {
                break;
            }
        }
        let mut order: Vec<&Node> = by_name
            .iter()
            .chain(&found)
            .copied()
            .filter(|node| node.uid != root.node.uid && going.contains(node.uid.as_str()))
            .collect();
        order.dedup_by(|a, b| a.uid == b.uid);
        let depth = |node: &Node| {
            let mut depth = 0;
            let mut at = node;
            while let Some(owner) = at
                .owners
                .iter()
                .find_map(|owner| listing.by_uid(&owner.uid))
            {
                depth += 1;
                at = owner;
                if depth > listing.nodes.len() {
                    break;
                }
            }
            depth
        };
        order.sort_by_key(|node| depth(node));
        order.into_iter().cloned().collect()
    }

    pub(crate) fn closure(&self, deletion: &Deletion, stack: &str) -> Result<Closure> {
        let root = &deletion.root;
        let node = &root.node;
        let mut going = Going::new(self, stack);
        going.unseen.extend(self.blind.iter().cloned());
        let mut spared = Vec::new();
        match &root.takes {
            Takes::Owned | Takes::Handover => {
                let listing = &self.listings[0];
                let (by_name, found) = self.taken(listing, root);
                going.name(listing, by_name, None)?;
                going.name(listing, found, Some(&BTreeSet::from([node.uid.clone()])))?;
                let claim = node.is("", "PersistentVolumeClaim");
                if let Some(bound) = &node.binds {
                    going.stored(claim, bound, &node.at, false);
                }
                if claim {
                    let waits = going.mounting(listing, &node.name, &BTreeSet::new())?;
                    going.waits.extend(waits);
                }
                spared = listing.blind.clone();
            }
            Takes::Contained => {
                let listing = &self.listings[0];
                going.unseen(&listing.blind);
                going.name(listing, listing.nodes.iter().collect(), None)?;
            }
            Takes::Instances => {
                for instance in &self.instances {
                    going.add(going.inside(instance));
                }
                for listing in &self.listings {
                    let uids: BTreeSet<String> = self
                        .instances
                        .iter()
                        .filter(|instance| instance.namespace.as_ref() == Some(&listing.namespace))
                        .map(|instance| instance.uid.clone())
                        .collect();
                    going.unseen(&listing.blind);
                    going.name(listing, listing.owned_by(&uids), Some(&uids))?;
                }
            }
            Takes::Nothing => going.waits.extend(self.claim.iter().cloned()),
            Takes::Condemned(claims) => {
                let listing = &self.listings[0];
                let named: Vec<&Node> = listing
                    .nodes
                    .iter()
                    .filter(|n| {
                        n.is("", "PersistentVolumeClaim") && claims.contains(&n.name) && !n.deleting
                    })
                    .collect();
                let roots: BTreeSet<String> = named.iter().map(|n| n.uid.clone()).collect();
                let mut first = roots.clone();
                if !node.uid.is_empty() {
                    first.extend(
                        listing
                            .nodes
                            .iter()
                            .filter(|pod| {
                                pod.kind == "Pod"
                                    && pod.owners.iter().any(|o| o.controller && o.uid == node.uid)
                                    && claims
                                        .iter()
                                        .any(|claim| claim.ends_with(&format!("-{}", pod.name)))
                            })
                            .map(|pod| pod.uid.clone()),
                    );
                    first.insert(node.uid.clone());
                }
                going.unseen(&listing.blind);
                going.name(listing, named, Some(&first))?;
                going.name(listing, listing.owned_by(&roots), Some(&roots))?;
            }
        }
        let mut objects: Vec<Inside> = going
            .objects
            .into_iter()
            .filter(|inside| inside.address != node.at)
            .collect();
        if node.is("", "PersistentVolume")
            && let Some(loses) = node.loses
        {
            objects.push(Inside {
                loses: Some(loses.into()),
                ..Inside::at(&node.at)
            });
        }
        Ok(Closure {
            contents: Contents {
                recheck: false,
                objects,
                unseen: going.unseen,
                spared,
                waits: going.waits,
                acts: acting(&node.finalizers, node.deleting),
            },
            wants: going.wants,
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct Wants {
    pub(crate) owners: Vec<(Owner, ApiResource)>,
    pub(crate) volumes: Vec<String>,
    pub(crate) contents: Vec<String>,
}

impl Wants {
    pub(crate) fn is_empty(&self) -> bool {
        self.owners.is_empty() && self.volumes.is_empty() && self.contents.is_empty()
    }
}

pub(crate) struct Going<'g> {
    graph: &'g Graph,
    stack: &'g str,
    objects: Vec<Inside>,
    pub(crate) unseen: Vec<Unseen>,
    pub(crate) waits: Vec<Inside>,
    pub(crate) wants: Wants,
}

impl<'g> Going<'g> {
    pub(crate) fn new(graph: &'g Graph, stack: &'g str) -> Self {
        Going {
            graph,
            stack,
            objects: Vec::new(),
            unseen: Vec::new(),
            waits: Vec::new(),
            wants: Wants::default(),
        }
    }

    pub(crate) fn add(&mut self, inside: Inside) {
        if !self
            .objects
            .iter()
            .any(|seen| seen.address == inside.address)
        {
            self.objects.push(inside);
        }
    }

    pub(crate) fn unseen(&mut self, unseen: &[Unseen]) {
        for what in unseen {
            if !self.unseen.iter().any(|seen| seen.what == what.what) {
                self.unseen.push(what.clone());
            }
        }
    }

    pub(crate) fn inside(&self, node: &Node) -> Inside {
        Inside {
            kind: Some(kind_of(&node.group, &node.kind)),
            held: held(node.marks.as_deref(), self.stack),
            acts: acting(&node.finalizers, node.deleting),
            ..Inside::at(&node.at)
        }
    }

    fn answer(&self, listing: &Listing, owner: &Owner) -> Option<Outside> {
        let (group, kind) = (&owner.group, &owner.kind);
        match listing
            .cluster
            .iter()
            .find(|resource| resource.group == *group && resource.kind == *kind)
        {
            None if listing.hidden(group, kind) => Some(Outside::Stays(key(
                group,
                kind,
                Some(&listing.namespace),
                &owner.name,
            ))),
            None => Some(Outside::Gone),
            Some(_) => self.graph.owners.get(&owner.uid).cloned(),
        }
    }

    fn owners(&mut self, listing: &Listing, found: &[&Node]) {
        for owner in listing.outside(found) {
            match self.answer(listing, owner) {
                Some(Outside::Unknown(address)) => self.unseen.push(Unseen {
                    what: format!("whether {address} still exists"),
                    why: "this identity may not read it, and what names it as owner goes only once it is gone".into(),
                }),
                Some(_) => {}
                None => {
                    let resource = listing.cluster.iter().find(|resource| {
                        resource.group == owner.group && resource.kind == owner.kind
                    });
                    self.wants
                        .owners
                        .extend(resource.map(|resource| (owner.clone(), resource.clone())));
                }
            }
        }
    }

    fn conditions(&self, listing: &Listing, node: &Node, except: &BTreeSet<String>) -> Vec<String> {
        let mut with = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut queue: VecDeque<&Owner> = node.owners.iter().collect();
        while let Some(owner) = queue.pop_front() {
            if except.contains(&owner.uid) || !seen.insert(owner.uid.clone()) {
                continue;
            }
            match listing.by_uid(&owner.uid) {
                Some(found) if found.deleting => {}
                Some(found) if found.passes() => queue.extend(found.owners.iter()),
                Some(found) => {
                    with.insert(found.at.clone());
                }
                None => {
                    if let Some(
                        Outside::At(address) | Outside::Unknown(address) | Outside::Stays(address),
                    ) = self.answer(listing, owner)
                    {
                        with.insert(address);
                    }
                }
            }
        }
        with.into_iter().collect()
    }

    pub(crate) fn mounting(
        &mut self,
        listing: &Listing,
        claim: &str,
        except: &BTreeSet<String>,
    ) -> Result<Vec<Inside>> {
        if listing.hidden("", "Pod") {
            return Err(Error::conflict(format!(
                "cannot list Pods in namespace {} to check which mount claim {claim}. Grant list on pods before deleting it",
                listing.namespace
            )));
        }
        let mut keepers = BTreeSet::new();
        for pod in &listing.nodes {
            if pod.deleting || except.contains(&pod.uid) || !pod.mounts.iter().any(|c| c == claim) {
                continue;
            }
            if pod.passes() {
                self.owners(listing, &[pod]);
                keepers.extend(self.conditions(listing, pod, except));
            } else {
                keepers.insert(pod.at.clone());
            }
        }
        Ok(keepers.into_iter().map(Inside::at).collect())
    }

    pub(crate) fn name(
        &mut self,
        listing: &Listing,
        found: Vec<&Node>,
        except: Option<&BTreeSet<String>>,
    ) -> Result<()> {
        if except.is_some() {
            self.owners(listing, &found);
        }
        let mut volumes = Vec::new();
        let mut contents = Vec::new();
        for node in found {
            let inside = self.inside(node);
            if node.unnamed() {
                for act in &inside.acts {
                    self.unseen(&[Unseen::acting(act, &node.at)]);
                }
                continue;
            }
            self.add(Inside {
                with: except.map_or_else(Vec::new, |except| self.conditions(listing, node, except)),
                ..inside
            });
            if let Some(except) = except
                && node.is("", "PersistentVolumeClaim")
            {
                for mut wait in self.mounting(listing, &node.name, except)? {
                    wait.with.push(node.at.clone());
                    self.waits.push(wait);
                }
            }
            let Some(bound) = &node.binds else {
                continue;
            };
            if node.is("", "PersistentVolumeClaim") {
                let scratch = node.owners.iter().any(|owner| {
                    owner.controller
                        && owner.kind == "Pod"
                        && owner.group.is_empty()
                        && listing.by_uid(&owner.uid).is_some_and(|pod| {
                            pod.scratch
                                .iter()
                                .any(|volume| node.name == format!("{}-{volume}", pod.name))
                        })
                });
                volumes.push((bound, node.at.as_str(), scratch));
            } else {
                contents.push((bound, node.at.as_str(), false));
            }
        }
        for (name, owner, scratch) in volumes {
            self.stored(true, name, owner, scratch);
        }
        for (name, owner, scratch) in contents {
            self.stored(false, name, owner, scratch);
        }
        Ok(())
    }

    pub(crate) fn stored(&mut self, volume: bool, name: &str, owner: &str, scratch: bool) {
        let graph = self.graph;
        let (read, kind) = if volume {
            (&graph.volumes, "PersistentVolume")
        } else {
            (&graph.contents, "VolumeSnapshotContent")
        };
        match read.get(name) {
            Some(Stored::Reclaimed(node)) => {
                let inside = Inside {
                    loses: node.loses.filter(|_| !scratch).map(Into::into),
                    with: vec![owner.to_owned()],
                    ..self.inside(node)
                };
                self.add(inside);
            }
            Some(Stored::Kept) => {}
            Some(Stored::Unreadable) => self.unseen.push(Unseen {
                what: format!("the {kind} {name} bound to {owner}"),
                why: "this identity may not read it".into(),
            }),
            None if volume => self.wants.volumes.push(name.to_owned()),
            None => self.wants.contents.push(name.to_owned()),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn node(name: &str, kind: &str, owners: &[&str], machinery: bool) -> Node {
        Node {
            uid: format!("{name}-uid"),
            at: key("", kind, Some("shop"), name),
            kind: kind.into(),
            name: name.into(),
            owners: owners
                .iter()
                .map(|owner| Owner {
                    uid: format!("{owner}-uid"),
                    kind: "Thing".into(),
                    name: (*owner).into(),
                    ..Owner::default()
                })
                .collect(),
            machinery,
            ..Node::default()
        }
    }

    pub(crate) fn shop() -> Listing {
        Listing {
            namespace: "shop".into(),
            nodes: vec![
                node("note-copy", "ConfigMap", &["note"], false),
                node("note", "Secret", &["web-1-a"], false),
                node(
                    "web-1-a-scratch",
                    "PersistentVolumeClaim",
                    &["web-1-a"],
                    false,
                ),
                node("web-1-a", "Pod", &["web-1"], true),
                node("web-1", "ReplicaSet", &["web"], true),
                node("web", "Deployment", &[], false),
                node("other", "Secret", &["elsewhere"], false),
                node("shared", "Secret", &["elsewhere", "web"], false),
                node("direct", "Secret", &["web"], false),
            ],
            ..Listing::default()
        }
    }

    fn kind(group: &str, kind: &str) -> ApiResource {
        ApiResource {
            group: group.into(),
            version: "v1".into(),
            api_version: if group.is_empty() {
                "v1".into()
            } else {
                format!("{group}/v1")
            },
            kind: kind.into(),
            plural: format!("{}s", kind.to_lowercase()),
        }
    }

    fn with(listing: &Listing, graph: &Graph, name: &str, except: &[&str]) -> Vec<String> {
        let except = except.iter().map(|owner| format!("{owner}-uid")).collect();
        let found = listing.nodes.iter().find(|node| node.name == name).unwrap();
        let mut going = Going::new(graph, "");
        going.name(listing, vec![found], Some(&except)).unwrap();
        assert!(going.wants.is_empty());
        going.objects.remove(0).with
    }

    #[test]
    fn owner_references_are_followed_through_every_link() {
        let read = shop();
        let found: Vec<&str> = read
            .owned_by(&BTreeSet::from(["web-uid".to_owned()]))
            .iter()
            .map(|node| node.uid.as_str())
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

    #[test]
    fn what_else_must_go_is_each_owner_that_is_named() {
        let mut read = shop();
        read.cluster.push(kind("", "Thing"));
        let mut graph = Graph::default();
        graph.owners.insert("elsewhere-uid".into(), Outside::Gone);
        assert_eq!(
            with(&read, &graph, "note", &[]),
            ["core/Deployment/shop/web"]
        );
        assert_eq!(
            with(&read, &graph, "note-copy", &[]),
            ["core/Secret/shop/note"]
        );
        assert_eq!(
            with(&read, &graph, "shared", &[]),
            ["core/Deployment/shop/web"]
        );
        graph.owners.insert(
            "elsewhere-uid".into(),
            Outside::At("core/Thing/-/elsewhere".into()),
        );
        assert_eq!(
            with(&read, &graph, "shared", &[]),
            ["core/Deployment/shop/web", "core/Thing/-/elsewhere"]
        );
    }

    #[test]
    fn an_owner_not_yet_read_is_asked_for_once_and_unknown_is_unseen() {
        let mut read = shop();
        read.cluster.push(kind("", "Thing"));
        let mut graph = Graph::default();
        let shared = read
            .nodes
            .iter()
            .find(|node| node.name == "shared")
            .unwrap();
        let mut going = Going::new(&graph, "");
        going
            .name(&read, vec![shared], Some(&BTreeSet::new()))
            .unwrap();
        let asked: Vec<&str> = going
            .wants
            .owners
            .iter()
            .map(|(owner, _)| owner.uid.as_str())
            .collect();
        assert_eq!(asked, ["elsewhere-uid"]);
        graph.owners.insert(
            "elsewhere-uid".into(),
            Outside::Unknown("core/Thing/-/elsewhere".into()),
        );
        let mut going = Going::new(&graph, "");
        going
            .name(&read, vec![shared], Some(&BTreeSet::new()))
            .unwrap();
        assert!(going.wants.is_empty());
        let found = going;
        assert_eq!(
            found.unseen[0].what,
            "whether core/Thing/-/elsewhere still exists"
        );
        assert_eq!(
            found.objects[0].with,
            ["core/Deployment/shop/web", "core/Thing/-/elsewhere"]
        );
    }

    #[test]
    fn some_owners_keep_what_they_own() {
        let mut read = shop();
        let mut leaving = node("leaving", "ConfigMap", &[], false);
        leaving.deleting = true;
        let mut hidden = node("hidden", "Secret", &["parent"], false);
        hidden.owners.push(Owner {
            uid: "widget-uid".into(),
            group: "x.example".into(),
            kind: "Widget".into(),
            name: "widget".into(),
            ..Owner::default()
        });
        read.nodes.extend([
            node("default", "ServiceAccount", &[], true),
            leaving,
            node("parent", "ConfigMap", &[], false),
            node("both", "Secret", &["parent", "default", "leaving"], false),
            hidden,
        ]);
        let graph = Graph::default();
        assert_eq!(
            with(&read, &graph, "both", &[]),
            [
                "core/ConfigMap/shop/parent",
                "core/ServiceAccount/shop/default"
            ]
        );
        assert_eq!(
            with(&read, &graph, "both", &["parent"]),
            ["core/ServiceAccount/shop/default"]
        );
        assert_eq!(
            with(&read, &graph, "hidden", &["parent"]),
            ["x.example/Widget/shop/widget"]
        );
        read.kinds.extend([
            kind("", "ConfigMap"),
            kind("x.example", "Widget"),
            kind("z.example", "Thing"),
        ]);
        assert!(!read.hidden("", "ConfigMap"));
        assert!(!read.hidden("x.example", "Widget"));
        read.refused
            .insert(("x.example".to_owned(), "Widget".to_owned()));
        read.stale.insert("z.example".to_owned());
        assert!(read.hidden("x.example", "Widget"));
        assert!(read.hidden("z.example", "Thing"));
        assert!(read.hidden("y.example", "Gadget"));
    }

    #[test]
    fn a_claim_names_its_reclaimed_volume_and_waits_for_a_pod_that_stays() {
        let mut read = shop();
        read.kinds.push(kind("", "Pod"));
        let mut claim = node("files", "PersistentVolumeClaim", &["web"], false);
        claim.binds = Some("pv-1".into());
        let mut scratch = node(
            "web-1-a-cache",
            "PersistentVolumeClaim",
            &["web-1-a"],
            false,
        );
        scratch.owners[0].controller = true;
        scratch.owners[0].kind = "Pod".into();
        scratch.binds = Some("pv-2".into());
        let mut kept = node("debug", "Pod", &[], false);
        kept.mounts = vec!["files".into()];
        read.nodes[3].scratch = vec!["cache".into()];
        read.nodes.extend([claim, scratch, kept]);
        let volume = |name: &str| Node {
            at: key("", "PersistentVolume", None, name),
            kind: "PersistentVolume".into(),
            loses: Some("the data in it"),
            ..Node::default()
        };
        let mut graph = Graph::default();
        graph
            .volumes
            .insert("pv-1".into(), Stored::Reclaimed(Box::new(volume("pv-1"))));
        graph
            .volumes
            .insert("pv-2".into(), Stored::Reclaimed(Box::new(volume("pv-2"))));
        let mut going = Going::new(&graph, "");
        let found = read.owned_by(&BTreeSet::from(["web-uid".to_owned()]));
        going
            .name(&read, found, Some(&BTreeSet::from(["web-uid".to_owned()])))
            .unwrap();
        let found = going;
        let volume = |name: &str| {
            found
                .objects
                .iter()
                .find(|inside| inside.address == key("", "PersistentVolume", None, name))
                .unwrap()
        };
        assert_eq!(volume("pv-1").loses.as_deref(), Some("the data in it"));
        assert_eq!(
            volume("pv-1").with,
            ["core/PersistentVolumeClaim/shop/files"]
        );
        assert_eq!(volume("pv-2").loses, None);
        assert_eq!(found.waits.len(), 1);
        assert_eq!(found.waits[0].address, "core/Pod/shop/debug");
        assert_eq!(
            found.waits[0].with,
            ["core/PersistentVolumeClaim/shop/files"]
        );
        read.kinds.clear();
        let mut going = Going::new(&graph, "");
        let found = read.owned_by(&BTreeSet::from(["web-uid".to_owned()]));
        assert!(
            going
                .name(&read, found, Some(&BTreeSet::from(["web-uid".to_owned()])))
                .is_err()
        );
    }

    fn root(name: &str, group: &str, kind: &str, takes: Takes) -> Root {
        Root {
            node: Node {
                uid: format!("{name}-uid"),
                at: key(group, kind, Some("shop"), name),
                group: group.into(),
                kind: kind.into(),
                namespace: Some("shop".into()),
                name: name.into(),
                ..Node::default()
            },
            data: serde_json::Value::Null,
            takes,
        }
    }

    fn graph(listing: Listing) -> Graph {
        Graph {
            listings: vec![Arc::new(listing)],
            ..Graph::default()
        }
    }

    fn names(nodes: &[&Node]) -> Vec<String> {
        nodes.iter().map(|node| node.name.clone()).collect()
    }

    #[test]
    fn what_controllers_delete_by_name_is_apart() {
        let mut read = shop();
        read.nodes.extend([
            node("db", "Endpoints", &["keep"], false),
            node("builder-token", "Secret", &["keep"], false),
            node("token-note", "ConfigMap", &["builder-token"], false),
        ]);
        let mut graph = graph(read);
        let listing = graph.listings[0].clone();
        let (by_name, found) = graph.taken(&listing, &root("db", "", "Service", Takes::Owned));
        assert_eq!(names(&by_name), ["db"]);
        assert!(found.is_empty());
        graph.tokens = vec!["builder-token-uid".into()];
        let account = root("builder", "", "ServiceAccount", Takes::Owned);
        let (by_name, found) = graph.taken(&listing, &account);
        assert_eq!(names(&by_name), ["builder-token"]);
        assert_eq!(names(&found), ["token-note"]);
        let contents = graph
            .closure(&graph.deletion(account.clone()), "")
            .unwrap()
            .contents;
        let named: Vec<(&str, &[String])> = contents
            .objects
            .iter()
            .map(|inside| (inside.address.as_str(), inside.with.as_slice()))
            .collect();
        assert_eq!(
            named,
            [
                ("core/Secret/shop/builder-token", &[][..]),
                (
                    "core/ConfigMap/shop/token-note",
                    &["core/Secret/shop/builder-token".to_owned()][..]
                ),
            ]
        );
    }

    #[test]
    fn a_handover_takes_only_what_its_replica_sets_take() {
        let graph = graph(shop());
        let listing = graph.listings[0].clone();
        let (_, removed) = graph.taken(&listing, &root("web", "apps", "Deployment", Takes::Owned));
        assert!(names(&removed).contains(&"direct".to_owned()));
        let (_, handover) = graph.taken(
            &listing,
            &root("web", "apps", "Deployment", Takes::Handover),
        );
        let handover = names(&handover);
        assert!(!handover.contains(&"direct".to_owned()), "{handover:?}");
        assert!(!handover.contains(&"shared".to_owned()), "{handover:?}");
        assert!(handover.contains(&"note".to_owned()), "{handover:?}");
    }

    #[test]
    fn what_could_not_be_listed_is_spared_and_unread_tokens_are_unseen() {
        let mut read = shop();
        read.blind.push(Unseen {
            what: "the Widget objects (widgets.x.example) in namespace shop".into(),
            why: "this identity may not list them".into(),
        });
        let mut graph = graph(read);
        graph.blind.push(Unseen {
            what: "the long-lived tokens of core/ServiceAccount/shop/builder".into(),
            why: "this identity may not list Secrets".into(),
        });
        let contents = graph
            .closure(
                &graph.deletion(root("builder", "", "ServiceAccount", Takes::Owned)),
                "",
            )
            .unwrap()
            .contents;
        assert_eq!(contents.spared, graph.listings[0].blind);
        assert_eq!(contents.unseen, graph.blind);
        assert!(contents.objects.is_empty());
    }

    fn addresses(contents: &Contents) -> Vec<(&str, &[String])> {
        contents
            .objects
            .iter()
            .map(|inside| (inside.address.as_str(), inside.with.as_slice()))
            .collect()
    }

    #[test]
    fn a_namespace_takes_everything_in_it_whatever_owns_it() {
        let mut read = shop();
        read.blind.push(Unseen {
            what: "the Widget objects (widgets.x.example) in namespace shop".into(),
            why: "this identity may not list them".into(),
        });
        let mut graph = graph(read);
        graph.owners.insert(
            "elsewhere-uid".into(),
            Outside::At("core/Thing/-/elsewhere".into()),
        );
        let namespace = Root {
            node: Node {
                at: key("", "Namespace", None, "shop"),
                kind: "Namespace".into(),
                name: "shop".into(),
                ..Node::default()
            },
            data: serde_json::Value::Null,
            takes: Takes::Contained,
        };
        let closure = graph.closure(&graph.deletion(namespace), "").unwrap();
        assert!(closure.wants.is_empty());
        let named: Vec<&str> = addresses(&closure.contents)
            .into_iter()
            .map(|(address, with)| {
                assert!(with.is_empty());
                address
            })
            .collect();
        assert_eq!(
            named,
            [
                "core/ConfigMap/shop/note-copy",
                "core/Secret/shop/note",
                "core/PersistentVolumeClaim/shop/web-1-a-scratch",
                "core/Deployment/shop/web",
                "core/Secret/shop/other",
                "core/Secret/shop/shared",
                "core/Secret/shop/direct",
            ]
        );
        assert_eq!(closure.contents.unseen, graph.listings[0].blind);
        assert!(closure.contents.spared.is_empty());
    }

    #[test]
    fn a_definition_takes_its_instances_and_what_only_they_own() {
        let widget = |name: &str, namespace: Option<&str>| Node {
            uid: format!("{name}-uid"),
            at: key("x.example", "Widget", namespace, name),
            group: "x.example".into(),
            kind: "Widget".into(),
            namespace: namespace.map(str::to_owned),
            name: name.into(),
            ..Node::default()
        };
        let mut read = shop();
        read.nodes.extend([
            node("w-config", "ConfigMap", &["w1"], false),
            node("w-shared", "Secret", &["w1", "web"], false),
        ]);
        let graph = Graph {
            listings: vec![Arc::new(read)],
            instances: vec![widget("w1", Some("shop")), widget("w2", Some("other"))],
            ..Graph::default()
        };
        let definition = Root {
            node: Node {
                at: key(
                    "apiextensions.k8s.io",
                    "CustomResourceDefinition",
                    None,
                    "widgets.x.example",
                ),
                ..Node::default()
            },
            data: serde_json::Value::Null,
            takes: Takes::Instances,
        };
        let contents = graph
            .closure(&graph.deletion(definition), "")
            .unwrap()
            .contents;
        assert_eq!(
            addresses(&contents),
            [
                ("x.example/Widget/shop/w1", &[][..]),
                ("x.example/Widget/other/w2", &[][..]),
                ("core/ConfigMap/shop/w-config", &[][..]),
                (
                    "core/Secret/shop/w-shared",
                    &["core/Deployment/shop/web".to_owned()][..]
                ),
            ]
        );
    }

    #[test]
    fn a_volume_says_its_own_loss_and_waits_for_its_bound_claim() {
        let claim = Inside::at(key("", "PersistentVolumeClaim", Some("shop"), "files"));
        let graph = Graph {
            claim: vec![claim.clone()],
            ..Graph::default()
        };
        let volume = Root {
            node: Node {
                at: key("", "PersistentVolume", None, "pv-1"),
                kind: "PersistentVolume".into(),
                loses: Some("the data in it"),
                ..Node::default()
            },
            data: serde_json::Value::Null,
            takes: Takes::Nothing,
        };
        let contents = graph.closure(&graph.deletion(volume), "").unwrap().contents;
        assert_eq!(contents.waits, [claim]);
        assert_eq!(contents.objects.len(), 1);
        assert_eq!(contents.objects[0].address, "core/PersistentVolume/-/pv-1");
        assert_eq!(contents.objects[0].loses.as_deref(), Some("the data in it"));
    }

    #[test]
    fn a_deletion_cascades_only_through_a_whole_read_and_otherwise_deletes_what_it_saw() {
        let mut read = shop();
        read.nodes.extend([
            node("web-copy", "ConfigMap", &["note"], false),
            node("kept", "ConfigMap", &[], false),
        ]);
        let web = || root("web", "apps", "Deployment", Takes::Owned);
        let deletion = graph(shop()).deletion(web());
        assert_eq!(deletion.how, Propagation::Cascade);
        assert!(deletion.later.is_empty());
        read.blind.push(Unseen {
            what: "the Widget objects (widgets.x.example) in namespace shop".into(),
            why: "this identity may not list them".into(),
        });
        let deletion = graph(read).deletion(web());
        assert_eq!(deletion.how, Propagation::Orphan);
        let later: Vec<&str> = deletion
            .later
            .iter()
            .map(|node| node.name.as_str())
            .collect();
        assert_eq!(
            later,
            [
                "web-1",
                "direct",
                "web-1-a",
                "note",
                "web-1-a-scratch",
                "note-copy",
                "web-copy"
            ]
        );
        for (takes, how) in [
            (Takes::Handover, Propagation::Orphan),
            (Takes::Contained, Propagation::Orphan),
            (Takes::Nothing, Propagation::Orphan),
            (Takes::Instances, Propagation::Finalizer),
        ] {
            let deletion = graph(shop()).deletion(root("web", "apps", "Deployment", takes.clone()));
            assert_eq!(deletion.how, how, "{takes:?}");
            assert!(deletion.later.is_empty(), "{takes:?}");
        }
    }

    #[test]
    fn a_scale_down_takes_the_condemned_claims_and_what_only_they_own() {
        let mut read = shop();
        read.kinds.push(kind("", "Pod"));
        let mut pod = node("db-1", "Pod", &["db"], true);
        pod.owners[0].controller = true;
        read.nodes.extend([
            pod,
            node(
                "files-db-1",
                "PersistentVolumeClaim",
                &["db-1", "db"],
                false,
            ),
            node(
                "logs-db-1",
                "PersistentVolumeClaim",
                &["db-1", "settings"],
                false,
            ),
            node("settings", "ConfigMap", &[], false),
            node("files-db-0", "PersistentVolumeClaim", &["db"], false),
            node("note-of-files", "Secret", &["files-db-1"], false),
        ]);
        let set = Root {
            node: Node {
                uid: "db-uid".into(),
                at: key("apps", "StatefulSet", Some("shop"), "db"),
                group: "apps".into(),
                kind: "StatefulSet".into(),
                namespace: Some("shop".into()),
                name: "db".into(),
                ..Node::default()
            },
            data: serde_json::Value::Null,
            takes: Takes::Condemned(BTreeSet::from([
                "files-db-1".to_owned(),
                "logs-db-1".to_owned(),
            ])),
        };
        let graph = graph(read);
        let contents = graph.closure(&graph.deletion(set), "").unwrap().contents;
        assert_eq!(
            addresses(&contents),
            [
                ("core/PersistentVolumeClaim/shop/files-db-1", &[][..]),
                (
                    "core/PersistentVolumeClaim/shop/logs-db-1",
                    &["core/ConfigMap/shop/settings".to_owned()][..]
                ),
                ("core/Secret/shop/note-of-files", &[][..]),
            ]
        );
        assert!(contents.acts.is_empty() && contents.spared.is_empty());
    }
}
