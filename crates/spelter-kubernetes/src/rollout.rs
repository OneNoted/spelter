use std::collections::BTreeMap;

use k8s_openapi::api::{
    apps::v1::ReplicaSet,
    core::v1::{ContainerStatus, Pod},
};
use kube::{
    Api, ResourceExt,
    api::{DeleteParams, DynamicObject, Preconditions},
};
use spelter::{Result, bail};

use crate::{
    Kubernetes, Manifest,
    manifest::{OWNER, STACK},
    object::{Owner, classify},
};

pub(crate) fn deployment(manifest: &Manifest) -> bool {
    manifest.group_version().0 == "apps" && manifest.kind() == "Deployment"
}

pub(crate) fn rolling_deployment(manifest: &Manifest) -> bool {
    deployment(manifest) && manifest.as_json()["spec"]["strategy"]["type"] != "Recreate"
}

pub(crate) type Restarts = BTreeMap<(String, String), i32>;

impl Kubernetes {
    // A Deployment's selector is fixed.
    // https://kubernetes.io/docs/concepts/workloads/controllers/deployment/#label-selector-updates

    pub(crate) async fn left_behind(
        &self,
        manifest: &Manifest,
        owner: Owner<'_>,
    ) -> Result<(Api<ReplicaSet>, Vec<ReplicaSet>)> {
        let stack = owner.stack();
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
                        .is_some_and(|a| a.contains_key(OWNER) && a.get(STACK) == Some(&stack))
                    && hash.is_some_and(|hash| {
                        let kept = name.len().min(252 - hash.len());
                        meta.name.as_deref() == Some(&format!("{}-{hash}", &name[..kept]))
                    })
            })
            .collect();
        Ok((api, sets))
    }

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
        Ok(pods
            .filter(|pod| pod.metadata.deletion_timestamp.is_none())
            .collect())
    }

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

    pub(crate) async fn check_containers(
        &self,
        manifest: &Manifest,
        deployment: &DynamicObject,
        baseline: &Restarts,
    ) -> Result<()> {
        let pods = self.revision_pods(manifest, deployment).await?;
        if let Some((stopped, output)) = self.stopped(manifest, pods, baseline).await? {
            bail!(
                "{}: {stopped} during the rollout. Last log lines:{output}",
                manifest.key()
            );
        }
        Ok(())
    }

    pub(crate) async fn failed_job(
        &self,
        manifest: &Manifest,
        job: &DynamicObject,
        reason: &str,
    ) -> spelter::Error {
        let failed = spelter::Error::msg(format!("Job {} failed ({reason})", manifest.name()));
        let (Some(namespace), Some(uid)) = (manifest.namespace(), job.metadata.uid.clone()) else {
            return failed;
        };
        let stopped = async {
            let client = self.session().await?.client.clone();
            let pods = crate::logs::controlled_pods(client, namespace, "Job", uid, |_| true)
                .await
                .map_err(classify)?;
            self.stopped(manifest, pods, &Restarts::new()).await
        };
        match stopped.await {
            Ok(Some((stopped, output))) => spelter::Error::msg(format!(
                "Job {} failed ({reason}): {stopped}. Last log lines:{output}",
                manifest.name()
            )),
            _ => failed,
        }
    }

    async fn stopped(
        &self,
        manifest: &Manifest,
        pods: Vec<Pod>,
        baseline: &Restarts,
    ) -> Result<Option<(String, String)>> {
        let client = self.session().await?.client.clone();
        let api = Api::<Pod>::namespaced(client, manifest.namespace().unwrap_or("default"));
        for pod in pods {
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
                let output = last_lines(&api, name, &status, now.is_some()).await;
                let why = exited
                    .reason
                    .as_deref()
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default();
                let stopped = format!(
                    "container {} in pod {name} stopped with exit code {}{why}",
                    status.name, exited.exit_code,
                );
                return Ok(Some((stopped, output)));
            }
        }
        Ok(None)
    }
}

async fn last_lines(pods: &Api<Pod>, pod: &str, status: &ContainerStatus, current: bool) -> String {
    use kube::api::LogParams;
    let read = |previous| LogParams {
        container: Some(status.name.clone()),
        previous,
        tail_lines: Some(10),
        limit_bytes: Some(4096),
        ..Default::default()
    };
    let output = if current {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let output = pods.logs(pod, &read(false)).await.unwrap_or_default();
        let restarted = pods.get(pod).await.ok().and_then(|pod| {
            let statuses = pod.status?.container_statuses?;
            statuses.into_iter().find(|now| now.name == status.name)
        });
        if restarted.is_some_and(|now| now.restart_count > status.restart_count) {
            pods.logs(pod, &read(true)).await.unwrap_or_default()
        } else {
            output
        }
    } else {
        pods.logs(pod, &read(true)).await.unwrap_or_default()
    };
    let output: String = output.lines().map(|line| format!("\n  | {line}")).collect();
    if output.is_empty() {
        " none".into()
    } else {
        output
    }
}
