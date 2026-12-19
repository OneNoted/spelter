# The foundation

Why spelter's core is shaped the way it is, what was measured, and what is
left. First written 2026-12-11 as a review and a proposal. The same day the
proposal was checked against what Alchemy's author says Alchemy is for, cut
down, and then built. The [original milestones](#order-of-work) record that work.
The [Alchemy parity checklist](parity.md) sets the current priorities.

## The short version

A Rust program declares the stack alongside its handlers. A binding ties
together a request for access, the information sent to the application and
the client that uses it. The [Links redirect service](../examples/links/src/redirect.rs)
uses the same fields during declaration and when serving requests.

A provider is a library selected by resource type and configuration. It
owns naming, intent, observation, grants and service interactions. The
engine owns ordering, conflict detection, state, recovery and approval.
The [public SDK](providers.md) suffices for both a generated provider in a
separate crate and the entire [Kubernetes provider](kubernetes.md).

### Where a deployment gets its authority

1. **Declare.** Native Rust is convenient for handlers, SDKs and existing
   application types. It can read the clock, environment and filesystem.
   Use [the declaration graph](approvals.md#follow-a-dependency) for
   exploration. The system makes no purity claim about native code.
2. **Close.** Materialize build results and reject remaining process-bound
   references for a saved plan. A closed document contains only data. It
   can be consumed without evaluating the declaration again. A reproducible
   declaration and a pinned result are different properties.
3. **Review.** Observe physical targets and persist a digest of the review,
   including the deployment executable and the state it used. Provider
   statements and binding grants form a separate, queryable access report.
   Keep the approved digest and policy outside the incoming artifact.
4. **Apply.** Replan against the same targets under the stage lock. Enforce
   the approved set before the first write and at dispatch. Persist each
   checkpoint through the existing state store. A retry may finish a subset
   of the original work. The [Lean checker](../crates/spelter-engine/proof)
   can verify the exact comparison and the resulting receipt.
5. **Restrict authority independently.** A native provider is trusted code.
   A separate [ConfigMap host](../crates/spelter-kubernetes/examples/settings_host.rs)
   takes data, enforces one workload-specific shape and uses a restricted
   service account. The [Worker publisher](cloudflare.md) has its own
   release format and proof. Both limit who can use credentials. Neither
   gives arbitrary native providers that guarantee.

The [review walkthrough](approvals.md) covers the trust assumptions.
The rest of this document records the original design, experiments and
trade-offs. Measurements below describe the versions tested at the time.

## What must not be lost

The measure for every design choice here. The words are Sam Goodwin's, from
[Syntax, 2 December 2026](https://youtu.be/vIJdaBr7K4s), and Alchemy's own
docs at 2.0.0-beta.88.

| # | Property | In Alchemy's words | spelter today |
| --- | --- | --- | --- |
| 1 | The code is the system | "You're not thinking about I'm writing code and then I'm deploying it to a system ... The code represents the whole thing." (06:05) | Yes. One Rust program |
| 2 | One line is the permission, the configuration and the client | "The binding is all three." (docs, Bindings) | Yes. One field of a struct |
| 3 | Least privilege falls out of the shape | "We guarantee you least privilege policies by combining the runtime code and the infrastructure code." (05:04) | Yes, and the compiler flags a grant no code uses |
| 4 | If it compiles, the infrastructure is sound | "There's no such thing as a missing IAM policy, a missing environment variable." (05:04) | Grants, wiring, handlers and secrets are typed. The last deletion of a resource type can require an explicit provider |
| 5 | A service carries its own infrastructure, and can be swapped | "Providing the Layer is what brings the infrastructure in." (docs, Layers) | Yes. A trait and a type |
| 6 | Clients exist only at run time | Runtime code requires `RuntimeContext` (docs, Phases) | Planning records grants. The handler gets clients at startup. A separate client can connect to a completed deployment with the caller's credentials |
| 7 | Take the code and deploy it yourself | "The only thing that should exist would be the code." (50:35) | Yes. Clone and run |
| 8 | The same program on your machine, in a preview, in production | "There's no difference between your local version and your deployed version." (07:06) | Notes passed the same HTTP checks locally and, on 13 December 2026, on AWS: binary readback, a refused write and a rotated token. That run was before aliases and log group resources; the deploy as it is now has met only the emulator. Two Workers run in local Wrangler. Sharing runs on a live Worker. Hosted previews remain open |
| 9 | The function does not carry the deployer | "The provisioning lives behind the guard, never on the runtime path." (docs, Phases) | Yes. The function is built without it, and the build checks |
| 10 | Anything with an API | "We're targeting anything with an API." (08:06) | S3, Lambda, SQS, event source mappings, Workers, assets and custom domains. See the [provider inventory](provider-inventory.md) |

Rows 2 to 6 and 9 are held by tests, named under
[Evidence](#the-properties-pinned). Rows 1 and 7 hold because the engine is
a library the program links. Row 8 is covered by the [local examples](../README.md#try-it)
and the [disposable AWS stage](../scripts/verify-aws).

Alchemy also has layers above infrastructure: a domain model, AI processes,
one program on several clouds. Those are out of scope for the foundation.
Nothing here is meant to block them.

## What the first draft got wrong

The first draft of the proposal moved the engine into a separate `spelter`
command and turned capabilities into data the engine resolves.

**It moved the engine out of the program.** Three costs. There would be
something outside the code to install and keep in step with it, which
weakens rows 1 and 7. A missing provider stopped being a compile error and
became a check before deploying, which weakens row 4. And closures had to
cross a process boundary, which the independent review called the riskiest
part of the design.

**It turned capabilities into data the engine resolves.** The two halves of
a binding would live in two places: the grant in a provider next to the
engine, the client in each language's SDK. A library could no longer ship a
service with its own capability as plain code. That weakens rows 2 and 5.
It is the shape Pulumi has: an engine, provider plugins and a host per
language. Alchemy's bindings and Layers work because the program holds both
halves.

**Neither was needed for other languages.** Go and TypeScript need a shared
format, a shared engine and shared providers. They do not need the engine
to sit outside a Rust program. And the deploy half of a capability is
small: Alchemy's own `S3.GetObject` is one call that names a tag, an
operation and two IAM actions. Writing that once per language, or
generating it, costs little.

## What was wrong, and what became of it

The first version had these problems. Each line says what was done.

| # | Problem | Now |
| --- | --- | --- |
| 1 | One struct played four roles: props schema, declaration, carrier of code, and what the provider received. Providers saw `Input<T>` for values that were always resolved, and reading one that was not panicked | Fixed. You write the props as the provider reads them. The macro makes the declaration (`Bucket`) and the resolved props (`BucketProps`) from that. Nothing panics on a read |
| 2 | Two ways to declare a resource, with custom syntax for one | One trait, `Declare`. A resource declares itself; a type of yours can declare one, and then other types can name it. `declare!` is three lines of sugar for that impl |
| 3 | Five concepts answered "is the provider there": `Scope<P>`, `Has`, `ProviderSet`, `provider_set!`, `providers!` | Gone. A stack builds a provider with `Default` when one of its resources is first declared. `Stack::provide` overrides it. One list per provider, `manages!`, says which types it manages, and a type left off the list does not compile |
| 4 | A binding derived the same environment variable name twice | Gone. Wiring travels under the path of the field that holds the capability. Its type is the same on both sides, by the trait's signature |
| 5 | A function host was 80 lines of plumbing, and core exported seven pieces to make it possible | Two methods on `Resource`: `given`, which is one line, and `run`. Core exports two helpers for them |
| 6 | The function carried the deployer | Fixed and measured, below |
| 7 | The internals were JSON with magic keys, found by a thread-local | Replaced by the document format. No thread-local, no magic keys |
| 8 | The plan was a preview, not a promise. Lifecycle was flags in one long function. Errors were strings. No lock, no limit | Rebuilt. See [The engine](#the-engine) |
| 9 | Deleting needed what a crash loses | Fixed. A provider must be able to find a resource from its identity and props. Delete is handed the attributes only as a hint that may be missing |
| 10 | No local loop | [Local development](parity.md#2-prove-a-whole-aws-application) includes HTTP requests, queue delivery and restarts |
| 11 | One commit, no checkpoints, no CI | Checkpoints on the `foundation` branch and a [CI workflow](../.github/workflows/check.yml) for the local suites |

## Evidence

### The properties, pinned

| Row | Test | What it shows |
| --- | --- | --- |
| 2, 6 | `spelter/tests/functions.rs`, `notes/tests/emulator.rs` | A field declares the resource, grants it, wires the function and becomes a client inside it |
| 3 | `spelter-aws/tests/ui/operation_not_granted.rs` | Calling an operation that was not granted does not compile |
| 3 | `spelter-aws/tests/ui/grant_never_used.rs` | Rust's unused-field lint names a grant no code uses. With the lint denied, the build fails |
| 4 | [Core](../crates/spelter/tests/ui) and [AWS](../crates/spelter-aws/tests/ui) compile-fail tests | Reject missing handlers, invalid bindings, mismatched RPC signatures, unsafe uses of secrets and resources missing from the provider's list |
| 5 | `a_service_carries_its_resources_and_swapping_it_swaps_them` | One type changes. The old resource and grant go, the new ones come, the handler is untouched, and the plan says so in words |
| 5 | `spelter-aws/tests/services.rs` | The same shape compiles with real Lambda and S3 types and a plain `async fn` in the trait, and the handler runs against a store held in memory |
| 9 | `a_binary_that_can_deploy_is_told_from_one_that_cannot`, and the build itself | The build of a function refuses a binary with the deployer in it |

The unused-grant lint only sees private fields. The service substitution
test compares two plans. The live Jobs deployment of 13 December 2026,
before aliases, exercised the version that calls a publisher through
Lambda.

### The engine, killed at every point

`crates/spelter-engine/tests/simulation.rs` generates random documents and
random edits. For each edit it kills the deploy after every durable effect
in turn, then deploys again, and separately puts the old document back and
deploys that. The default run covers 9,889 crash points across the cases below.

| Provider | Seeds | Edits | Crash points | Result |
| --- | --- | --- | --- | --- |
| Names its objects from the engine's identity and foresees everything | 60 | 360 | 1,580 | Converges. Every plan exact: no "may update", nothing asked |
| Foresees nothing | 60 | 360 | 1,580 | Converges. 17 plan entries said "may update", and the deploy stayed within each |
| Objects named by the cloud, found by a tag | 60 | 360 | 1,580 | Converges. Deleted without ever reading the attributes it is handed |
| User-selected region determines the name, so a rollback can reuse an earlier address | 60 | 360 | 1,580 | Converges. The live instance and name match state |
| Wrong forecast: says an update changes nothing | 60 | 360 | 1,580 | Converges. Caught 4 times: the deploy stopped before doing more than its plan showed |
| Stalls every third call and loses every fifth answer, all three naming schemes | 30 each | 180 each | 663 each | Converges |

What is checked after every recovery: the next deploy succeeds; the cloud
holds exactly what the document declares; state records exactly that with
nothing half-finished; planning again finds nothing to do; and nothing was
ever deleted while something the stack still held pointed at it. Without a
crash, the deploy did to each resource what the plan said.

The mixed walks use 24 seeds each. They also cover policy changes,
renames, cycles, partial selection, saved plans and taking back objects the
stack kept. The original regional seeds still run separately because
drawing a rename changes all the edits that follow it.

| Names | Edits | Crash points | Releases | Returns | Retry refusals | Rollback refusals |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Engine | 192 | 1,271 | 0 | 0 | — | — |
| Regional, original moves | 192 | 1,128 | 37 | 14 | 28 | 37 |
| Regional, including renames and removal | 360 | 1,927 | 96 | 61 | 122 | 59 |

The last walk moves back 37 times and reintroduces a removed resource
24 times. Of the 37 moves back, 24 follow a rename and use a partial
selection. Releases count objects actually left behind on the clean path,
including a retained move back that leaves another object behind.

Every regional return is refused without adoption before the first write.
At every crash point both retry and rollback also run with adoption off.
Each must give the specific refusal without writing anything, or converge
without touching any released object. The pretend cloud reports the tag
on the object. Only the engine decides ownership. An independent record
of retained drops and forgets distinguishes released objects from lost
ones when checking deletion order.

The [lifecycle proof](../crates/spelter-core/proof) replays all 19,907
deploys from these walks, including refusals and crashes before a write.
Its event rules distinguish a reservation at an occupied address from the
provider call that takes the object back.

The check can fail. Three deliberate breakages of the engine were each
caught: an update not recorded before it is applied (179 to 408 findings
per provider), a deploy that follows its plan even when the inputs are not
the ones it was made for (32 findings, only under the wrong forecast), and
deletes in the wrong order (152 to 263 findings). The
[proof notes](../crates/spelter-core/proof#deliberate-breakages) give the
results for ownership, release and removal policy faults.

The first version had two known defects, kept as ignored tests. Both are
gone and no test is ignored. The plan disagreed with the deploy in 9 cases;
now a plan is exact where the provider foresees and says "may update" where
it cannot. And a provider that could not look a resource up leaked it in
222 cases. Providers now have to find resources by identity and props.
An unconfirmed attempt is checked again before cleanup, so a later object
owned by someone else is left alone.

What the simulation does not cover: two deploys at the same time (the lock
has its own test), a cloud that takes time to show a write, secrets, and
what a function is given.

### One document, three languages

`.audit/prototype` holds the notes app written three times against
hand-made sketches of an SDK. It is throwaway and predates the engine.
`check.py` passes 13 checks: Rust, Go and TypeScript emit the same document,
answer a call for a closure, run their handler from wiring alone, and
reject an ungranted operation at compile time.

It shows that one document can be produced from idiomatic code in all three
languages. Running another SDK against the engine remains an open question.

## The model

### Nouns

The same in every language and in the command line.

| Noun | What it is |
| --- | --- |
| Stack, stage | A program's resources, and one isolated copy of them |
| Resource | A typed thing with props you set and attributes you get back |
| Output | A value that exists once a resource does |
| Function | A resource that runs your code |
| Capability | One operation on one resource, given to a function |
| Secret | A private value. State fingerprints supplied inputs and encrypts generated attributes |
| Provider | What manages a kind of resource |

A service needs no noun. It is a struct of capabilities with methods, and a
trait when there is more than one way to provide it.

### One shape on every host

**This is the target. It was set on 2026-12-17 after a review found three
authoring models.** Lambda, Workers and Kubernetes are on it; the table at
the end says what each still does differently.

A program is written the same way whatever runs it. The reference is
Alchemy, where every runtime is an ID, props, and a constructor that binds
what it needs and returns its handlers. In Rust that becomes five rules.

**1. A resource is declared as a type, once.** The provider creates it.
Nobody pastes in the ID of something made by hand.

```rust
spelter::declare! {
    pub Notes: kv::Namespace = kv::Namespace::new("Notes");
    pub Changes: queues::Queue<Change> = queues::Queue::new("Changes");
}
```

**2. What code needs is a struct of capabilities.** Each field is one
`impl Bindings<Host>`: the grant at deploy time, the client at run time.
The field type names the resource, so the plan can say who may do what.

```rust
#[derive(Bindings)]
pub struct ApiDeps {
    notes: kv::Store<Notes>,
    changes: queues::Send<Changes>,
    ai: ai::Run,
    max_note_bytes: Var<MaxNoteBytes>,
    token: SecretValue<WriteToken>,
}
```

The struct is named after what it serves, `ApiDeps` for `Api`. A plain
setting is declared once with `vars!` and read through a `Var<V>` field; a
secret is declared once with `secret!` and read through a `SecretValue<S>`
field. Both are the SDK's, and each host implements `Bindings` for them in
its own crate, naming them by one rule, `MAX_NOTE_BYTES` for
`MaxNoteBytes`. Code never reads the environment for something the
program declared.

**3. A handler is a plain `async fn`.** Its first argument is the struct,
called `deps`. Its second is the event. It returns `spelter::Result`. It
compiles on the developer's machine as well as on the host, so a unit test
can call it, with every capability in memory.

```rust
async fn fetch(deps: &ApiDeps, request: Request) -> Result<Response> { /* ... */ }
async fn consume(deps: &ApiDeps, batch: queues::Batch<Changes>) -> Result<()> { /* ... */ }
```

**4. A thing that runs code is a resource built from handlers.** The event
type of a handler chooses the trigger: an HTTP request gets a URL, a batch
from a queue gets the subscription and the right to poll it, any other
serializable input makes the function callable with typed input and output.
Declare it as a type when something else must name it. A callable
function's declared type names its reply too, because Rust cannot infer a
declared type from its value: `lambda::Function<PublishDeps, Job, String>`.
What a trigger needs beside the function, such as an event source
mapping, the function declares itself when it is added
([`Resource::companions`](../crates/spelter/src/resource.rs)). Such a
companion follows the function: its removal policy, protection, adoption,
provider and local mode, and its renames.

```rust
cx.add(Worker::new("Api").handler(fetch).handler(consume));
cx.add(lambda::Function::new("Consume").handler(work));
ns.add(Deployment::new("redirect").handler(serve));
```

**5. One `main`, and no `cfg`.**

```rust
fn main() -> App {
    Stack::new("notes")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(notes::stack)
}
```

The same program is the deployer and the code that runs. Spelter's build of
the run-time artifact (a Lambda binary, a Worker module, a container image)
sets `--cfg spelter_function`, which leaves the deployer out. The host
tells the artifact which resource it is through `SPELTER_FUNCTION`, and
`App` runs that resource's handler. A user's crate never writes
`#[cfg(...)]`, never defines a `deploy` feature, never has a second `main`
or a second binary, and needs no `crate-type` line or metadata table.

Two consequences follow, and both are deliberate.

- **The stack program also runs when the artifact starts**, to find the
  handler. Scope methods record nothing then. Anything else in the body, such
  as reading a file, runs again inside the host. Alchemy has the same rule and
  calls the two times Construction and Runtime. Keep the body declarative.
- **A declared type lives where it is added.** If a scope adds it, that
  scope and everything under it use that one. If nothing adds it, it lives
  at the root of the stack. Moving a function into a scope never gives it a
  new, empty bucket. A type falls to the root only from a scope with no
  settings of its own, and only when no resource of its kind and name was
  added where that scope cannot see; otherwise the program is refused
  before any plan. The deployer and the running artifact apply this rule
  in the same place, `Scope::settle`, so a function that the program only
  names, through `lambda::Invoke<F>` for example, is deployed and finds its
  handler when it starts.

A host that runs code follows four rules, written out on
[`Resource::companions`](../crates/spelter/src/resource.rs) and on
`lambda::Trigger`: companions follow their parent; a trigger's grant goes
under a reserved `@` field; handlers are found by the same rule at deploy
and run time; one handler per event type. A trigger written outside
`spelter-aws` implements `lambda::Trigger` and serves with
`lambda::serve_events`; its event type deserializes a private type rather
than implementing `Deserialize` itself.

What each host still does differently, as of 2026-12-18:

| | Lambda | Workers | Kubernetes |
| --- | --- | --- | --- |
| A variable is declared once and read through the struct | Yes. `Var<V>` is an environment variable named by the SDK's rule; `Function::env` is for a library's own variable | Yes. `Var<V>` is a plain text binding | Not yet. Configuration uses `config_key!` |
| A secret is declared once and read through `SecretValue<S>` | Yes. From an encrypted parameter, once per cold start | Yes. A secret binding uploaded with the Worker, and `.dev.vars` in local Wrangler. A Secrets Store secret is a lookup, `secrets_store::Read<S>` | Not yet. Secrets use `secret_key!` and `generated_key!` |
| A handler returns `spelter::Result` | Yes. A caller of `Invoke` sees the message and the error's kind: `NotFound`, `Conflict`, `NotReady`, `Invalid`, or `HandlerError` | Yes. An HTTP handler's error answers 500, and a caller through a service binding sees only that: an error kind has no HTTP status that would not change what the answer means | Yes |
| A form in memory answers as the service does | Yes. A [differential test](../examples/jobs/tests/differential.rs) compares each with the emulator | A [differential test](../crates/spelter-cloudflare/parity/tests/differential.rs) compares KV, R2, queues, D1 and a service binding with local Wrangler; Vectorize has no local service to compare with. See [Cloudflare](cloudflare.md#testing-handlers) | Not checked in this change |
| Every capability has a form in memory | Yes, with the `testing` feature | Yes, with the `testing` feature | Not checked in this change |
| The permission report shows what a field names | Yes | Yes. A service binding is `{"$ref": [Worker, "name"]}` | Yes |
| Resources are created by the provider | Yes | Yes. KV namespaces, queues, R2 buckets, D1 databases and Vectorize indexes through the REST API, owned by their generated name and by state; AI Search instances and Secrets Store secrets are looked up | Yes |
| A field is one `impl Bindings<Host>` | Yes | Yes. Named after the declaration it reaches | Yes. `Service<T>` names a declared Deployment; keys and configuration use three macros |
| Handlers are plain functions | Yes. `.handler(f)` is the only way to attach one | Yes. `.handler(f)`, at most one per type of event and at least one, checked by the compiler; a handler per queue it consumes | Yes. `.handler(f)` is the only way to attach one; a `Router` is served and `()` runs as a process |
| The event type chooses the trigger | Yes, through `lambda::Trigger`. A function invoked with JSON names its reply as a third type parameter | Yes, through `worker::Trigger`: a request, `queues::Batch<Q>` (which declares `Q`'s consumer beside the Worker), or `cron::Tick` | Not applicable |
| The four rules for a host that runs code | Yes. The log group and a queue's mapping are companions; a trigger's grant sits under `@event` | Yes. Domains and queue consumers are companions; a consumer's grant sits under `@trigger`; the module settles types as the deployer does; one handler per type of event | Yes |
| One `main`, no `cfg` | Yes | Yes. The binary itself is built for WebAssembly; one module serves every Worker of the stack | Yes |

### Who owns what

| Crate | Owns |
| --- | --- |
| The program | Declarations, capabilities, handlers, closures. It links everything below |
| `cargo-spelter` | Finds the project's entry point, compiles it with Cargo and forwards the command |
| `spelter-core` | The document. Values: expressions, resolved data, what state holds. Errors with kinds. The contracts around the engine: what it asks of a provider, of the program and of a state store, and the row it keeps per resource |
| `spelter-engine` | Plan, apply, sealing secrets, retries. It is given a document, providers, a state store and a way to call the program back. It knows no language and no cloud |
| `spelter` | The Rust SDK: typed declarations, capabilities, the function runtime, producing the document, the command line |
| A provider crate | For each resource type: observe, plan, apply, delete. For each kind of function: turning what was granted into permissions and delivering what was wired |

The contracts live apart from the engine so that a program built to run as
a function knows them without carrying the engine.

### What the CLI discovers

The [launcher](../crates/cargo-spelter/src/main.rs) finds one stack by
convention. The stack selects resources explicitly. A module can expose
several Workers and a stage can deploy just one. A typed reference to
that Worker lets the stack attach a domain without spelling its service
name a second time.

A registry can tell us which providers are linked. It cannot tell us which
instances the operator wants in production. Cargo features and target
selection can also change the linked set. A handler compiled only for
Wasm is invisible to a native registry. We keep the graph rooted in
the entry point and [test that unused declarations stay out](../crates/cargo-spelter/tests/entry.rs).

A Cargo target at the project root can import application types directly.
A package can also name an existing binary in Cargo metadata. A standalone
Worker entry uses the bundled SDK. All these paths run native Rust with
the caller’s filesystem access. They make no promise of pure declaration.

A package whose `src/main.rs` uses Spelter is its own entry point. For
Workers, that binary is also the module: it is
[built for WebAssembly](../crates/spelter-cloudflare/src/build.rs) with
`--cfg spelter_function`, and its entry points find the declared Worker by
running the stack program. In a WebAssembly build `#[derive(Bindings)]`
records each struct's fields and types in a custom section; each Worker
compares it with the native declaration before upload, which catches
target-specific changes even when both targets compile. The section
identifies what the module was compiled with. It cannot attest to the
behaviour of its code.

`cargo spelter build --stage prod --out release` creates a portable
artifact with public settings and content digests. Paths, build steps,
provider credentials and the state backend stay outside it. A fresh
runner links a pinned publisher and consumes only data from the build.
The [executable Lean policy](../crates/spelter-cloudflare/proof) checks the
binding contract and decides whether to approve the plan under the stage
lock. Before an upload it checks that the actual Worker address, digest,
variables and URL settings satisfy that same review. An unchanged decision
authorises no provider writes.
The application can still supply arbitrary code. The workflow, toolchain,
publisher, Rust projection and provider implementation remain trusted.

The [state Worker](../state-worker) verifies a GitHub job identity for one
stage. Each state update is fenced by a random owner ID. Remote lock
release is awaited on both success and failure. A killed process leaves
the stage blocked until an operator verifies that the process is gone and
releases that particular lock. The application never receives a binding
to its deployment database.

### What it costs

The original comparison used the Notes example, which has two resource
types, on a machine with 32 logical CPUs.

| | First version | After the first refactor |
| --- | --- | --- |
| Build from nothing | 41.2 s | 40.7 s |
| Rebuild after a one-line edit | 1.6 to 1.9 s | 1.2 to 1.3 s |
| Debug binary | 550 MB | 567 MB |
| Function binary, built for Lambda | 23.9 MB | 17.0 MB |
| Function zip | 9.4 MB | 6.8 MB |

In that comparison, a one-line edit in `files` rebuilt in 0.2 s and
its plan took 3 ms. Four AWS SDK crates accounted for 79 of the first
178 CPU-seconds for Notes. Reducing the number and size of the clients
a deployment needs remains a way to improve cold builds.

The target is under two seconds from a one-line edit to a plan on screen.
The [Links measurements](testing.md#edit-to-plan) met that target at the
median both before and after deployment on local Kubernetes. Some edits
took longer. The earlier Lambda measurements missed it. The first build
for Lambda took 43 to 47 s, and a plan with nothing to build took 3 s.
The [packaging check](testing.md#packaging-lambda-functions)
now takes about half a second on a warm debug host. That timing excludes
cloud requests and does not establish a full edit-to-plan time for AWS.

If linking grows too slow, one option is to package the engine separately
and pass a closed document to it. Native providers and callbacks would
still need an explicit host. Today the Rust application links the engine.

### The function does not carry the deployer

The build of a function's code sets `--cfg spelter_function`. Under that
flag `spelter` is compiled without the engine and the command line, and
`spelter-aws` without its providers, build code or IAM client. A function
that invokes other functions enables the `invoke` feature for the Lambda
client. [The workspace checks](../scripts/check) inspect the normal
dependency trees of Notes and Jobs separately. Only Jobs uses that client.

No program mentions the flag. A program's own providers still compile
under it and are dropped by the linker.

cargo takes compiler flags from one place only, so the flag could fail to
arrive, for example in a project that sets flags for the function's target.
The build therefore checks what it built: a binary that can deploy contains
one known line of text, and a function binary with that line is refused
with the reason.

Checked through the real path: `cargo run -p notes -- plan` cross-built the
function with `cargo zigbuild`, and the result has no deployer text, no IAM
client, no Lambda control-plane client and no single sign-on client. What
is left in it is the S3 client, the Parameter Store client for one call,
STS through the credentials crate, and the Lambda runtime.

### A capability, defined once

The [S3 capabilities](../crates/spelter-aws/src/s3.rs) implement
`Bindings<lambda::Function>`. Each one declares its permissions and wires
a bucket name. The provider keeps the client and grant implementation
together. For example, the declaration for reading a specific version is

```rust
bucket_capability! {
    GetObjectVersion, may = "read versions of", actions = ["s3:GetObjectVersion"], list_bucket = false
}
```

Reading a current object uses `GetObject` instead. It also asks for
`s3:ListBucket` to distinguish a missing key from an access denial.
The [grant tests](../examples/notes/tests/scopes.rs) check both sets.

`Grant::new` takes the wiring, so it cannot be forgotten, and `connect` is
handed the type `grant` wired. A struct of capabilities gets the same trait
from `#[derive(Bindings)]`; its wiring is a group, by field.

`cx.resolve::<B>()` finds the resource a capability uses: the one a
`cx.bind::<B>(&handle)` override selects, else the one the nearest scope
at or above the host's adds, else one declared at the root of the stack.
It is settled when the program has finished, so the order of the calls
does not matter. Until then the handle is a `Handle<R, Unsettled>`: its
outputs point at whichever resource is settled on, and it has no `id()`, so
a placeholder never reaches a name, an ID or a message. Children inherit an
override. Sibling scopes are
independent. A scope can also supply adoption and removal defaults for the
resources it adds.

Both halves stay in the program, so anyone can write a capability in their
own crate, and a library can ship a service with the infrastructure and
permissions it needs.

### A service that carries its infrastructure

```rust
/// The contract. It says nothing about where notes are kept.
trait NoteStore: Sized + 'static {
    async fn find(&self, name: &str) -> Result<Option<String>>;
}

/// One way to keep them. The type owns its bucket and its grant.
#[derive(Bindings)]
struct NotesInS3 {
    read: s3::GetObject<Notes>,
}

impl NoteStore for NotesInS3 {
    async fn find(&self, name: &str) -> Result<Option<String>> {
        self.read.get_string(name).await
    }
}

#[derive(Bindings)]
struct ApiDeps<S> {
    notes: S,
}

async fn serve<S: NoteStore>(deps: &ApiDeps<S>, request: Request) -> ... {
    deps.notes.find(name).await
}
```

Declare `lambda::Function<Api<NotesInS3>, Request>` and the stack gains the bucket
and the role its grant. Change the type parameter and both change. The
handler does not. A unit test hands `serve` a store that lives in memory
and never touches a cloud.

### The stack document

What the notes app declares. `cargo run -p notes -- document` prints it,
without reading a secret, calling a function or building anything.

```json
{
  "spelter": 1,
  "stack": "notes",
  "stage": "prod",
  "resources": [
    { "id": "Notes", "type": "AWS.S3.Bucket", "props": { "force_destroy": true } },
    { "id": "Api", "type": "AWS.Lambda.Function",
      "props": { "url": true, "code": { "$call": { "closure": 0, "args": [] } } },
      "given": {
        "read": {
          "capability": "AWS.S3.GetObject", "may": "read", "on": ["Notes"],
          "allow": [
            { "effect": "Allow", "actions": ["s3:GetObject"],
              "resources": [{ "$concat": [{ "$ref": ["Notes", "arn"] }, "/*"] }] },
            { "effect": "Allow", "actions": ["s3:ListBucket"],
              "resources": [{ "$ref": ["Notes", "arn"] }] }
          ],
          "wiring": { "$ref": ["Notes", "name"] }
        },
        "token": {
          "capability": "AWS.Lambda.Secret", "on": [], "allow": [],
          "wiring": { "$secret": "NOTES_WRITE_TOKEN" }
        }
      } }
  ],
  "outputs": { "url": { "$ref": ["Api", "url"] }, "bucket": { "$ref": ["Notes", "name"] } }
}
```

An object with exactly one key that starts with `$` is an expression;
everything else is data. `$ref` selects a resource attribute. `$external`
imports from another stack or stage. `$concat` joins parts as text.
`$call` applies a function the program keeps. `$secret` names a credential
or refers to one the program holds by number. An ordinary value that has
an expression's shape is escaped using `$literal`.

What a function is given is keyed by the field that will hold the client.
The program has already worked out the grant and the wiring. The engine
fills in the values and does not know what `GetObject` means; the
function's provider turns `allow` into a role and delivers `wiring`. The
capability name, verb and resource make labels readable. The permission
comparison uses the actual statement and provider report.

A bad document is refused with every reason, before anything is planned:
an unknown expression, a reference to a resource that is not declared, an
ID used twice, a bad name.

The document is everything the engine receives from a program, besides a
way to call it back for a `$call` or a `$secret`. In Rust those are
function calls. For another language they will be messages.

### The compile-time guarantees

| Guarantee | How |
| --- | --- |
| Ungranted operation | Compile error |
| A variable or secret that was never declared | Compile error, which says how to declare it |
| A secret given to a host that cannot deliver one | Compile error |
| Function without a handler | Compile error |
| A URL on a function that does not serve HTTP | Compile error |
| Invoking a function with the wrong event, or reading the wrong reply | Compile error. The declaration names both |
| Capability on a host that cannot hold it | Compile error |
| Secret printed, serialized, or passed as a plain prop | Compile error |
| Secret read by a provider while it plans, observes or deletes | Compile error. It is handed secrets only in `apply` |
| Wiring read as another type than it was written | Compile error. One associated type, both sides |
| Client used while planning | Cannot happen. No value of the struct exists |
| Missing provider | Cannot happen for what the program declares |
| Resource type missing from its provider's list | Compile error |
| Grant no code uses | Lint |

On the provider row. One case remains: a type that only state knows,
because nothing in the program declares it any more and the program never
handed its provider over. The engine checks for that before any write and
names the package the type came from. A program that still declares any
resource of that provider is fine, because the provider lists every type
it manages.

### Closures

In Rust a closure runs in the process that holds the engine. There is no
boundary to cross. The document refers to it by number, and the number
means something only within one run. State stores the value a closure
returned, never the closure. What is made from a secret is a secret.
This describes ordinary deployment. Saved approvals reject any remaining
callback after build materialization.

For another language the engine will ask the program over a wire, and that
needs rules: the same process and the same run, and a pure function. Those
rules remain untested across a process boundary.

### The engine

1. **The plan is a promise.** A provider says what a resource's attributes
   will be, as far as it can. A value nobody can know is marked unknown and
   shown as such, and a resource that depends on one is planned as "may
   update". A deploy made from a plan does what the plan decided wherever
   the inputs turn out to be the ones it was made for. Where they are not,
   it decides again, and if that needs more than was shown, it stops before
   that resource and asks. A plan is not applied to state it was not made
   for.
2. **The plan shows permissions in words.** "may read Notes", "may no
   longer write to Notes".
3. **The lifecycle is a state machine.** Every step is data, checked for
   being a legal step, and saved before it is taken.
4. **Observing is required.** A provider finds a resource from its identity
   and props. The engine checks ownership when planning a known target and
   again before a create or replacement. A late name is checked once it
   resolves, before the old object can be deleted. A provider with explicit
   names implements `physical_key` so rollback can reactivate an old object.
5. **Errors have kinds.** Not found, conflict, not ready, invalid. The
   engine retries what is not ready and treats a missing thing as deleted.
6. **A lock and a limit.** One deploy per stage at a time, and a bound on
   concurrent calls.
7. **Time and randomness are passed in.** That is what lets the simulation
   run thousands of deploys in a second with the same instance IDs every
   time.
8. **Secrets.** State fingerprints supplied inputs and stack outputs.
   Missing secrets are reported together before apply. Generated private
   attributes use a separate authenticated record per generation. A protected
   stage stores a [wrapped data key](stacks.md#protecting-a-stage). The
   wrapping credential stays outside the store.

One place a provider still reads a message: AWS reports a role that Lambda
cannot assume yet with the same code as every invalid parameter. The Lambda
provider tells them apart by the wording, in one place, and reports "not
ready". Everything else goes by the code.

### What was deleted

`Scope<P>`, `Has`, `ProviderSet`, `provider_set!`, `providers!`,
`Declaration<P>`, `Hooks`, `PlanHook`, `RuntimeHook`, `Captured`,
`plan_bindings`, `connect_bindings`, `Attach`, `Connect`, `Input`'s
panicking deref, the sealed variant of `Secret`, `Secret`'s `Serialize`,
the thread-local capture, the magic keys, the split between `Function<B>`
and `FunctionResource`, `FunctionBinding`, the environment variable names
inside every capability, `Reconcile`, `Diff`, `Read`, the provider's retry
helper, and the engine inside the function binary.

## Recovering a deployment

[Renames](../crates/spelter-engine/src/rename.rs) project the new rows and
dependency edges together. The local store journals the projected rows before
installing them. A generation remembers the ID that produced its physical
name and whether it used the local provider. A binding cycle can start once
every peer has a reserved stable attribute. The planner repeats the group
when a replacement changes an identity. It checks every target again at
apply time and saves the group's reservations together before the first
provider write. [Cycle tests](../crates/spelter-engine/tests/cycles.rs)
exercise both replacement orders and a competing owner.

The [drift command](../crates/spelter-engine/src/drift.rs) reads the deployed
rows without invoking the stack program. A direct reference records its
source path and the input it supplied. Computed inputs need the program
if the source changes. A repair takes the stage lock and repeats the
ownership check. It marks affected consumers pending before confirming
a changed address. A later repair cannot replay a stale input if execution
stops between those writes. For a group of circular bindings, repair checks
the recorded reference paths against each provider's stable attributes.
Stack outputs stay at their last deployed values.

The [PostgreSQL store](../crates/spelter-postgres/src/lib.rs) holds an
advisory lock on a dedicated session per active stage and uses transactions
for restores and renames. The [shared store test](../crates/spelter-postgres/tests/shared.rs)
uses two separate connections. A [migration](../crates/spelter/src/stack/deploy.rs)
holds locks on the source and destination, reads the installed snapshot
back and checks equality before clearing the source. These are separate
writes. If the process stops between them, the exact same snapshot is
accepted again. A conflicting snapshot is refused. The source must
support clearing the stage before copying starts. The file store checks
every row before publishing its recovery record.

The engine checks a dev session's local-only constraint against the
locked rows, including generations awaiting cleanup. A deployment returns
the declared types alongside the resolved attributes.
`Deployment::resources_of::<R>()` reads instances from that snapshot.
Local handlers and their event sources use those same identities even if
a later deployment has already changed the state store.

## Order of work

These are the original milestones. The [current plan](parity.md) prioritises
Rust behaviour against Alchemy before a second language SDK.

| # | Step | Check | State |
| --- | --- | --- | --- |
| 0 | Commit what exists as a baseline, on a branch | `git log` shows it | Done |
| 1 | The document as types, replacing the magic keys. The engine takes a document and a way to call the program back | Every test passes through it; a bad document is rejected with a reason | Done |
| 2 | The engine: state machine, plan as a promise, error kinds, lock | The simulation passes with no ignored test | Done |
| 3 | The primitives: one way to declare, honest prop types, a capability defined once, providers built from the environment | The property tests pass; the notes example loses its plumbing | Done. The tests were rewritten to the new shapes, so "unchanged" did not hold |
| 4 | The function build leaves the deployer out. Providers move to lean clients | The function binary links no control-plane SDK, and its size is measured | Half done. 17.0 MB against 23.9 MB, no IAM or Lambda client. STS is still in it through the credentials crate, and providers still use whole SDKs |
| 5 | Start an emulator, deploy and serve a function. Point the same checks at a deployed stage | The same tests pass locally and in a deployed stage | [HTTP checks](../scripts/notes-check) passed with the [dev service](../crates/spelter-aws/src/emulator.rs), and on 13 December 2026 with a [disposable stage on AWS](../scripts/verify-aws), before aliases and log group resources. The deploy as it is now has not run on AWS |
| 6 | A Go SDK for one bucket, one function, one capability, with the engine packaged inside it | The Go and Rust programs emit the same document and both deploy to the emulator; the closure rules pass through the real boundary | Deferred |
| 7 | Encrypted state for generated secrets | Copied state restores the secret with the correct key and rejects tampering | [Tested](../crates/spelter/tests/encrypted.rs) |

## Open questions

1. **Fast builds.** A graph can skip the build. A reviewed plan must
   pin real artifact bytes. How much can we reuse safely across plans
   while accounting for toolchains, dependency resolution, features,
   build scripts and native inputs?
2. **Lean clients.** Write the handful of operations each resource type
   needs by hand, or generate them from the service models. The second is
   the flywheel Alchemy describes and is a project of its own.
3. **How the engine reaches another language.** A binary the SDK starts, or
   WebAssembly the SDK loads. Try both in step 6.
4. **The typed forecast.** A provider says what an attribute will be with
   `.know(|bucket| &bucket.name, &name)`. It is typed and reuses the handle's
   fields, and it is unusual. A generated struct of optional fields is the
   plainer alternative.

Answered since the first draft: a resource is declared as a type with one
trait and a three-line macro for the common case; providers are built from
the environment with `Default`, and the cost is one checked list per
provider.
