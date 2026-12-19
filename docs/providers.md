# Write a provider

A provider is a Rust crate. It can manage an API that Spelter has never
heard of. The application adds a Cargo dependency and imports the resource
types. [Kubernetes](../crates/spelter-kubernetes/Cargo.toml) uses this same
public SDK.

## Start with a working crate

Install the [launcher](../README.md#try-it) from this checkout. From a
directory where you keep projects, run

```sh
cargo spelter new provider linear
cd spelter-linear
cargo spelter test-provider
cargo run --example site -- plan
```

The launcher creates a standalone crate with an in-memory service, a
Cargo integration test and [a small consumer](../crates/cargo-spelter/templates/site.rs).
The example configures the client as `sandbox` and requests one project.
To use the provider from another app, add it with
`cargo add --path ../spelter-linear` in that app and import
`spelter_linear::{Client, Project}`. This fixture uses in-memory state, so
each invocation starts empty. The name is yours to choose. The example makes
no calls to Linear. Replace the client and the lifecycle operations
together. Keep the fixture independent so that it checks what actually
exists, even if the provider returns incorrect attributes.

Both project templates prepare a `Cargo.lock` from the launcher's dependency
versions. If Cargo rejects the project, the destination stays empty. In CI,
use `cargo spelter test-provider --locked` to require the checked-in lockfile.

The command uses the SDK checkout it was built from when available.
`--sdk /path/to/spelter` selects another checkout. `--sdk bundled` copies
the four SDK crates into `vendor/` for an independent build. **Use one
source of the SDK throughout an application.** Two different filesystem
paths to the same Rust trait produce incompatible types. Before sharing a
crate, replace machine-specific paths in its manifest with your team's
shared dependency source.

## Define the contract

See the [complete generated provider](../crates/cargo-spelter/templates/provider.rs).
The declaration for the example above is

```rust
use spelter::prelude::*;

#[spelter::resource("Linear.Project", attrs = ProjectAttrs, provider = Client)]
pub struct Project {
    #[prop(required, immutable)]
    pub slug: String,
    pub title: String,
    pub token: Option<Secret>,
}

#[spelter::attrs]
pub struct ProjectAttrs {
    pub title: String,
    pub owner: String,
}

spelter::manages!(Client: Project);
```

The author writes `Project::new("Site", "site").title("Website")`.
The macro supplies a typed builder, serializable public `ProjectProps`,
separate `ProjectSecrets` and typed output fields on the returned handle.
Changing the slug requests replacement. The secret is absent from the
props that planning, observation and deletion receive.

Implement [`Provider<Project>`](../crates/spelter/src/provider.rs) on the
client. Treat every operation as repeatable after a process died without
saving the reply.

| Method | Contract |
| --- | --- |
| `destination` | Return a stable public account, region or cluster identity. Return `None` only when the physical key already identifies the destination. |
| `physical_key` | Return the exact address used by every operation. Apply the same naming and normalization rules. Use a public value. Saved plans require a concrete key beyond the default instance ID. |
| `describe` | Project access and artifact digests without I/O. Support symbolic inputs. `Description::bindings_only()` explicitly reports no additional grants. The default is unreported and fails permission policy checks. |
| `observe` | [Find the object](#find-the-object) from its identity and props and report who holds it, even without recorded attributes. |
| `plan` | Validate without durable writes. Compare `request.given()` with the grants on `request.prior`. Start with `request.forecast()` and use `.know(...)` for fields that can be predicted exactly. Leave other fields unknown. Say with `.takes(...)` what the service deletes because of the write, as `contents` says it for a deletion: an update, a create or an adoption that lands on an object already there, or a write that has the service act on another object. |
| `apply` | Recheck the target and ownership, including on retries. Use service preconditions or atomic creation. Read private input only through `request.secrets` or private wiring. Return the confirmed attributes. |
| `delete` | Use the recorded address and guard against another owner's replacement. An already missing object is a successful deletion. |
| `holds` | Say what deleting the object destroys of its own, from the props alone, in words that finish "this also deletes ...": "its log history". A plan prints it wherever it deletes or replaces the object, and refuses nothing for it: it is said, never decided. A loss that must be refused without the program's word goes in `contents`. |
| `contents` | Report what else the service deletes along with the object, deleted for the reason the request gives: every other object someone could miss, what could not be looked into, what the deletion waits for, and what acts on the object as it goes. Read the service; never write; never refuse. See [what goes with a deletion](#say-what-goes-with-a-deletion). The default is nothing. |
| `exists` | Return one answer per address in order, at the requested destination. A deletion or write may take less only when the omitted objects are already gone. The engine treats objects at other destinations as still present, as does the default for every address. |
| `list` | Enumerate visible objects across all pages when supported. |

`Error::not_ready` requests a retry. Return a conflict for a failed
ownership check. Only `request.adopting` authorizes taking ownership of
an unowned object. Verify its immutable identity before transfer.

### Find the object

Return `None` if the object is missing. Identify it by an immutable
service ID or ownership marker. If the service chooses the ID, look up
the one in the recorded attributes first. If that object is gone, return
an object bearing this resource's own marks if one exists. Otherwise
return `None`, even if another object has taken its place.

Without recorded attributes, report whatever stands where a new object
would go. When the recorded object is missing, Spelter asks again this
way before recreating it. A different object requires adoption, just as
on the first deploy. Report what you can see and let Spelter check state.

`observe` answers a `Found`: the object's attributes and its
[`Holder`](../crates/spelter-core/src/provider.rs). A provider that can
tell only "mine or not" says `Found::ours(attrs)` or
`Found::foreign(attrs)`, and today every provider but Kubernetes does. One
that can tell more names the holder:

- `Holder::Generation(instance)` when another instance of this stack and
  stage wrote it, on evidence a person cannot copy onto another object.
  Spelter then looks in its state. If the instance belongs to another
  resource, the plan is refused and names it. If no resource has it, the
  stack let the object go earlier, and `--adopt` takes it back.
- `Holder::Claimed(words)` when someone holds it who must not be
  displaced, such as another stack. The plan is refused with `--adopt` or
  without. The words finish "it is held by ...". Evidence is needed to
  take an object, never to refuse one: marks that name another owner are
  enough to answer this.

### Planning

`request.given()` in `plan` and `request.given` in `apply` hold the proposed
grants. Both calls can compare them with `prior.given` on `request.prior`.
The call that decides whether to replace an instance sees its record.
Planning or applying the new instance starts without one.

Use `.as_plain()` for public values. Secrets stay sealed in the record and
during planning. Proposed values that depend on future outputs may still
be unknown. `Given::wiring_for` reads the known public values for a
capability across both sets of grants. Check what is known now and recheck
the resolved values in `apply`.

Every such refusal happens while planning, before anything is written.
`Planning::adopting` says that a plan takes over an object; check then
what taking it will meet, as `apply` will, so that a refusal comes before
anything is written.
When
`request.prior` is present, a missing object requires a new plan.
Respect `request.protected` for destructive updates.
When replacement needs the same name, return `Forecast::replace_delete_first()`.
Spelter checks ownership using the instance being removed, including on
retry. The subsequent create gets its own instance. Never equate matching
names with matching generations.

### Say what goes with a deletion

A service may delete more than the object a program removes. A namespace
takes its contents. A write can also delete objects, such as claims lost
when a StatefulSet scales down. State exactly what your provider covers in
its guide and which controller actions remain outside that promise.

If a provider says nothing about a deletion or a write, the engine takes
it to delete nothing else. Before relying on that default, check the
service's ownership and containment rules, reclaim policies and controller
actions on creates, updates, adoptions, retries and replacements. Check
against real objects before and after each operation, including objects
the stack did not create.

- `holds` says what deleting the object destroys of its own, from its
  props alone, in a few words that finish "this also deletes ...": "its
  log history". It is said and never decided: nothing is refused for it.
  What protects an object's own data is its removal policy, so retain a
  kind that holds data by default. **A loss the plan must refuse without
  the program's word goes in `contents`**, as the `loses` of the object
  that holds the data, the deleted object itself included.
- `contents` is asked with the deletion itself, a `Delete` with its
  reason: removed, replaced, or making way for a successor in its place.
  The reason is information only, for a provider that deletes
  differently by it, such as one that hands a workload over to its
  replacement and so takes less. It returns a `Contents`: every other
  object the service deletes along with this one, each once, as an
  `Inside`; what could not be looked into, as an `Unseen`; what it could
  not look into and leaves where it is, as `spared`; and what the
  deletion waits for, as `waits`. Core and the SDK name it the same.
- A write's forecast says what the write deletes with `Forecast::takes`,
  a `Contents` like a deletion's: an update, a create that resumes an
  interrupted one, an adoption, or a write that has the service act on
  another object. Read what the service would leave, such as its dry run,
  not the program's props. The object itself stays; one the write has the
  service delete itself is reported at its own address, and the plan,
  which keeps it, refuses.
- Call `Forecast::recheck()` when an earlier write could make this write
  delete something new, even on a create that currently takes nothing.
  The second look costs the provider one more forecast per write.
- An `Inside` has the object's physical address, in exactly the form its
  own `physical_key` gives, and its `destination` when that is not the
  deleted object's. Make both with one function. Its `loses` says what
  data goes with it, which marks it as holding data: deleting it then
  needs the program's word. Put the loss on the object that holds the
  data, and only there: a volume whose reclaim policy deletes it says it,
  and the claim bound to it does not. Keep it narrow, or the word is said
  by habit. Its `with` names, by address at its destination, what else
  must go for it to go: an object with two owners goes only when the last
  goes. An owner in `with` whose own deletion does not report the object
  lets it go rather than take it, so the engine deletes that owner first.
  Its `held` says who else holds it, as `Holder::Claimed` words do: such
  an object is never deleted, with the word or without. Its `acts` names
  what acts on it as it goes, such as an operator's finalizer, which could
  not be looked into. Its `kind` lets a plan count many of one kind.
- `acts` on the `Contents` names what acts on the deleted object itself:
  the plan says it under the deletion, that what it does is not shown, and
  refuses nothing for it.
- Leave out what the service made for the object by itself and nobody
  would miss, such as a deployment's pods, by evidence on each object
  rather than by its kind. Name everything else, owned or not, through
  any number of links.
- An `Unseen` has `what`, an identity that reads the same every time for
  the same thing, such as a kind or an API group, never an error message,
  and `why`. A saved plan and the check just before a deletion compare
  `what` alone. Report a refusal that will stand, such as a forbidden
  list, as unseen. Bound retries on a stalled read. If you can identify
  exactly what remains unknown, report it and the reason. Otherwise
  return the error so the plan can be tried again. A provider that can delete
  so that nothing it could not see follows, as Kubernetes does with
  `Orphan`, reports that as `spared` instead, and must then delete just
  so.
- If another object blocks deletion, report that object in `waits`.
  A wait with addresses in `with` applies only when all those objects go at the wait's destination.
  Whether the service waits or rejects the request immediately, the
  plan must also delete that object.
- Answer in the same order every time. The engine asks for every deletion
  of a plan at once, so a provider can serve several from one read; it
  asks again before deletion and before a write to an existing object,
  a create that takes something or a flagged create. What it reports
  then and the plan did not show is refused, and so is what the plan
  showed that it no longer reports, unless `exists` says it is gone.

Spelter matches each object at its own destination, or the destination of
what it goes with, and decides in four tiers. An object the plan keeps,
declares or forgets refuses the deletion, naming both. One that holds data
goes only if a deletion or write in the plan that takes it carries the
program's word on its resource: `.destroy()` in the Rust SDK, recorded in
state as the resource's removal choice. What could not be looked into goes
only with the word on the deletion that reports it, or on one it goes
with. Anything else is named under the change and goes: approving the plan
is the consent. For a replacement or a write, the current declaration
decides what may go with it. To replace the resource at its own address,
both the recorded policy and the current declaration must allow deletion.
For a removal or a stage destroy the recorded word counts. A scope's
policy or a type's default is not that word. A plan that only changes the choice says what a later
destroy will take, or that it will be refused and why, decided as that
destroy would decide it, and refuses nothing. A saved plan records whether
it destroys the stage, and applies if it takes what its review showed or
less, where less means gone already.

Errors and words a provider returns are read by programs in every
language. Say what to do, never a language's syntax, such as a Rust
method. The engine's own refusals carry what to write as data, and each
SDK words it in its language.

### Observe objects that produce a credential

By default, `observation()` returns `Observation::OnChange`. Spelter
observes before changes, on drift checks and during a forced review.
Choose `Observation::Always` to check every ordinary plan too. A mandatory
read of the recorded object can run concurrently with builds for the new
declaration. Use the previous generation’s props and public attributes.
Choose `Observation::StateOnly` only when the entire resource lives in state,
such as a locally generated password with no service object. This promises
that creating it again on the same instance replaces the only record
the provider keeps. An interrupted removal or create can then resume in
place. The plan says “Generate a new secret.” If a service can still
accept an earlier credential until you revoke it, use `OnChange` or
`Always` and implement observation and deletion for each instance.
Spelter can then retire the previous instance and show its deletion.

For a service that returns an initial password once, declare the result
as an ordinary attribute struct.

```rust
#[spelter::attrs]
pub struct Issued {
    pub id: String,
    pub password: spelter::Secret,
}
```

Return `Issued` from `apply`. The macro also generates `PublicIssued`
with just `id`. Use it in `Found<PublicIssued>` for `observe` and in
`list`. The same public view appears in `Planning::prior`, `Apply::attrs`
and `Delete::attrs`. An in-place update receives the authenticated
password through `Apply::prior`. A type with no private fields keeps its
original shape in every method.

For generated private attributes, `recreate_missing()` defaults to false.
Spelter checks for loss even on an unchanged plan. Recover the object or
rotate the credential explicitly. State-only drift repair cannot issue
new credentials. See the [provider tests](../crates/spelter/tests/encrypted.rs)
and [state key setup](stacks.md#secrets).

The [Files provider](../examples/files/src/main.rs) demonstrates paths,
forecasts and atomic writes. The [Kubernetes implementation](../crates/spelter-kubernetes/src/object.rs)
shows service-side dry runs, UID checks, conflict handling and readiness.

## Share a build across declarations

Use `Output::compute` for a single calculation and pass the output to
each consumer. When separate modules declare the same work, use
`Output::shared(request)`. The request implements
[`spelter::Computation`](../crates/spelter/src/value.rs) and derives
`PartialEq` and `Eq`. Include every option that affects the result.
For example, the [Lambda package](../crates/spelter-aws/src/lambda/compile.rs)
compares the build tool as well as the package, binary and architecture.

The first consumer starts the calculation. Equal requests of the same
Rust type share the result, even if they arrive concurrently. A later plan
in the same process starts fresh. Graph inspection does no work. Keep
these outputs public. A closed document contains the result, so pin
artifacts by digest and verify the bytes at apply time.

## Select clients without serializing credentials

Build clients lazily. Read provider credentials using the service's SDK
or a provider-owned source. Keep them out of resource properties, state,
error messages, command arguments and `destination`. A client's account
identity and the token used to reach it have different lifetimes.

For two contexts of the same provider, register both on the stack. Give
the resources different logical scopes as well.

```rust
use spelter::{App, Stack};
use spelter_kubernetes::{Kubernetes, Namespace};

fn main() -> App {
    Stack::new("settings")
        .provide_as("east", Kubernetes::context("east-context"))
        .provide_as("west", Kubernetes::context("west-context"))
        .program(|cx| async move {
            for region in ["east", "west"] {
                let site = cx.scope(region).with_provider::<Kubernetes>(region);
                let ns = Namespace::existing(&site, "shared");
                ns.config_map("settings", [("region", region)])?;
            }
            Ok(())
        })
}
```

`.provider("west")` selects a client on one declaration. `provide_local_as`
registers a local implementation of a named client for `--local`.
`provide` and `provide_local` configure the corresponding defaults.
A misspelled name fails before deployment. An alias cannot make two
declarations own one physical object. When `destination` is `None` the
engine treats the key as fully qualified, including across local and
remote aliases. Separate emulators with overlapping names must supply
distinct stable destinations. Keep old configurations available
until replacements and cleanup finish. Changing a client's actual
destination under the same name is a conflict. For a move, give the new
client a new name and review the replacement.

`spelter::profile()` reads the explicit CLI selection or `SPELTER_PROFILE`.
Use `spelter::profile_for("SERVICE_PROFILE")` to insert a service-specific
variable between those two. The provider decides how a name maps to a
configuration. Register an `AuthProvider` with
[`contribute!`](../crates/spelter/src/contributions.rs) to support
`cargo spelter auth status NAME`. Supply setup guidance and the names of
environment variables. The check should call the service with the default
client and return an `AuthIdentity` containing only a public principal
and optional destination. The CLI discards errors from this callback and
prints the setup guidance. Avoid logging credentials from the callback
itself. See the [Kubernetes check](../crates/spelter-kubernetes/src/cluster.rs).

Use `profiles: None` and `login: None` unless your provider supports
those commands. `profiles` returns local names and an optional selector
without running credential helpers. `login` runs only on `auth login`.
Pass the requested scopes to the native client. Keep credentials with
that client. Errors from the login callback are public.

To support `logs`, implement the optional
[`Provider::logs`](../crates/spelter/src/provider.rs) method. Return
`Ok(None)` for unsupported resource types. Return a lazy `LogStream`
for supported types. The engine checks ownership and destination for
all selected sources before it polls the first stream. Include a timestamp
and a plain message in each `LogLine`. An optional source identifies the
container, request, or stream. Respect the cutoff and return the newest
entries for a bounded history query. The engine merges histories and
applies the final limit. The [log tests](../crates/spelter/tests/logs.rs)
show how to exercise this contract without contacting a service.

Register a `Contribution` with the same macro for optional
`provider NAME COMMAND` actions, state stores and local dev sessions.
Only the selected command or store opens its client. CLI results are
public JSON. `cargo spelter providers` lists linked types and extensions.
`cargo spelter list TYPE --provider NAME` selects a configured client.

## Update a provider written against the earlier SDK

- Add `profiles` and `login` to any `AuthProvider` literals. Set both to
  `None` to keep a status-only provider.
- If you construct `spelter::Options` with every field, initialize `include`
  and `exclude` to empty vectors for a full deployment. At the engine
  level, use `selection: None` for the full document. Both options types
  support `..Default::default()`.
- Code that matches `spelter_cloudflare::Binding` exhaustively needs cases for
  `Ai`, `AiSearch` and `Vectorize`. Check the [access each one grants](workers-ai.md)
  before forwarding the binding.
- For public-only attribute structs, `#[spelter::attrs]` sets
  `Attrs::Public` to the original struct. If you implement `Attrs` by
  hand, supply this associated type yourself. For private fields use the
  [public view](#observe-objects-that-produce-a-credential) in `observe`
  and `list`. Choose `Observation::StateOnly` for a local generator.
- Implement `physical_key` and `describe` before saving approvals and
  using a permission policy. Add `destination` if a client can select a
  different account, region or cluster at the same address.
- Keep the original client configuration during a move. The recorded
  generation owns its address through retries. A planned takeover must
  reach `Apply::adopting` before a provider can transfer ownership.
- At the lower-level engine interface, a provider selection is now
  `ProviderConfig`. The serialized `local` flag remains valid without a
  configuration name. `PlanRequest::inputs` uses `Veil` for fingerprints
  and unknowns. Return a redacted `Hidden` from `Program::secret`.
  Applications using `SecretSource` continue to return `Secret<String>`.

Run the fixture against a disposable service first. For an existing
deployment, review the target, ownership marker and removal list before
accepting a change. The [AWS upgrade notes](aws.md#what-gets-deployed) cover the
additional Lambda and bucket requirements.

## Evolve state

Keep serialized properties compatible or increment `version()` and migrate
the old shape. For a property previously called `display_name`, add these
methods to the provider implementation.

```rust
fn version(&self) -> u32 { 1 }

fn upgrade(&self, mut record: spelter::Upgrade<'_>) -> spelter::Result<()> {
    if record.from == 0 {
        record.rename("display_name", "title")?;
    }
    Ok(())
}
```

`rename` moves the sealed property and adjusts dependency pointers, refusing
to overwrite a value. Upgrades run on the planning snapshot, including
records awaiting cleanup. They must be deterministic and perform no service
calls. Application of the change persists the upgraded row. Use `aliases`
for previous resource type names and serde defaults for additive attribute
changes. See the [upgrade and configuration tests](../crates/spelter/tests/providers.rs).

## Add a typed client

Implement [`Bindings<H>`](../crates/spelter/src/binding.rs) for a capability.
`grant` describes its resources, exact allowed operations and wiring.
`connect` receives resolved wiring in the runtime. Put a readable verb in
`may` and the real permission in `allow`. Review uses the latter.

The derive also builds a recursive `BindingContract`. At startup, Spelter
checks for missing or unexpected fields in derived groups and tuples
before opening any clients. A manual group can implement its own check.
A host that runs a separately compiled artifact can compare
`Bindings::CONTRACT` with it. Use only public metadata in the contract. A
host whose artifact is the same program, as Lambda's and Kubernetes' are,
needs no such comparison.

If your provider compiles an application binary, discover the
[`CargoWorkspace`](../crates/spelter/src/workspace.rs) in the application
directory and call `workspace.runtime_build(&mut command)` before passing
target-specific flags. It selects the runtime configuration and isolates
Cargo's outputs and build records together. Use the executable path Cargo
reports or resolve it under `workspace.target_directory()`. A digest of
the wrong project's cached executable would pin the wrong program.

If a client can be built from existing bindings, derive `Bindings` on the
inputs and implement `Connector::open(self)`. A field of type
`Connected<Inputs>` then holds the ready client. [Links' Postgres login](../examples/links/src/database.rs)
connects this way. For a new host, `Given::of` collects fields,
`static_grants` reads literal grants and `target` attaches a dependency
to a field. For Workers see [capabilities](cloudflare.md#capabilities).

## Prove the lifecycle against a fixture

[`check_provider`](../crates/spelter/src/testing.rs) uses the real engine.
Implement [`ProviderFixture`](../crates/cargo-spelter/templates/conformance.rs)
for a disposable account, namespace or in-memory service. It must start
empty. The suite deliberately edits and deletes objects.

- Supply three revisions of one ID for create, update and replacement.
- Check every live object after each revision and verify the previous name
  disappeared. For secret properties, pass `spelter::testing::Canary`
  as a named source. Check for `SECRET_CANARY` inside the fixture without
  printing the value.
- Create a foreign object at the initial revision's address, verify that
  ownership is respected and remove it. The suite always asks for one,
  unless that address depends on the instance the engine chooses, which
  it checks by planning twice. A provider whose names are generated per
  instance can add a case with `foreign_target`, a declaration named by
  hand; it adds a case and never replaces the one at the initial address.
- A create whose confirmation was lost must recover without adoption. Only
  for a revision the fixture says is `named_by_hand` does the suite accept
  a refusal instead, when it names `--adopt` and adopting then recovers;
  the suite checks that such a revision's address does not depend on the
  instance, so a generated name cannot be passed off as one fixed by hand.
- Make an independent edit to exercise drift and repair. Implement
  `remove` to simulate loss of a confirmed object. The suite expects an
  explicit create when recovery is safe and a refusal otherwise.
- The harness checks the service before and after planning, interrupts
  confirmation after writes, retries through fresh apps, checks
  protection, repeats deploy and destroy and scans the
  serialized plan and state for the canary.

The generated test then runs `check_approvals` on the same empty service.
It saves and reloads a plan for each revision and for teardown. A fresh
host applies the plan without the original declaration, loses a confirmation
and retries. The suite validates the receipts, checks that the next retry
has no writes and checks the live service. It requires a stable physical
key, a permission report and inputs that can be resolved in a closed plan.

Use the optional `ProviderFixture::consumer` hook to check a forecast.
The generated suite creates a second project whose title comes from the
first, then updates and replaces the first. Spelter compares the value
predicted by `.know(...)` with the one that would reach the second
project. An incorrect prediction fails before the dependent write.
The fixture tears down the pair even when that check fails.

See the same tests against [real Kubernetes ConfigMaps](../crates/spelter-kubernetes/tests/cluster.rs)
and [emulated SQS queues](../examples/jobs/tests/queue.rs). The fixture
checks resources through the service client, independent of provider
observations.

For a service-backed test, pass variables by name. These variables are
forwarded only to the compiled test executable. The launcher limits the
build environment. Native build scripts and tests can still open files
and make network requests, so use trusted dependencies and isolated
credentials.

```sh
cargo spelter test-provider --env TEST_PROFILE --env TEST_ENDPOINT -- --nocapture
```

Filtered or ignored suites with no passing test fail the command.
The [scaffold regression](../crates/cargo-spelter/tests/provider.rs) also
checks that dropping a secret, leaking an object or predicting the wrong
title fails the generated suite.
