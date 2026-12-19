# Rust applications on Kubernetes

Start with [Links](../examples/links/README.md) for a complete application.
The [provider crate](../crates/spelter-kubernetes) manages objects on an
existing cluster. For development it creates a fresh local kind cluster.

## Start in an empty directory

Install the [Cargo command](../README.md#try-it) and the [local tools](#local-development).
From the parent directory of the new project, run

```sh
cargo spelter new kubernetes hello-web
cd hello-web
cargo spelter graph
cargo spelter explain page
cargo spelter dev --port 0
```

Open the printed loopback address. Edit the greeting in `src/main.rs` and
save. Spelter rebuilds the service and rolls out the ConfigMap change. Stop
with Ctrl-C. The [starter](../crates/cargo-spelter/templates/kubernetes.rs)
is one ordinary Rust binary. The same `main` deploys the stack and, built
for the image, runs in the pod.

To check the whole build without a cluster, run
`cargo spelter document --closed --stage preview` in the new project.
Look for the image reference ending in `@sha256:…`. A manual
`cargo build --target x86_64-unknown-linux-musl` keeps the deployment
client in and can require a C cross-compiler. Spelter sets the runtime
flag and links with `rust-lld`, the linker bundled with Rust, for you.

The starter uses the SDK checkout that built the launcher when available.
Pass `--sdk /path/to/spelter` for another checkout or `--sdk bundled` to
copy a self-contained SDK source tree under `vendor/`. The project still
needs Cargo dependencies from the registry or a warm local cache. Before
sharing the project, check its dependency paths.

## Local development

The tested environment is Linux x86-64 with a running Docker engine or
rootless Podman, kind, kubectl, Rust and the [Cargo launcher](../README.md#try-it).
Install the musl target and start from the repository root.

```sh
rustup target add x86_64-unknown-linux-musl
cd examples/links
cargo spelter graph --stage preview
cargo spelter dev --stage preview --port 0
```

For a disposable cluster, `dev` checks `docker info` and then `podman info`.
It uses the first working runtime for the whole session, including image
delivery, test commands and cleanup. To choose one explicitly, set
`KIND_EXPERIMENTAL_PROVIDER=docker` or `KIND_EXPERIMENTAL_PROVIDER=podman`.
Spelter stops if the selected runtime is unavailable. On Linux with Podman
and a user session bus, the launcher uses a delegated systemd scope.
See [kind's rootless setup](https://kind.sigs.k8s.io/docs/user/rootless/)
if your engine needs cgroup delegation.

A first run downloads the kind node and application images.
`SPELTER_KIND_IMAGE` overrides the node image. `SPELTER_KIND_ARCHIVE`
optionally preloads an image archive.

The dev service owns a private kubeconfig and in-memory state, verifies
the cluster destination, loads the built image and forwards the selected
Service to loopback. It streams logs and watches Cargo sources. A compile
failure leaves the previous version running. Fix the source to retry.
Stop with Ctrl-C to remove the cluster. A hard kill can leave a cluster
named `spelter-dev-…`. Check its exact name with `kind get clusters`
before cleaning it up.

Making the cluster is most of a start. `SPELTER_DEV_CLUSTER=NAME` keeps
one kind cluster of that name between sessions: the first session makes
it, each session destroys what it deployed when it stops, and the cluster
stays. A dev session is disposable by definition, so everything it
declares is declared with `.destroy()`, kept or protected or not, on every
host: its stage goes when the session ends, with whatever someone put in
its namespace meanwhile. A session reuses only a cluster that `cargo spelter dev` made, and
refuses any other of that name. It never deletes what it cannot show to be
its own: a namespace someone else made under a name the stack declares is
refused like anything else that exists already. A session that was killed
leaves its objects in the cluster, and the next one is refused for the same
reason; delete the cluster with `kind delete cluster --name NAME` and start
again. Two sessions of one stack and stage must not share a cluster.

The URL `dev` prints stays the same across rollouts. A request that arrives
while a pod is being replaced may be cut off; a GET, HEAD or OPTIONS is then
sent again to the new pod, and any other request is not, since sending it
twice could do its work twice.

`dev NAME` selects a Service by name or logical ID. Without a name, Spelter
uses the `service` stack output or the only Service. `dev -- COMMAND` runs a
test with `SPELTER_URL`, `KUBECONFIG`, `SPELTER_KUBE_CONTEXT` and
`SPELTER_KUBE_NAMESPACE` set, then tears down. The child has access to
that temporary cluster. `dev --prepare` emits the closed local document
without starting kind.

Local dev rejects remote resources, cross-stage imports, secret inputs and
callbacks that haven't been materialized. It ignores remote image
repositories. Rust declarations, build scripts, charts and commands are
native code and inputs that you must trust.

## Target an existing cluster

Use a dedicated test cluster for Links. Its database and both Redis services
use ephemeral pod storage. Choose the cluster explicitly. The default
provider never silently falls back to your current kubeconfig context.

```sh
# Run in examples/links. Select a context you control.
export SPELTER_KUBE_CONTEXT=kind-my-test
cargo spelter auth profiles kubernetes
cargo spelter auth status kubernetes
cargo spelter plan --stage preview
cargo spelter deploy --stage preview
cargo spelter drift --stage preview
cargo spelter destroy --stage preview
```

A kind context must match the local cluster's endpoint and trust roots.
For an existing kind cluster, set `KIND_EXPERIMENTAL_PROVIDER` to the
runtime that owns it if you used something other than Docker.
For other clusters, also set `SPELTER_KUBE_REPOSITORY` to a repository
such as `registry.example.org/team/links`, with no tag or digest. Install
skopeo, configure its registry login and give cluster nodes pull access.
Spelter publishes a content-addressed tag with `--preserve-digests` and
checks the registry bytes. The pod always uses the digest. A private
registry may also require cluster-side configuration or a custom manifest.

Use `Kubernetes::context("test")` or `Kubernetes::from_kubeconfig(path, "test")`
for an explicitly configured provider. The default client checks `--profile`,
then `SPELTER_KUBE_CONTEXT`, then `SPELTER_PROFILE`. The auth command asks
the server for a [SelfSubjectReview](https://kubernetes.io/docs/reference/access-authn-authz/authentication/#self-subject-review)
and shows the username and destination. Use
[separate configurations](providers.md#select-clients-without-serializing-credentials)
for multiple clusters. State records the API endpoint and a fingerprint of
its trust settings. A kubeconfig context name alone cannot authorize a move.

## Declare a workload

A workload is a `Deployment`, a `Job` or a `CronJob`, built from a handler
or from an image. A handler is a plain `async fn` whose argument is what
the workload is given: a struct of bindings, each field one capability.
Declare a workload as a type when something else must name it, and add
it to a namespace.

```rust
use axum::{Router, routing::get};
use spelter::prelude::*;
use spelter_kubernetes::{Deployment, Job, Namespace, Service};

declare! {
    pub Api: Deployment<Store> = Deployment::new("api").handler(serve).replicas(2);
    pub Migrate: Job<Store> = Job::new("migrate").handler(migrate).runs_first();
    pub Postgres: Deployment = Deployment::new("postgres").image(POSTGRES).port(5432);
}

#[derive(Bindings)]
pub struct Store {
    database: Service<Postgres>,
}

async fn serve(store: Store) -> Result<Router> {
    let address = store.database.address().to_owned();
    Ok(Router::new().route("/", get(async move || address)))
}

async fn migrate(store: Store) -> Result<()> {
    println!("migrating {}", store.database.address());
    Ok(())
}

async fn stack(cx: Scope) -> Result<Outputs> {
    let ns = Namespace::stage(&cx)?;
    ns.add(Postgres);
    ns.add(Migrate);
    let api = ns.add(Api);
    Ok(outputs! { service: api.name(), port: api.port() })
}
```

`.handler(f)` attaches the code, as it does on a Lambda function or a
Worker, and what `f` returns says how the pod runs it:

- A `Router` is served. Spelter listens on port 8080, on IPv6 and IPv4
  at once, unless `.port(n)` says otherwise, answers the readiness probe at
  `/ready` unless the routes answer it themselves, and finishes the
  requests in flight when the pod is asked to stop. Use `.readiness(path)`
  for another path. Only a served Deployment, or an image's with a port,
  can be called as `Service<T>`.
- `()` is a process that is not HTTP, such as a queue consumer, which runs
  until it ends or is told to stop. A Deployment without a port is ready
  once what it is given has connected and its own code has started.
  Select on `spelter_kubernetes::shutdown()` to stop cleanly on SIGTERM.
  A Job's and a CronJob's handler return `()` and run to completion.
- `.image(reference)` runs a container image built elsewhere. Only such a
  workload has `command`, `args`, `run_as`, `writable_root`, `secret`,
  `secret_key` and `config_key`, since a handler's command is this program.
  A workload with neither a handler nor an image does not compile, and
  the compiler says to give it `.handler(f)` or `.image(reference)`.
- `Job::runs_first()` makes every other workload in the namespace that
  runs this program wait until the Job has completed, as services wait
  for their migration. `.after(&deployed)` orders one workload after
  another.

A workload's ID is its Kubernetes name, so it must be a DNS label:
lowercase letters, digits and `-`. Its ServiceAccount, its Role and
RoleBinding when it reads ConfigMaps through the API, and its Service when
it has a port, go with it, with IDs below it such as `api/Service`. They
follow its removal policy, protection, provider and renames. A stack
deployed before workloads were built from handlers had each workload's
object at `api/Workload`; it moves to `api` on the next deploy without the
program saying so.

`ns.add` returns what the workload became, not a `Result`. A mistake in
it, such as a binding that names a ConfigMap nobody declares, is reported
with the program's other mistakes once the program has finished, with the
`ns.add` and the source line it was made at, as `cx.add` collects its own.

One `main` deploys the stack and runs in every pod.

```rust
fn main() -> App {
    Stack::new("links").program(links::stack)
}
```

The image build sets `--cfg spelter_function`, which leaves the Kubernetes
client, image tools and cluster credentials out of the pod's binary. The
provider tells each pod which workload it is through `SPELTER_FUNCTION`,
and the program finds that workload's handler the way it declared it, so
the pod's code and its declaration cannot disagree. The program also runs
when a pod starts, and when kubelet asks a process whether it is ready.
Keep its body declarative: read files and call services inside handlers.

An image reference in the illustrative form works for a regular plan. Use
an actual `repository@sha256:…` digest for a [saved approval](approvals.md).
`Namespace::existing` borrows an existing namespace. `Namespace::stage`
derives a dedicated name from the stack and stage. `Namespace::dedicated`
takes a name directly. **Deleting a dedicated namespace also deletes
objects added by others, and every claim's data in it.** Never use it for
a shared namespace. A dedicated namespace goes with its stage when nothing
declared in it is kept, as in Links. When something in it is kept, such as
a claim, the namespace is [kept](#what-holds-data) too.

Every workload gets its own ServiceAccount. The pod runs as non-root with
a read-only root filesystem, a default seccomp profile, no added
capabilities and no API token. `read_config_map("settings")` opts into API
access and generates a Role and RoleBinding limited to named ConfigMaps.
Prefer a mounted `config_key!` field for simple configuration. It needs no
API token. A port declares a ClusterIP Service. An image's port is checked
with TCP unless `.readiness(path)` names an HTTP path. `ns.ingress(...)`
adds an explicit route through an existing ingress controller.

### Application clients

- A Deployment that others call is declared as a type. A caller binds
  `Service<Api>`, which reads the name and port from the declaration, so
  each is stated once. The caller receives the private address and none
  of the server's own bindings. Declarations may come in any order. See
  the [Links gateway](../examples/links/src/gateway.rs).
- `service!(pub Api, "api", 8080)` declares a client of a Service that
  another owner manages. Borrow it with `ns.existing_service("api", 8080)?`.
- `config_key!(Greeting, "settings", "message")` reads a public ConfigMap
  key. Changes to a managed ConfigMap update the pod template and roll the
  consumer. Borrow a ConfigMap that another owner manages with
  `ns.existing_config_map("settings")?`.
- `secret_key!(Token, "api-token", "token")` mounts a key from an existing
  Secret. `generated_key!(Token, "api-token", "token")` requests a new
  immutable Secret when first used. The stack never gets the value.
  Multiple consumers can share one generated key. Use separate names for
  independent credentials. On loss, restore the original or rotate to a
  new name explicitly. A borrowed key has no Spelter lifecycle. A write to
  a Secret that a long-running workload reads rolls the workload on the
  next deploy. Kubernetes keeps no version of a Secret's data alone, so a
  write that changes only its labels or annotations rolls it too.
- To turn several fields into one ready client, implement `Connector` and
  use `Connected<T>`. See the [database roles](../examples/links/src/database.rs)
  and [Redis identities](../examples/links/src/storage.rs).
- An image can receive `.secret::<Token>("API_TOKEN")` or
  `.secret_key("API_TOKEN", "api-token", "token")`. Treat `.env`, command
  text, ConfigMaps, Helm values and arbitrary manifests as public.

Kubernetes makes a mounted value available to its receiving container.
Spelter cannot prevent that container, another privileged process or an
administrator from reading or disclosing it. The API permission to get
Secret metadata is also powerful. Scope provider credentials accordingly.

### The image

Every handler runs in an image of this program. Inspecting the graph does
not compile it. Planning finds the running binary's Cargo package, builds
only that package for Linux musl with the runtime flag, links it with
`rust-lld` and records the executable digest. Workloads that share an
image share one build and one delivery. Give a workload another with
`.build(RustImage::new()...)`: `.release()` for an optimized build,
`.feature("name")` and `.no_default_features()` for features,
`.linker(...)` and `.c_compiler(...)` for a dependency that compiles C,
such as ring, and `.binary("other")` for another binary of the workspace
whose `main` declares the same workloads. Two declarations of one image
must agree on the build, including features and architecture.

The provider constructs a deterministic single-binary OCI image. Kind
needs no Dockerfile, shell build script or registry. Architecture
selection supports amd64 and arm64 with the corresponding Rust target and
linker. The automated checks exercise amd64.

The image contains the binary, Mozilla's root certificates at
`/etc/ssl/certs/ca-certificates.crt` as pinned by `Cargo.lock`, an
`/etc/passwd` for UID 65532 and nothing else: no OS packages or shell.
Add a private CA with `.ca_certificates("ca.pem")`. Every workload mounts
an empty `/tmp`, and the root filesystem stays read-only.
Planning checks that the built executable is static, targets the nodes
and carries no deployer: a project whose cargo config keeps the runtime
flag from the compiler is refused with the reason. Because releases and
stages can share the same bytes, image deliveries default to retention.
Replacing an image keeps the old digest. Stage teardown lists the delivery
as `forget` and issues no image delete. The node or registry controls
garbage collection. A scope with `RemovalPolicy::Protect` still blocks
replacement and teardown.

An edit that changes the Links executable changes one image digest. Every
workload that runs it then gets the new image, including a new migration
Job. A changed Job template gets a new physical name. Write migrations so
retries are safe. A plan says `containers[0].image changed` on each such
workload, so the update reads as the new build it is.

On a real cluster every edit, however small, therefore rolls every Rust
Deployment, runs the `runs_first` Jobs again and changes every CronJob,
each pod pulling the new image. Expect that cost on each deploy, and keep
what runs first quick and safe to repeat.

## Objects, custom resources and charts

Use `ns.apply("Id", object)?` for a serializable API object. Use
`ns.install(Bundle::yaml("app", input)?)?` for multiple documents.
`ns.chart(Chart::local("app", "./chart"))?` and
`Chart::versioned("app", "oci://…", "1.2.3")` use `helm template`.
The plan contains individual objects. There is no Helm release record,
hook runner or automatic rollback. Rendered Secret objects, server-written
identity fields and cross-namespace objects are rejected. Keep chart values
public. An explicit version can still be republished. Review the rendered
document and image digests.

Declare namespaces separately. Cluster-scoped objects in bundles require
`allow_cluster_objects()`. **Removing a CRD deletes every instance in
every namespace**, so a CRD is [retained](#what-holds-data) unless the
program says otherwise. The [cluster tests](../crates/spelter-kubernetes/tests/cluster.rs)
install a CRD and an instance in one pass. Arbitrary custom resources do
not automatically have a readiness or permissions model.

### What holds data

- **Deletions.** The plan names each object the deploy deletes and each
  object Kubernetes then deletes by ownership or containment, once. Nothing
  else goes by those routes. The plan follows ownership through controller
  machinery too. When a deletion takes a Pod, the plan names what it owns,
  including generic ephemeral claims and their reclaimed volumes.
  The table below identifies the disposable machinery itself.
- **Writes.** A create, update, adoption or resumed deploy protects claims
  and volumes that exist when the plan is made. The same four tiers below
  decide these losses. A StatefulSet with `whenScaled: Delete` gives up
  claims when its size falls or its ordinals move. A HorizontalPodAutoscaler
  can force that scale-down by setting a lower maximum. A released volume
  whose reclaim policy becomes `Delete` deletes itself. With `Delete`,
  a reference to a missing claim UID can also release a volume, as can
  a claim bound elsewhere for a dynamically provisioned volume. These
  are the built-in cases the plan checks. A claim created during this
  deploy held no data at review. The deploy checks again before these
  writes and stops for a new plan if an earlier write made another loss
  possible.
- **Controller replacement.** A write or the cluster can replace Pods,
  ReplicaSets, ControllerRevisions, a CronJob's Jobs and a Job's Pods.
  What has only that machinery as owner goes with it. This includes a
  Pod's [generic ephemeral claims](https://kubernetes.io/docs/concepts/storage/ephemeral-volumes/#persistentvolumeclaim-naming)
  and any other claim it alone owns, with the volumes reclaimed with
  those claims. The plan does not name these losses on a rollout,
  adoption by selector, history cleanup, eviction
  or other controller replacement. Check what operators make Pods own
  before trusting data to them.
- **Other controllers.** What a finalizer's controller then does is outside
  the plan, inside or outside the cluster. The same applies to an operator
  reacting to a custom resource, other autoscaling decisions and anything
  else controllers do for their own reasons. A volume provisioner's helper
  pods are outside the plan.
- **Job lifetime.** A Job with a time to live deletes itself. The plan
  prints the declared delay on the Job's change and refuses nothing for it.
  For example, `this Job deletes itself 0 s after it finishes
  (ttlSecondsAfterFinished)` is a request for immediate cleanup.

A plan that deletes an object reads from the cluster what Kubernetes
deletes along with it:

- A namespace takes everything in it, owned or not. What names the
  namespace itself as owner outside it, such as a ClusterRoleBinding, a
  ConfigMap in another namespace or a volume, stays: Spelter deletes a
  namespace with `propagationPolicy: Orphan`, which leaves those and does
  not change what the namespace's own finalization deletes.
- A namespaced object takes every object in its namespace whose owner
  references lead to it, of every kind that can be listed, through any
  number of links: a Secret made by hand that names a declared ConfigMap
  as owner, a claim a pod owns, a ConfigMap that Secret owns. An object
  with several owners goes only once the last of them goes, as the
  garbage collector has it: one that something the plan keeps also owns
  stays, and is not named. So does one whose other owner is what
  Kubernetes puts in every namespace, such as the `default`
  ServiceAccount, or an owner of a kind the deployer may not list, which
  may still be there.
- A ServiceAccount takes its long-lived token Secrets, by their
  annotation, and a Service the Endpoints of its name, made by hand for a
  Service without a selector: their controllers delete them by name,
  whatever else owns them.
- A CustomResourceDefinition takes its custom resources everywhere, and
  what they take. What names the definition itself as owner stays: the
  API server does not honour `Orphan` on a definition's deletion, so
  Spelter sets the `orphan` finalizer on it first, which the garbage
  collector acts on whoever set it.
- Any other cluster-scoped object takes nothing. What names it as owner
  can be in any namespace, and a plan does not read them all, so Spelter
  deletes it with `propagationPolicy: Orphan`: Kubernetes drops the owner
  reference from what named it and leaves that. An object that a
  namespaced deletion takes and that a cluster-scoped one also owns goes
  only if the cluster-scoped one goes first, so Spelter deletes that one
  first.
- A claim that goes takes its volume when the volume's reclaim policy is
  Delete, or Recycle, which scrubs it. The volume holds the data: its line
  says the loss, and the claim's does not. A claim whose volume stays
  loses nothing.
- A VolumeSnapshot takes its content when the content's deletion policy is
  Delete, and the content says the loss.
- A rolling Deployment that makes way for its replacement is deleted with
  `Orphan`, so that its pods serve until the replacement is ready: what
  names it as owner stays, and only what its ReplicaSets and pods take
  goes, once the replacement retires them.

`Orphan` leaves what names an object as owner only once the garbage
collector watches that object's kind. It rereads discovery every thirty
seconds, counted from the end of its last read, and a read that finds new
kinds waits up to thirty more for their caches
([`syncPeriod`](https://github.com/kubernetes/kubernetes/blob/v1.36.4/cmd/kube-controller-manager/app/core.go#L734-L746),
[`Sync`](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/garbagecollector/garbagecollector.go#L190-L264)).
Until then a dangling owner can cost a custom resource its life. Before an
`Orphan` deletion, Spelter waits only to protect dependents of a kind the
collector may not yet watch. It checks definitions established less than
65 seconds ago for a dependent that should stay. A kind whose objects
the deployer cannot list could hide one. If the deployer cannot list
definitions, it looks for actual dependents of non-built-in kinds and
uses their age as a lower bound on the kind's age. A wait names the
kind, owner, risk and time remaining.

Deleting a young definition can leave an object that should go if its
owner disappears before the collector sees the kind. Spelter waits for
the same discovery interval only when it finds such a dependent and
names it in the wait message. A definition whose instances own nothing
can go immediately. A custom resource can go with background propagation,
without waiting for the collector to start watching its kind.

The [StatefulSet controller](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/statefulset/stateful_set_control.go#L530-L635)
uses the [retention policy](https://kubernetes.io/docs/concepts/workloads/controllers/statefulset/#persistentvolumeclaim-retention)
for each claim template and ordinal. The [autoscaler](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/podautoscaler/horizontal.go#L874-L877)
can lower the replica count even without metrics. Raising the set above
that limit can put previously retained claims back in use and then delete
them. With both writes in one deploy, the later check sees what the first
write changed. It can stop a partly applied deploy before a claim goes.
Plan again to review the claims
and bound volumes by name. A [released volume](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/volume/persistentvolume/pv_controller.go#L664-L686)
can be reclaimed even if an earlier attempt failed. The controller checks
[claim UIDs](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/volume/persistentvolume/pv_controller.go#L598-L664)
and [provisioned volumes whose claims bound elsewhere](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/volume/persistentvolume/pv_controller.go#L728-L748)
before [running the reclaim policy](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/volume/persistentvolume/pv_controller.go#L1181-L1215).
A write that would delete the very volume it declares is refused.

Changing `podManagementPolicy` requires a new StatefulSet under the same
name. The program keeps a StatefulSet on removal by default. To replace it, first put
`.destroy()` on the set and deploy without replacing it. If `whenDeleted`
is `Delete`, set it to `Retain` in that same deploy or the claims and
their data go with the old set. Then change `podManagementPolicy`.

For each object the plan finds, the first applicable tier decides.

| Tier | What the plan finds | Decision |
| --- | --- | --- |
| 1 | The plan keeps, retains or forgets the object, or a partial deploy leaves it alone. | Refuse, naming both resources. |
| 2 | The object holds data, including a volume that will be deleted or scrubbed, or snapshot content that will be deleted. | Refuse unless a deletion or write that takes it carries `.destroy()`. Say what would be lost. |
| 3 | A kind could not be listed, discovery was stale or an undeclared dependent has an unfamiliar finalizer. | Refuse without the word. With it, say what could not be checked and why. |
| 4 | Anything else the stack does not hold. | Name it once. Approval is consent. |

An object held by another stack or stage always stops the plan. A deletion
blocked by an object that would stay also stops it. A declared object the
plan deletes has its own change. Objects already being deleted go anyway.
The text counts objects beyond five of one kind, except those that hold
data. JSON names each one.

If a namespaced object can be deleted without taking what could not be
checked, Spelter deletes it and each named dependent individually with
`Orphan`. The plan says what stays and why. This does not work for a whole
namespace or definition. A list that returns 429 or 503, or takes over
ten seconds, identifies the affected kind and suggests checking its
storage and conversion webhook.

Turning retention off or setting `.destroy()` on an existing resource
shows what a later destroy would take or why it would stop. The preview
accounts for what this plan deletes, what the program protects and which
resources carry the word at that destroy.

What is not named, and the evidence Kubernetes writes on each:

| Object | Not named when | Evidence |
| --- | --- | --- |
| Event | always | a record of what happened, which the API server expires after `--event-ttl`, an hour by default |
| `metrics.k8s.io` | always | a view of usage the metrics server serves, not a stored object |
| Endpoints | labelled `endpoints.kubernetes.io/managed-by: endpoint-controller` | the endpoints controller's [`LabelManagedBy`](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/endpoint/endpoints_controller.go#L72-L76) on what it writes for a Service with a selector |
| EndpointSlice | labelled `endpointslice.kubernetes.io/managed-by: endpointslice-controller.k8s.io` or `endpointslicemirroring-controller.k8s.io` | [`discovery/v1` LabelManagedBy](https://github.com/kubernetes/kubernetes/blob/v1.36.4/staging/src/k8s.io/api/discovery/v1/well_known_labels.go#L27), with the [slice](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/endpointslice/endpointslice_controller.go#L78) and [mirroring](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/endpointslicemirroring/endpointslicemirroring_controller.go#L68) controllers' names |
| IPAddress | labelled `ipaddress.kubernetes.io/managed-by: ipallocator.k8s.io` | [`networking/v1` LabelManagedBy](https://github.com/kubernetes/kubernetes/blob/v1.36.4/staging/src/k8s.io/api/networking/v1/well_known_labels.go#L32), written by the API server's [allocator](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/registry/core/service/ipallocator/ipallocator.go#L45) for a Service |
| APIService | labelled `kube-aggregator.kubernetes.io/automanaged: true` or `onstart` | the aggregator's [autoregister](https://github.com/kubernetes/kubernetes/blob/v1.36.4/staging/src/k8s.io/kube-aggregator/pkg/controllers/autoregister/autoregister_controller.go#L44-L50) controller, for a group that definitions serve |
| Pod, ReplicaSet, Job, ControllerRevision, Lease | a controller owner reference | what a [controller](https://kubernetes.io/docs/concepts/overview/working-with-objects/owners-dependents/) made and makes again |
| ServiceAccount `default`, ConfigMap `kube-root-ca.crt` | by that name | what the [service account controller](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/serviceaccount/serviceaccounts_controller.go#L59) and the [root CA publisher](https://github.com/kubernetes/kubernetes/blob/v1.36.4/pkg/controller/certificates/rootcacertpublisher/publisher.go#L42) put in every namespace |

Kubernetes' own finalizers say nothing: the garbage collector's `orphan`
and `foregroundDeletion`, `kubernetes.io/pvc-protection`,
`kubernetes.io/pv-protection`, `kubernetes.io/pv-controller`, the CSI
provisioner's and attacher's, `customresourcecleanup.apiextensions.k8s.io`,
`service.kubernetes.io/load-balancer-cleanup`,
`batch.kubernetes.io/job-tracking`,
`resource.kubernetes.io/delete-protection`, the service range's and the
snapshot controller's. Each is in the
[table](../crates/spelter-kubernetes/src/contents.rs) with what its
controller does. Any other finalizer belongs to a controller someone
installed, such as a cloud's load balancer controller on an Ingress, or an
operator that drops a database when its custom resource goes. On a
declared object the program removes or replaces, the plan names it under
that removal, and refuses nothing for it. What the controller of such a
finalizer does when its object goes is outside the guarantee: it may
delete a load balancer, a database or an object anywhere, and the plan
cannot show which. On an object that goes along with another, without
being declared, it could not be looked into, and needs the word.

For example, removing a ConfigMap normally needs no word. Removing it
with a dependent claim whose volume is reclaimed does. A namespace that
takes an operator's undeclared object with an unfamiliar finalizer also
needs the word, even if the namespace holds no volumes.

A claim, a StatefulSet and a CustomResourceDefinition hold nothing of their
own beyond what is said above: what goes with them is named, and what
holds data among it refuses. A volume holds the data, whether it goes with
its claim or by itself.

The program's word is `.destroy()` on the object that is deleted or
written, a plain `Object` included, recorded in state, so a removal and a
destroy of the stage read it there; deploy it before destroying. For a
write or replacement, the current declaration decides what may go with
it. To replace the object at the same address, both its recorded policy
and its current declaration must allow deletion. A namespace's
`.destroy()` speaks for the namespace alone. What is declared in it keeps
its own removal policy. A
PersistentVolumeClaim, a PersistentVolume, a VolumeSnapshot, a
StatefulSet, a CustomResourceDefinition and any object a chart marks
`helm.sh/resource-policy: keep` are retained when they are removed from
the program or their stage is destroyed, unless the program says
`.destroy()` on them; a dedicated namespace is kept when something kept is
declared in it. An object whose manifest is an input, computed from
another resource's output, has no kind until it is deployed, and is not
retained by default: its removal is decided by what goes with it, so a
claim's volume refuses it without the word. A scope's policy only makes
this stronger: a protecting scope protects them, and a destroying scope
does not destroy them. `.retain()` keeps an object, in a dev session too.
A chart's objects take Helm's policy. Delete a retained object yourself
once its data may go. A refusal says what to write, for the deletion it
is: a replacement that takes the old object's place cannot keep it, and is
not told to, and a saved destroy is advised as a destroy.

Nothing another stack holds goes with a deletion of this one: an object
whose annotations name another stack or stage refuses the deletion that
would take it, with the word or without.

A saved plan may take less than the review showed only if the missing
objects are already gone at their own destinations. It may never take
more. The deploy checks again just before deletion, before writes to
existing objects and before creates that showed a loss or requested a
second check. This includes the writes listed above. The check covers
what can be seen then. It cannot lock out changes made later by another
writer. Two failed reads of the same kind count as the same unknown even
if the reasons differ.

A plan shares one namespace read across deletions. Discovery takes two
requests, followed by concurrent lists of the kinds in the namespace
and one read per volume bound to a claim that goes. On Kubernetes 1.36.4
in kind, planning a destroy of a dedicated namespace with one ConfigMap
took 35 requests and with twelve took 57. Unchanged plans took 2 and 13.
A deploy reads again before deletion. An `Orphan` deletion checks for
young kinds as described above.

The following counts are requests to the API server. The smaller stack
had a namespace, three Deployments with Services, ServiceAccounts and
ConfigMaps, a StatefulSet with a claim template, a Job, a Role and a
RoleBinding. The larger one added 33 ConfigMaps. Only the four workload
templates changed. Plans are medians of five runs. Deploy counts include
readiness polling and vary with the cluster. Both deploys took 1.6 seconds
in the last run. Three earlier runs of the same template changes took
187 to 236 requests on the smaller stack and 243 to 311 on the larger one.
Plan counts stayed at 26 and 59.

| Stack | Operation | 4460260 | 4a289a2 | Now |
| --- | --- | ---: | ---: | ---: |
| 17 objects | Plan | 26 | 61 | 26 |
| 17 objects | Deploy | 184 | 246 | 168 |
| 50 objects | Plan | 59 | 94 | 59 |
| 50 objects | Deploy | 229 | 276 | 212 |

A template change alone needs no additional reads to forecast loss. A
lower autoscaler bound reads the target set. Enabling deletion on scale-down
checks existing autoscalers. A write that can drop ordinals reads the
namespace and the volumes of the affected claims. A create that requests a
second check pays for one more forecast before the write.

An ID names one object. Changing the name, namespace, kind or API group
of an object that holds data under its ID is refused, a namespace
included, and so is changing an object's kind into one that holds data:
give the new object its own ID, and the old one leaves the stack under the
policy it was deployed with. A change to what can be recreated stays a
replacement: a Job whose name follows its template, a renamed ConfigMap or
a Deployment that becomes a Job.

What a deploy or destroy kept stays in the cluster with this stack and
stage, and the generation that wrote it, written on it. Declaring it again
is refused with that reason until the deploy says `--adopt`, which takes
it back as it is, a namespace included, in one write that gives it to the
new generation: if the cluster refuses that write, the object stays as it
was. Spelter believes it wrote an object only where the API server's
record of who set each field says Spelter's field manager for that
generation set the annotations. Annotations copied onto another object by
hand are set under the tool that copied them, and that object is foreign.
Annotations that name another stack or stage are enough to refuse an
object, whoever set them. An adoption runs while planning the same
server-side apply that the deploy will run, so a field another manager
holds, or an admission policy, refuses it before anything is written.

An object that another resource of the stack and stage still holds is
refused, naming that resource. To move it to a new ID, say so with
`renamed_from`, which `ns.apply` takes too:
`ns.apply("files", claim)?.renamed_from("data")`. An object that another
stack wrote is refused while planning, with `--adopt` or without, and so is
a namespace that this stack did not write, a generated Secret it did not
make and a chart's cluster object it did not write. An object that nobody
wrote is refused without `--adopt` as before.

## Reconciliation

The provider uses [server-side dry runs](https://kubernetes.io/docs/reference/using-api/api-concepts/#dry-run)
when the namespace and API exist. Objects depending on a new namespace
or CRD can only be fully validated once it exists. The provider repeats
the dry run immediately before a write, including for those deferred
objects. It checks the returned object and checks again at readiness.
Creation is atomic.
Updates use [server-side apply](https://kubernetes.io/docs/reference/using-api/server-side-apply/)
with an ownership check and no forced field takeover. A changed UID blocks
writes and deletion even if the ownership annotation was copied.

On a deletion conflict, Spelter checks the UID, owner, and object again.
It retries only if the change is limited to status and revision metadata.

Kubernetes sets some fields only at creation. Spelter plans a replacement
for a change to one only where recreating loses nothing: a ClusterIP
Service's cluster IP, a Deployment's selector, a finished Job's template,
an immutable ConfigMap's contents and a binding's `roleRef`. Any other such
change fails the plan with the fields and what to do, and so does every
change of this kind to a PersistentVolumeClaim, PersistentVolume,
StatefulSet, Namespace, CRD or custom resource. A rolling Deployment whose
selector changes keeps serving from its old pods until the new ones are
ready. Under `recreate()` the old pods stop first.

Errors name the object, field and kind of problem. They never repeat the
API server's or an admission webhook's message, which can contain the
submitted values. A ValidatingAdmissionPolicy's denial is said to its
first line, since it is the reason the cluster's administrator wrote.

Typed Deployments use `minReadySeconds: 3`. Kubernetes records readiness
with whole-second timestamps. The extra second leaves room for a full
two-second probe interval.
Failure to make progress for 120 seconds fails the rollout by default.
`progress_deadline_seconds` adjusts the controller deadline and must exceed three seconds.
`Kubernetes::timeout` bounds the provider wait, three minutes by default.
After an error, inspect the pod events and logs, correct the declaration
and deploy again. Confirmed work remains recorded.
A deploy returns once the new pods have stayed ready for `minReadySeconds`,
so a worker that connects and exits 30 seconds later still passes.

### Provider permissions

Besides the objects a stack declares, the provider reads the cluster's
nodes (`list nodes`, cluster-wide) to build Rust images for their
architecture, and the metadata of each Secret a long-running workload
reads (`get secrets`) to roll it when the Secret changes. For Deployments
it lists ReplicaSets and pods and reads `pods/log` to report a container
that cannot start, and deletes ReplicaSets and patches `deployments/scale`
to hand over a Deployment whose selector changes. To say what goes with an
object it deletes, it lists the kinds that can be in a namespace it
deletes, a definition's custom resources and the claims in the namespace
of what it deletes, and reads the owners of those claims and their
volumes. It also lists a ServiceAccount's token Secrets by their type, the
pods in the namespace of a claim it deletes, reads the claim a volume is
bound to, a snapshot's content and an owner outside a namespace by its
name, and sets the `orphan` finalizer on a definition it deletes. What it
may not read is named in the plan instead. Checking claim loss also
requires reading the target StatefulSet and listing autoscalers in its
namespace. To see the outcome of a Job even if it expires immediately,
the deploy watches that Job from the version returned by the write.

### Workload logs

Use `cargo spelter logs --stage NAME -r redirect --since 10m`
to read a deployed Links service. Add `--tail` to follow its current pods.
The reader follows controller UIDs through ReplicaSets and Jobs. It selects
the declared containers and checks each pod UID before opening the stream.
The Kubernetes log endpoint takes the pod name and has no UID precondition.
Restart the tail to include pods created after the command started.
The caller needs access to list and read the relevant workloads and pods
and to read `pods/log`.

### Observed fields

The provider observes declared fields and readiness. It ignores unrelated
controller fields and normalizes common API defaults. It also checks
RBAC rules and recipients, Service selectors and ports, Ingress routes,
NetworkPolicy rules, service accounts, pod security settings, container
images, entry points, arguments, environment, volumes, ports,
[init order](https://kubernetes.io/docs/concepts/workloads/pods/init-containers/),
[lifecycle hooks](https://kubernetes.io/docs/concepts/containers/container-lifecycle-hooks/)
and [probes](https://kubernetes.io/docs/concepts/workloads/pods/probes/). If another
manager adds a credential reference, drift flags it and a dry run that
keeps it blocks deployment. A [mutating admission policy](https://kubernetes.io/docs/reference/access-authn-authz/mutating-admission-policy/)
that substitutes an image or adds a command also blocks review. The error names the first
different field, for example `containers.web.image`.

The `config_map` helper rejects duplicate keys during declaration. Spelter
also checks the [Kubernetes key rules](https://github.com/kubernetes/kubernetes/blob/v1.36.4/staging/src/k8s.io/apimachinery/pkg/util/validation/validation.go#L369-L384)
for ConfigMaps and typed Secret or ConfigMap references, even when the
object belongs to another stack.

Spelter checks the entire contents of a managed ConfigMap, including
`data`, `binaryData` and `immutable`. An extra key or a changed value
can change what runs in a pod, even if the caller only edited a label.
Keep externally managed keys in a separate ConfigMap.

Admission and persistence are separate calls. A policy that behaves
differently on a real write can still change the stored object. A mismatch
in a checked field then fails the deployment without confirming the
resource. Inspect the object before retrying. These checks do not replace
admission enforcement on the cluster.

A raw Pod deploys with its service account's token mounted: the volume
and read-only mounts that Kubernetes' own ServiceAccount admission plugin
adds, exactly as it writes them, are not a change after admission. Any
other volume, mount or container an admission policy adds to a raw Pod
is. An empty list or map the program declares is the same as none, as the
API server stores it.

What the admission check cannot tell: Spelter takes the defaults it knows
(a volume's mode, a port's protocol, a probe's timings, service links) as
authoritative, and learns the others from the API server's dry run, which
goes through the same admission. A policy that changes a field the server
defaults, that the program does not declare and whose default Spelter
does not know, such as an ephemeral volume claim template's volume mode,
passes as that default.

The access report describes the request sent to Kubernetes. Admission
changes to child Pods, external role bindings,
network policy outside the stack and application-level database permissions
require separate checks. Run [`scripts/check kubernetes`](testing.md) for
the disposable integration suite.
