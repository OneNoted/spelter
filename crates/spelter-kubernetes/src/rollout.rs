//! Roll out a Deployment: report a container that cannot start, and hand
//! its pods over when a changed selector replaces it.
use std::collections::BTreeMap;

use k8s_openapi::api::{
    apps::v1::ReplicaSet,
    core::v1::{Pod, Service},
};
use kube::{
    Api, ResourceExt,
    api::{DeleteParams, DynamicObject, Preconditions},
};
use spelter::{Result, bail};

use crate::{
    Kubernetes,
    object::{Manifest, OWNER, classify},
};

pub(crate) fn deployment(manifest: &Manifest) -> bool {
    manifest.group_version().0 == "apps" && manifest.kind() == "Deployment"
}

pub(crate) fn rolling_deployment(manifest: &Manifest) -> bool {
    deployment(manifest) && manifest.as_json()["spec"]["strategy"]["type"] != "Recreate"
}

/// Restart counts of a Deployment's current containers, by pod UID and
/// container name, taken before a write. Only later restarts count, and
/// a new revision's pods start from zero.
pub(crate) type Restarts = BTreeMap<(String, String), i32>;

impl Kubernetes {
    /// Whether the workload's own Service still routes to these pods. On
    /// removal Spelter deletes the Service first, so a Service that still
    /// selects them means the Deployment is being replaced.
    pub(crate) async fn serving(&self, manifest: &Manifest) -> Result<bool> {
        let Some(namespace) = manifest.namespace() else {
            return Ok(false);
        };
        let api = Api::<Service>::namespaced(self.session().await?.client.clone(), namespace);
        let Some(service) = api.get_opt(manifest.name()).await.map_err(classify)? else {
            return Ok(false);
        };
        let labels = &manifest.as_json()["spec"]["template"]["metadata"]["labels"];
        let selector = service
            .spec
            .and_then(|spec| spec.selector)
            .unwrap_or_default();
        Ok(!selector.is_empty() && selector.iter().all(|(key, value)| labels[key] == **value))
    }

    // A Deployment's selector is fixed, so changing it replaces the
    // Deployment, deleting the old one first. The old pods then:
    //
    //   old        new        new ready            new never ready
    //   rolling*   rolling    serve until then     keep serving, deploy fails
    //   rolling*   recreate   stop before it starts; nothing serves if it fails
    //   rolling    any        stop with the old Deployment, before the new starts
    //   recreate   any        stop with the old Deployment, before the new starts
    //
    // * while the old Deployment's own Service still selects its pods. It is
    // then deleted without its ReplicaSets, which keep running without a
    // controller (`left_behind`). Every apply of a Deployment of that name
    // releases them, whatever its strategy, so a deploy stopped at any point
    // converges on the next. Deleting it, for example on removal after its
    // Service has gone, releases them too. A new Deployment that leaves its
    // count to kubectl or an autoscaler starts with as many pods as they ran,
    // so an autoscaled workload keeps its capacity through the change. In
    // the rows without `*` it starts with one pod until the autoscaler acts.

