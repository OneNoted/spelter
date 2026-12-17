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
is one ordinary Rust binary. The default `deploy` feature selects the stack
entry point. The image build turns it off and uses the runtime dispatcher.

To check the whole build without a cluster, run
`cargo spelter document --closed --stage preview` in the new project.
Look for the image reference ending in `@sha256:…`. A manual
`cargo build --target x86_64-unknown-linux-musl` keeps the deployment
client enabled and can require a C cross-compiler. Spelter selects the
runtime features and linker for you.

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

The [Links manifest](../examples/links/Cargo.toml) keeps the deployment
feature out of the application image. The binary named `spelter` imports
the application's stack. `cargo spelter` enables the binary's
`required-features = ["deploy"]`. The workload binary only needs the binding
and runtime parts of `spelter-kubernetes`, enabled by default in Links.

```rust
use spelter::{Outputs, Result, Scope, outputs};
use spelter_kubernetes::{Deployment, Namespace};

async fn stack(cx: Scope) -> Result<Outputs> {
    let ns = Namespace::existing(&cx, "shared");
    let web = ns.deploy(
        Deployment::new("web", "registry.example.org/team/web:1")
            .port(8080)
            .readiness("/ready")
            .replicas(2)
            .cpu_millis(250)
            .memory_mib(128),
    )?;
    Ok(outputs! { service: web.name(), port: web.port() })
}
```

The illustrative tag works for a regular plan. Use an actual
`repository@sha256:…` digest for a [saved approval](approvals.md).
`Namespace::existing` borrows an existing namespace. `Namespace::stage`
derives a dedicated name from the stack and stage. `Namespace::dedicated`
takes a name directly. **Deleting a dedicated namespace also deletes
objects added by others.** Never use it for a shared namespace.

A typed workload gets its own ServiceAccount. The pod runs as non-root
with a read-only root filesystem, a default seccomp profile, no added
capabilities and no API token. `read_config_map("settings")` opts into API
access and generates a Role and RoleBinding limited to named ConfigMaps.
Prefer a mounted `config_key!` field for simple configuration. It needs no
API token. `.port(8080)` declares a ClusterIP Service and a TCP check.
`.readiness("/ready")` switches the check to HTTP. `ns.ingress(...)` adds
an explicit route through an existing ingress controller.

### Application clients

- A Rust server implements [`Server`](../crates/spelter-kubernetes/src/process.rs)
  and supplies `SERVICE`, `PORT` and an optional HTTP `READINESS` path.
  Deploy it with `ns.deploy(image.deployment::<Api>())?`. Put a
  `Service<Api>` field on each caller. Spelter connects it to the private
  address and keeps the server's own bindings on the server. Declarations
  may come in any order. See the [Links gateway](../examples/links/src/gateway.rs).
- For a third-party image, `service!(pub Api, "api", 8080)` declares a client type. Deploy the
  Service in the same namespace. Use
  `Deployment::service::<Api>(image)` to share the name and port, or
  `ns.existing_service("api", 8080)?` to borrow it.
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
- Derive `Bindings` on the workload. To turn several fields into one
  ready client, implement `Connector` and use `Connected<T>`. See the
  [database roles](../examples/links/src/database.rs) and
  [Redis identities](../examples/links/src/storage.rs).
- Third-party images can receive `.secret::<Token>("API_TOKEN")` or use
  `.secret_key("API_TOKEN", "api-token", "token")`. Treat `.env`, command
  text, ConfigMaps, Helm values and arbitrary manifests as public.

Kubernetes makes a mounted value available to its receiving container.
Spelter cannot prevent that container, another privileged process or an
administrator from reading or disclosing it. The API permission to get
Secret metadata is also powerful. Scope provider credentials accordingly.

### One Rust image, multiple processes

`RustImage::new("links").linker("rust-lld").build(&cx)?` declares one
lazy build. Inspecting the graph does not compile the Linux binary.
Planning finds the binary's Cargo package, builds only that package with
its runtime features and records the executable digest. If several
packages declare the same binary name, select one with `.package("name")`.

