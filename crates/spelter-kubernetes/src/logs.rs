//! Follow controller UIDs instead of trusting shared labels or pod names.
use std::collections::BTreeSet;

use k8s_openapi::{
    api::{apps::v1::ReplicaSet, batch::v1::Job, core::v1::Pod},
    apimachinery::pkg::apis::meta::v1::ObjectMeta,
    jiff::Timestamp,
};
use kube::{Api, Client, api::LogParams};
use spelter::{
    Error, LogLine, LogQuery, LogStream, Observe, Result,
    futures::{AsyncBufReadExt, StreamExt, TryStreamExt, stream},
};

use crate::{Kubernetes, manifest::ObjectKind};

pub(crate) fn source<R: ObjectKind>(
    kube: &Kubernetes,
    target: Observe<'_, R>,
    query: LogQuery,
) -> Result<Option<LogStream>> {
    let manifest = &target.props.manifest;
    let path = match (manifest.version(), manifest.kind()) {
        ("v1", "Pod") => "/spec/containers",
        ("apps/v1", "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet")
        | ("batch/v1", "Job") => "/spec/template/spec/containers",
        ("batch/v1", "CronJob") => "/spec/jobTemplate/spec/template/spec/containers",
        _ => return Ok(None),
    };
    let containers: Vec<_> = manifest
        .as_json()
        .pointer(path)
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v["name"].as_str().map(str::to_owned))
        .collect();
    if containers.is_empty() {
        return Err(Error::invalid("no declared containers for Kubernetes logs"));
    }
    let namespace = manifest
        .namespace()
        .ok_or_else(|| Error::invalid("missing log namespace"))?
        .to_owned();
    let uid = target
        .attrs
        .ok_or_else(|| Error::conflict("missing deployed workload UID"))?
        .uid
        .clone();
    let kind = manifest.kind().to_owned();
    let name = manifest.name().to_owned();
    let kube = kube.clone();
    Ok(Some(
        stream::once(async move {
            let client = kube.session().await?.client.clone();
            let pods = Api::<Pod>::namespaced(client.clone(), &namespace);
            let targets = if kind == "Pod" {
                vec![(name, uid)]
            } else {
                controlled_pods(client, &namespace, &kind, uid, |_| true)
                    .await?
                    .into_iter()
                    .filter_map(|pod| Some((pod.metadata.name?, pod.metadata.uid?)))
                    .collect()
            };
            let mut streams = Vec::new();
            for (pod, uid) in targets {
                for container in &containers {
                    streams.push(lines(
                        pods.clone(),
                        pod.clone(),
                        uid.clone(),
                        container.clone(),
                        query,
                    ));
                }
            }
            Ok::<LogStream, Error>(stream::select_all(streams).boxed())
        })
        .try_flatten()
        .boxed(),
    ))
}

/// The UID of the object's controller, if it has one.
pub(crate) fn controller(meta: &ObjectMeta) -> Option<&str> {
    meta.owner_references
        .iter()
        .flatten()
        .find(|owner| owner.controller == Some(true))
        .map(|owner| owner.uid.as_str())
}

/// The pods that the workload with this UID controls, directly or through
/// those of its ReplicaSets or Jobs that `child` accepts.
pub(crate) async fn controlled_pods(
    client: Client,
    namespace: &str,
    kind: &str,
    uid: String,
    child: impl Fn(&ObjectMeta) -> bool,
) -> kube::Result<Vec<Pod>> {
    let list = Default::default();
    let children: Option<Vec<ObjectMeta>> = match kind {
        "Deployment" => Some(
            Api::<ReplicaSet>::namespaced(client.clone(), namespace)
                .list_metadata(&list)
                .await?
                .into_iter()
                .map(|set| set.metadata)
                .collect(),
        ),
        "CronJob" => Some(
            Api::<Job>::namespaced(client.clone(), namespace)
                .list_metadata(&list)
                .await?
                .into_iter()
                .map(|job| job.metadata)
                .collect(),
        ),
        // Other workloads control their pods directly.
        _ => None,
    };
    let owners: BTreeSet<String> = match children {
        Some(children) => children
            .into_iter()
            .filter(|meta| controller(meta) == Some(uid.as_str()) && child(meta))
            .filter_map(|meta| meta.uid)
            .collect(),
        None => BTreeSet::from([uid]),
    };
    let pods = Api::<Pod>::namespaced(client, namespace)
        .list(&list)
        .await?;
    Ok(pods
        .items
        .into_iter()
        .filter(|pod| controller(&pod.metadata).is_some_and(|uid| owners.contains(uid)))
        .collect())
}

fn lines(
    pods: Api<Pod>,
    pod: String,
    uid: String,
    container: String,
    query: LogQuery,
) -> LogStream {
    stream::once(async move {
        // pods/log takes a name only. Check it again before opening the stream.
        if pods.get_metadata(&pod).await?.metadata.uid.as_ref() != Some(&uid) {
            return Err(Error::conflict(
                "the selected pod was replaced before reading its logs",
            ));
        }
        let source = format!("{pod}/{container}");
        let params = LogParams {
            container: Some(container),
            follow: query.tail,
            timestamps: true,
            since_time: query.since.map(Timestamp::try_from).transpose()?,
            tail_lines: query.limit.map(i64::try_from).transpose()?,
            ..Default::default()
        };
        let logs = pods.log_stream(&pod, &params).await?;
        Ok(logs.lines().map(move |line| {
            let line = line?;
            let (time, message) = line
                .split_once(' ')
                .ok_or_else(|| Error::invalid("missing pod log timestamp"))?;
            Ok(LogLine {
                timestamp: time.parse::<Timestamp>()?.into(),
                source: Some(source.clone()),
                message: message.to_owned(),
            })
        }))
    })
    .try_flatten()
    .boxed()
}