    /// The ReplicaSets that a deleted Deployment of this name left running:
    /// no controller, the owner annotation that the Deployment controller
    /// copied from Spelter's Deployment, and the name it gives them.
    pub(crate) async fn left_behind(
        &self,
        manifest: &Manifest,
    ) -> Result<(Api<ReplicaSet>, Vec<ReplicaSet>)> {
        let namespace = manifest.namespace().unwrap_or("default");
        let api = Api::<ReplicaSet>::namespaced(self.session().await?.client.clone(), namespace);
        let name = manifest.name();
        let sets = api.list(&Default::default()).await.map_err(classify)?;
        let sets = sets
            .items
            .into_iter()
            .filter(|set| {
                let meta = &set.metadata;
                let hash = meta
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get("pod-template-hash"));
                crate::logs::controller(meta).is_none()
                    && meta
                        .annotations
                        .as_ref()
                        .is_some_and(|a| a.contains_key(OWNER))
                    && hash.is_some_and(|hash| {
                        let kept = name.len().min(252 - hash.len());
                        meta.name.as_deref() == Some(&format!("{}-{hash}", &name[..kept]))
                    })
            })
            .collect();
        Ok((api, sets))
    }

    /// Delete these ReplicaSets and their pods, and with `wait`, wait until
    /// the pods have stopped.
    pub(crate) async fn release(
        &self,
        manifest: &Manifest,
        (api, sets): &(Api<ReplicaSet>, Vec<ReplicaSet>),
        wait: bool,
    ) -> Result<()> {
        let uids = sets
            .iter()
            .filter_map(|set| set.metadata.uid.clone())
            .collect::<Vec<_>>();
        for (set, uid) in sets.iter().zip(&uids) {
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    uid: Some(uid.clone()),
                    resource_version: None,
                }),
                ..DeleteParams::foreground()
            };
            match api.delete(&set.name_any(), &params).await {
                Err(kube::Error::Api(status)) if status.code == 404 => {}
                result => {
                    result.map_err(classify)?;
                }
            }
        }
        if !wait {
            return Ok(());
        }
        let uids = &uids;
        self.until("the old pods to stop", manifest, || async move {
            let sets = api.list_metadata(&Default::default()).await;
            let mut sets = sets.map_err(classify)?.items.into_iter();
            Ok(!sets.any(|set| set.metadata.uid.is_some_and(|uid| uids.contains(&uid))))
        })
        .await
    }

    /// The pods of a Deployment's current revision that are not being removed.
    pub(crate) async fn revision_pods(
        &self,
        manifest: &Manifest,
        deployment: &DynamicObject,
    ) -> Result<Vec<Pod>> {
        const REVISION: &str = "deployment.kubernetes.io/revision";
        let (Some(namespace), Some(revision), Some(uid)) = (
            manifest.namespace(),
            deployment.annotations().get(REVISION),
            &deployment.metadata.uid,
        ) else {
            return Ok(Vec::new());
        };
        let current = |set: &kube::core::ObjectMeta| {
            set.annotations.as_ref().and_then(|a| a.get(REVISION)) == Some(revision)
        };
        let client = self.session().await?.client.clone();
        let pods =
            crate::logs::controlled_pods(client, namespace, "Deployment", uid.clone(), current);
        let pods = pods.await.map_err(classify)?.into_iter();
        // A pod being removed, for example by a scale-down, stops on purpose.
        Ok(pods
            .filter(|pod| pod.metadata.deletion_timestamp.is_none())
            .collect())
    }

    /// Restart counts before a write to this Deployment.
    pub(crate) async fn restarts(
        &self,
        manifest: &Manifest,
        current: Option<&DynamicObject>,
    ) -> Result<Restarts> {
        let mut counts = Restarts::new();
        let Some(current) = current else {
            return Ok(counts);
        };
        for pod in self.revision_pods(manifest, current).await? {
            let uid = pod.metadata.uid.unwrap_or_default();
            for status in pod
                .status
                .and_then(|s| s.container_statuses)
                .into_iter()
                .flatten()
            {
                counts.insert((uid.clone(), status.name), status.restart_count);
            }
        }
        Ok(counts)
    }

    /// A container that exits during a rollout does not become healthy by
    /// waiting for the progress deadline. Report its exit and last output.
    pub(crate) async fn check_containers(
        &self,
        manifest: &Manifest,
        deployment: &DynamicObject,
        baseline: &Restarts,
    ) -> Result<()> {
        use kube::api::LogParams;
        let client = self.session().await?.client.clone();
        let pods = Api::<Pod>::namespaced(client, manifest.namespace().unwrap_or("default"));
        for pod in self.revision_pods(manifest, deployment).await? {
            let (Some(name), Some(pod_uid)) = (&pod.metadata.name, &pod.metadata.uid) else {
                continue;
            };
            let statuses = pod.status.and_then(|s| s.container_statuses);
            for status in statuses.into_iter().flatten() {
                let key = (pod_uid.clone(), status.name.clone());
                let before = baseline.get(&key).copied().unwrap_or(0);
                let now = status.state.as_ref().and_then(|s| s.terminated.as_ref());
                let last = status
                    .last_state
                    .as_ref()
                    .and_then(|s| s.terminated.as_ref());
                let exited = match (now, last) {
                    (Some(now), _) if now.exit_code != 0 => now,
                    (_, Some(last)) if status.restart_count > before => last,
                    _ => continue,
                };
                // After a restart, the failed run's output is the previous log.
                let params = LogParams {
                    container: Some(status.name.clone()),
                    previous: now.is_none(),
                    tail_lines: Some(10),
                    limit_bytes: Some(4096),
                    ..Default::default()
                };
                let output = pods.logs(name, &params).await.unwrap_or_default();
                let mut output: String =
                    output.lines().map(|line| format!("\n  | {line}")).collect();
                if output.is_empty() {
                    output = " none".into();
                }
                let why = exited
                    .reason
                    .as_deref()
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default();
                bail!(
                    "{}: container {} in pod {name} stopped with exit code {}{why} during the rollout. Last log lines:{output}",
                    manifest.key(),
                    status.name,
                    exited.exit_code,
                );
            }
        }
        Ok(())
    }
}