The provider constructs a deterministic single-binary OCI image. Kind
needs no Dockerfile, shell build script or registry. Links uses the
linker bundled with Rust. Omit `.linker(...)` to use Cargo's configured
linker. Use `.no_default_features()` and `.feature("name")` to customize
features and `.release()` for an optimized build. Architecture selection
supports amd64 and arm64 with the corresponding Rust target and linker.
The automated checks exercise amd64.

The image contains the binary, Mozilla's root certificates at
`/etc/ssl/certs/ca-certificates.crt` as pinned by `Cargo.lock`, an
`/etc/passwd` for UID 65532 and nothing else: no OS packages or shell.
Add a private CA with `.ca_certificates("ca.pem")`. Every workload mounts
an empty `/tmp`, and the root filesystem stays read-only. A dependency
that compiles C, such as ring, needs a C compiler for the musl target.
Select one with `.c_compiler(...)`.
The provider verifies the executable before packing it. Because releases
and stages can share the same bytes, image deliveries default to retention.
Replacing an image keeps the old digest. Stage teardown lists the delivery
as `forget` and issues no image delete. The node or registry controls
garbage collection. A scope with `RemovalPolicy::Protect` still blocks
replacement and teardown.

A `Server` is also a [`Process`](../crates/spelter-kubernetes/src/process.rs).
Implement `Process` directly for jobs and background workers. Use
`Process::configure` for defaults such as a single-writer rollout.
`image.deployment::<Api>()`, `image.job::<Migration>()` and
`image.cron_job::<Cleanup>("0 3 * * *")` select the same typed entry points
as the runtime dispatcher. Use `.after(&migration)` when startup must wait
for a Job to complete. A changed Job template gets a new physical name.
Write migrations so retries are safe.

An edit that changes the Links executable changes one image digest. Every
consumer then gets the new image, including a new migration Job. To
release processes independently, declare different Cargo binaries and
call `RustImage::new` for each. Two declarations of a single image ID
must agree on the build, including features and architecture.

For long-running HTTP services, pass `spelter_kubernetes::shutdown()` to
Axum's `with_graceful_shutdown`. This lets a container running as PID 1
drain requests on SIGTERM during rollout or deletion. The
[starter](../crates/cargo-spelter/templates/kubernetes.rs) shows the whole
service in one file.

Register each entry once in the [workload binary](../examples/links/src/main.rs).

```rust
use links::{Analytics, Cleanup, Gateway, Management, Migration, Redirect};

#[tokio::main]
async fn main() -> spelter::Result<()> {
    spelter_kubernetes::dispatch!(Gateway, Management, Redirect, Analytics, Migration, Cleanup)
        .await
}
```

The dispatcher puts its table in the ELF executable. The planner checks
the actual compiled image without running application code. A missing
process, a duplicate, a different port or a binding mismatch stops the
plan. `.args(...)` appends arguments after the process
name. A typed process supplies its own command and bindings.

The table covers derived fields, tuples, nested clients and the service
names, ports and key references of built-in Kubernetes bindings. Changing
a type alias from the Redis publisher to the consumer changes the
contract even though the field's spelling stays the same. Custom clients
can supply `Bindings::CONTRACT` for settings that affect their wiring.
The table cannot establish the behaviour of application code. Raw
commands and third-party images do not have this check.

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
`allow_cluster_objects()`. **Removing a CRD can delete every instance in
every namespace.** Use this only when the stack owns that entire lifecycle.
The [cluster tests](../crates/spelter-kubernetes/tests/cluster.rs) install
a CRD and an instance in one pass. Arbitrary custom resources do not
automatically have a readiness or permissions model.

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
submitted values.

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
to hand over a Deployment whose selector changes.

### Workload logs

Use `cargo spelter logs --stage NAME -r redirect/Workload --since 10m`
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

For raw Pods, set `automountServiceAccountToken: false` to avoid an
automatically injected API volume unless you intentionally declare it.

The access report describes the request sent to Kubernetes. Admission
changes to child Pods, external role bindings,
network policy outside the stack and application-level database permissions
require separate checks. Run [`scripts/check kubernetes`](testing.md) for
the disposable integration suite.
