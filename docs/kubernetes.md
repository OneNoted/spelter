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

What a plan shows is exactly what the deploy deletes: every object that
goes is named once, under the deletion or the write that takes it most
directly, and nothing else goes. That sentence covers three kinds of act,
and holds for the first two:

- **What Spelter deletes, and what Kubernetes deletes with it by
  ownership and containment.** Named exactly; nothing else goes.
- **What a declared object's own controller deletes because of what the
  program writes to that object**, by an update, a create, an adoption or
  a deploy that resumes an interrupted one. The plan foresees it from what
  the API server's dry run of the write would leave, not from the
  program's manifest, so a field the program leaves to someone else, such
  as replicas an autoscaler sets, stays as it is. The same tiers decide
  it, and the write asks again just before it is made. The cases Spelter
  foresees: a StatefulSet whose claims retention policy deletes on a
  scale-down, or a move of its ordinals; the history a StatefulSet, a
  DaemonSet, a Deployment or a CronJob keeps of its revisions, ReplicaSets
  or finished Jobs, which a lower limit, or one more revision at the
  limit, cuts; a finished Job given a time to live, which deletes the Job
  itself; and a released volume whose reclaim policy becomes Delete or
  Recycle, which deletes the volume itself. An object the write has its
  own controller delete is one the plan keeps, and is refused.
- **What another controller does later because of an object the program
  wrote** is outside the guarantee: an autoscaler that scales a
  Deployment, an operator that acts on a custom resource, a finalizer's
  effect outside the cluster. One exception, because data is at stake and
  the plan can read it: an autoscaler the program declares or changes,
  whose target is a StatefulSet that deletes claims on a scale-down and
  whose most is below that StatefulSet's replicas, scales it down whatever
  the metrics say. The plan names the claims and their data under the
  autoscaler, and needs the word on it.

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
Until then it neither orphans an object of a new kind nor keeps it: it
deletes it later for a dangling owner. So before every `Orphan` deletion,
while a definition was established less than 65 seconds ago and one of its
objects names what goes as owner, or cannot be listed, Spelter waits, and
the deploy says so: `waiting: deleting core/Namespace/-/shop with Orphan
waits 41s more: ...`. A definition that young waits too before it is
deleted, when it has custom resources: they go with it, and what they own
goes with them only once the garbage collector watches their kind, which
it never does once the kind is gone. A deployer that may not list
definitions cannot tell, and does not wait.

A write can delete too, and its plan says so under the write as a
deletion's does, decided by the four tiers with the program's current
word. A StatefulSet whose claims retention policy says `whenScaled:
Delete` deletes the claims of each ordinal a scale-down, or a move of its
ordinals, gives up, with their volumes: `~ db ... this also deletes
core/PersistentVolume/-/pvc-3f…, not declared by this stack, and the data
in it`. A claim that something the plan keeps also owns stays, as the
garbage collector has it.

Then, for each object found, the plan decides in four tiers:

