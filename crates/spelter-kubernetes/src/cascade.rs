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

use kube::api::ApiResource;
use spelter::{Error, Inside, Result, Unseen};

use crate::contents::{acting, held, kind_of};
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
    pub(crate) name: String,
    pub(crate) owners: Vec<Owner>,
    pub(crate) finalizers: Vec<String>,
    pub(crate) deleting: bool,
    pub(crate) machinery: bool,
    pub(crate) marks: Option<String>,
    pub(crate) mounts: Vec<String>,
    pub(crate) scratch: Vec<String>,
    pub(crate) binds: Option<String>,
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
    Reclaimed(Box<Node>, &'static str),
    Kept,
    Unreadable,
}

#[derive(Debug, Default)]
pub(crate) struct Graph {
    pub(crate) owners: BTreeMap<String, Outside>,
    pub(crate) volumes: BTreeMap<String, Stored>,
    pub(crate) contents: BTreeMap<String, Stored>,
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

#[derive(Debug, Default)]
pub(crate) struct Found {
    pub(crate) objects: Vec<Inside>,
    pub(crate) unseen: Vec<Unseen>,
    pub(crate) waits: Vec<Inside>,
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

    pub(crate) fn finish(self) -> Found {
        Found {
            objects: self.objects,
            unseen: self.unseen,
            waits: self.waits,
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
            Some(Stored::Reclaimed(node, loses)) => {
                let inside = Inside {
                    loses: (!scratch).then(|| (*loses).into()),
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
        going.finish().objects.remove(0).with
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
        let found = going.finish();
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
            ..Node::default()
        };
        let mut graph = Graph::default();
        graph.volumes.insert(
            "pv-1".into(),
            Stored::Reclaimed(Box::new(volume("pv-1")), "the data in it"),
        );
        graph.volumes.insert(
            "pv-2".into(),
            Stored::Reclaimed(Box::new(volume("pv-2")), "the data in it"),
        );
        let mut going = Going::new(&graph, "");
        let found = read.owned_by(&BTreeSet::from(["web-uid".to_owned()]));
        going
            .name(&read, found, Some(&BTreeSet::from(["web-uid".to_owned()])))
            .unwrap();
        let found = going.finish();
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
}