| Tier | Case | What the plan does |
| --- | --- | --- |
| 1 | The plan keeps it: declares it, retains or forgets it, or a partial deploy leaves it alone. A claim the program keeps in a namespace it deletes; a custom resource kept by a definition it deletes; a claim kept by a StatefulSet whose policy deletes its claims; a volume kept by a claim that goes; a Job a time to live given by the update deletes | Refused, naming both, whatever the program said. Nothing goes |
| — | Another stack holds it: its annotations name another stack or stage, such as another stack's claim in this stack's namespace | Refused, whatever the program said: `... and that object is held by stack orders, stage prod` |
| 2 | It holds data: a volume whose reclaim policy deletes or scrubs it, by itself or with its claim; a VolumeSnapshotContent whose deletion policy deletes it. No deletion or write in the plan that takes it carries the program's word | Refused, naming each with what it loses: `core/PersistentVolume/-/pvc-3f… (the data in it)` |
| 2 | The same, and a deletion or write that takes it carries the word | Named: `this also deletes core/PersistentVolume/-/pvc-3f…, not declared by this stack, and the data in it` |
| 3 | Something could not be looked into: a kind the deployer may not list, or an API group whose service is not available, so that its discovery is stale, in a namespace the plan deletes; or what the controller of a finalizer that no part of Kubernetes sets does when an object the plan does not declare goes with one it deletes. The deletion does not carry the word, nor goes with one that does | Refused, saying what and why: `what could not be looked into: the Widget objects (widgets.example.org) in namespace shop (this identity may not list them)`, `what could not be looked into: what the controller of finalizer example.org/drop does when example.org/Database/shop/orders goes (...)` |
| 3 | The same, with the word | Named: `this also deletes what could not be looked into: ...` |
| — | A declared object the program removes or replaces carries a finalizer that no part of Kubernetes sets | Named, not refused: `its controller acts when it goes: finalizer ingress.k8s.aws/resources; what that does is not shown` |
| — | Something in the namespace of an object other than a namespace or a definition could not be looked into | Not refused: Spelter deletes the object and what goes with it one by one, each with `Orphan`, so that nothing it could not see follows, and the plan says so: `only what is named goes with it, and what could not be looked into stays: the Widget objects (widgets.example.org) in namespace shop (this identity may not list them)` |
| 4 | Anything else the stack does not hold: a Secret, a StatefulSet or a custom resource made by hand, a claim whose volume stays, a mesh's certificate, a NetworkPolicy, a ResourceQuota, a LimitRange, a RoleBinding, a Lease an application made, an EndpointSlice or Endpoints made by hand | Named, not refused: `this also deletes core/Secret/shop/token, not declared by this stack`. Approving the plan is the consent. Beyond five of one kind, the text counts the rest; the plan in JSON names each, and data is never counted |
| — | What a controller made for a workload or a Service by itself, told by the evidence on the object, and what Kubernetes puts in every namespace (the table below) | Not named. An ephemeral volume is scratch by definition, and a rollout deletes it without asking too |
| — | What the stack declares and the same plan deletes | Its own change, not named again |
| — | What is being deleted already, such as a ReplicaSet a replaced Deployment left, or a pod that is stopping | Not named, and not waited for: it goes whatever the plan does |
| — | A deletion waits for an object the plan does not delete: a volume a claim is bound to, a claim a pod uses, which Kubernetes keeps until that goes | Refused while planning, naming what it would wait for |
| — | A plan turns retention off, or says `.destroy()`, on what exists | Refuses nothing, and says what a later destroy of the stage will do, decided as that destroy would decide it: `removing it then also deletes ...`, or `removing it then is refused ...` in the destroy's own words, protection included. What this plan deletes itself is gone by then, the word another resource will carry at that destroy counts, and an object is said under the resource whose deletion takes it most directly |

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
| PersistentVolumeClaim | its controller is a pod, and its name the pod's and the volume's | a [generic ephemeral volume](https://kubernetes.io/docs/concepts/storage/ephemeral-volumes/#persistentvolumeclaim-naming), with its volume |
| ResourceClaim | its controller is a pod, and it has `resource.kubernetes.io/pod-claim-name` | a device claim made for its pod |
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

So a program needs the word where data or something unseen would go: a
namespace or a definition that takes a claim whose volume goes with it, a
snapshot's content, or an object an operator finalizes; a StatefulSet
whose scale-down or removal deletes its claims' volumes; an autoscaler
that bounds such a StatefulSet below its replicas; a claim, however it is
declared, whose volume its removal deletes; and a namespace in which the
deployer may not list some kind. Removing a Deployment, a Service, a
ConfigMap, a Secret, a ServiceAccount with its tokens, an Ingress, with an
operator's finalizer or without, a custom resource an operator finalizes,
or a HorizontalPodAutoscaler needs none, and neither does destroying a
namespace of such objects.

A claim, a StatefulSet and a CustomResourceDefinition hold nothing of their
own beyond what is said above: what goes with them is named, and what
holds data among it refuses. A volume holds the data, whether it goes with
its claim or by itself.

The program's word is `.destroy()` on the object that is deleted or
written, a plain `Object` included, recorded in state, so a removal and a
destroy of the stage read it there; deploy it before destroying. For a
replacement and a write the program still declares the object, and what
it says now counts. A namespace's `.destroy()` speaks for the namespace
alone: what is declared in it keeps its own removal policy. A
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

A saved plan applies only if its deletions and writes take what the
review showed, or less, and less means gone already: an object the review
named that applying it would no longer take must be gone, and nothing more
may go. A deploy asks again just before it deletes or writes, and refuses
both what the plan did not show and what it showed going that now stays.
What could not be looked into is compared by what it is, not by the
reason a read gave.

Outside the guarantee, beyond what other controllers do later:

- What names a pod as owner is outside the guarantee, other than its
  ephemeral volume: a rollout or a scale-down of a Deployment, a DaemonSet
  or a StatefulSet replaces pods, and so do evictions and node failures,
  whenever the cluster decides. A plan does not read what pods own. Never
  make a pod the only owner of anything that holds data.
- What another controller does on its own is outside the guarantee, such
  as the helper pods a volume provisioner makes and deletes, and a
  CronJob whose `concurrencyPolicy: Replace` deletes a running Job when the
  next run starts.

Reading a namespace takes two discovery calls, the namespace's claims and
one list for each other kind that can be in it, made at once, and one call
for each volume a claim that goes is bound to: 29 calls on a kind cluster
of Kubernetes 1.36.4. Every deletion in one namespace that a plan asks
about shares one read: destroying a stage of one ConfigMap in a dedicated
namespace made 33 requests and took 14 to 21 ms to plan, and a stage of
twelve made 55 and took 25 to 31 ms, two more requests for each further
deletion (the median of five; an unchanged plan of the same stage took
4 to 9 ms). The check just before a deletion reads the namespace again,
and so does the deletion of a namespaced object, to see whether anything
in its namespace could not be looked into and it must go alone. An
`Orphan` deletion lists the definitions, and the objects of each one
younger than 65 seconds.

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
may not read is named in the plan instead.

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
