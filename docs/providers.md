# Write a provider

## Start with a working crate

Set up the [launcher](../README.md#try-it) from this checkout. From a
directory where you keep projects, run

```sh
cargo spelter new provider my-cloud --sdk bundled
cd spelter-my-cloud
cargo spelter test-provider --locked
cargo run --locked --example site -- plan --json
```

The [sample](../crates/cargo-spelter/templates/site.rs) plans one project
with the sandbox client, which starts empty on each run and never contacts
a live service. Replace the client and lifecycle together, and keep an
independent fixture that catches the provider returning wrong attributes.

Generation prepares a lockfile. If Cargo rejects the project, the
destination stays empty.

By default the command uses the SDK checkout it was built from.
`--sdk /path/to/spelter` selects another checkout, and `--sdk bundled`
copies the SDK sources into `vendor/`. Use one SDK source across the app:
two copies of the same trait are incompatible types. Replace
machine-specific paths before sharing the project.

## Define the contract

Start from the [template](../crates/cargo-spelter/templates/provider.rs)
and [Provider](../crates/spelter/src/provider.rs).

- Give each operation the same stable public destination and physical key.
  Saved plans need a concrete address beyond the default instance ID.
- Report symbolic access and artifact digests from `describe`, without
  I/O. Missing disclosure fails policy checks; report no additional grants
  with `Description::bindings_only()`.
- Recheck ownership and destination on retries. Use service preconditions
  or atomic creation.
- Read private input only through secret or private wiring. Return
  confirmed attributes.
- Delete at the recorded address, guard against replacements and accept an
  object that is already gone. Paginate listings fully.
- `Error::not_ready` requests a retry.
- Before a write or deletion, read the object again and call
  `request.may_write` with what it says, returning a conflict when it
  refuses. It allows what is the resource's own, and what the engine found
  and decided to take, adoption included, while it is unchanged.

### Find the object

Return `None` if nothing stands where the object would be. Identify it by
an immutable service ID or ownership marker. If the service chooses the
ID, look up the recorded one first; if that object is gone, report what
stands at its address with `recorded: Different` and let Spelter decide.
Without recorded attributes, report whatever stands where a new object
would go. A different object needs adoption, as on a first deploy.

Report what the object says about who holds it as
[Evidence](../crates/spelter-core/src/ownership.rs), never a verdict:
Spelter decides with `judge`, the same way for every provider. Reserving a
name does not acquire it, and a crash before confirmation can need fresh
adoption. Never delete an occupant to abandon a reservation.

- `mark` and `writes`: the stack, stage, resource ID and instance marks
  read off the object, and which of them Spelter writes on what it makes.
  Set `written_by_spelter` only on evidence a person cannot copy onto
  another object; then another instance of this stack and stage is a
  generation Spelter looks up in its state: a resource that holds it is
  named in the refusal, and one no resource holds was let go earlier and
  `--adopt` takes it back.
- `recorded`: the object's own ID, UID or creation time against the
  recorded attributes. `Different` means someone made another object in
  its place: Spelter never updates or deletes it as the recorded one, and
  takes it over only through adoption. Removing the resource forgets it
  and leaves that object where it is. Where Spelter writes the instance
  and resource ID marks, `Same` keeps a confirmed object Spelter's when
  its marks are gone, as a log group whose tags were removed.
- `named_for_instance`: the name is the one generated for this instance,
  for a service that keeps no owner on its objects.
- `parent`: the object belongs to the object its declaration names, such
  as the Worker a custom domain routes to, by kind, address and marks.
  Spelter checks the parent against its state.
- `never_taken`: whom the object is held by when it is not this
  resource's and must not change hands, even with `--adopt`. Marks that
  name another stack or stage are refused the same way.

### Planning

Validate without writes, and check grants, prior state and adoption
preconditions early. Forecast only exact attributes and leave unknowns
unresolved. Recheck once inputs resolve, including private wiring at
apply. Respect protection. A missing prior object needs a new plan. For a
same-name replacement use `Forecast::replace_delete_first()` and check the
retiring instance before deleting it; the new one gets its own ID.

### Say what goes with a deletion

A service may delete more than the object a program removes, as a
namespace takes its contents. A write can delete objects too, such as the
claims a StatefulSet scale-down drops. Say in your provider's guide exactly
what it covers and which controller actions stay outside that promise.

If a provider says nothing about a deletion or write, the engine assumes it
deletes nothing else. Before relying on that, check the service's ownership
and containment rules, reclaim policies and controller actions on creates,
updates, adoptions, retries and replacements, against real objects before
and after each operation, including objects the stack did not create.

- Retain data-bearing types by default. `holds` describes direct loss
  from props. It never blocks a change. Put enforceable loss on the
  actual data holder in `contents`, even when that is the object itself.
- Report removal, replacement and handover according to what the service
  actually does. Read without writing or refusing. Use `Forecast::takes`
  for losses during updates, retries, creates or adoption. Use the service's
  dry run where available. If an earlier change can introduce loss, set
  `Forecast::recheck()` even on an apparently harmless create. Report
  self-deletion at the object's own address so a plan that keeps it refuses.
- Follow every link, including unmanaged objects. Omit disposable children
  only with evidence for each. Report each `Inside` once with its exact
  physical key and destination. Use the same address function everywhere.
  Mark `loses` narrowly. A deleting volume can hold data its claim does not.
  Name co-owners in `with` at that destination. Loss requires the last
  owner to go. An owner that releases the object must go first. Report
  other claims in `held` to prevent deletion even with consent.
- Use `acts` for opaque effects such as finalizers, on either the child or
  the deleted object itself. Naming an actor warns without blocking.
  Report blockers in `waits`, even if the service rejects immediately.
  Conditional waits apply when all named owners go at that destination.
  The plan must also remove the blocker.
- Answer `by_hand` with what somebody added to the object that no deploy puts
  right, and the command that undoes it. Every plan and drift check asks, so
  read little. Set `blocks` when the service then refuses to delete the
  object: a plan that deletes it is refused before anything changes. Tell your
  own companions apart by `ours`, the addresses state records, never by how a
  name looks. If you may not look, answer `Unseen`.
- Bound stalled reads. Give `Unseen` a stable identity and separate reason
  for forbidden or precisely bounded unknowns. Review compares identity
  alone. Return an error if you cannot bound the gap. Report `spared`
  only if the actual delete preserves everything unseen.
- Keep ordering deterministic. Plans can batch reads. Recheck before deletion,
  writes to existing objects and creates with losses or a recheck flag.
  New losses fail. Return one ordered `exists` answer per address to
  justify omissions. Other destinations and default answers count as present.

Spelter matches each object at its own destination, or at that of what it
goes with, and decides in four tiers:

1. An object the plan keeps, declares or forgets refuses the deletion,
   naming both.
2. One that holds data goes only if a deletion or write that takes it
   carries the program's word on its resource: `.destroy()` in the Rust SDK,
   recorded in state as the resource's removal choice.
3. What could not be looked into goes only with the word on the deletion
   that reports it, or on one it goes with.
4. Anything else is named under the change and goes: approving the plan is
   the consent.

For a replacement or a write, the current declaration decides what may go
with it; replacing the resource at its own address needs both the recorded
policy and the current declaration to allow deletion. For a removal or a
stage destroy, the recorded word counts. A scope's policy or a type's
default is not that word. A plan that only changes the choice says what a
later destroy would take, or why it would be refused, and refuses nothing.
A saved plan records whether it destroys the stage, and applies if it takes
what its review showed or less, where less means already gone.

Programs in every language read a provider's errors and words, so say what
to do, never a language's syntax such as a Rust method. The engine's own
refusals carry what to write as data, and each SDK words it in its
language.

### Observe objects that produce a credential

`observation()` defaults to `Observation::OnChange`: Spelter observes before
changes, on drift checks and during a forced review. `Observation::Always`
also checks every ordinary plan; the read of the recorded object can run
beside builds for the new declaration and uses the previous generation’s
props and public attributes. Choose `Observation::StateOnly` only when
recreating the resource replaces the only copy, since an external
credential would stay live and untracked.

Declare issue-once values as direct `Secret<T>` or `Option<Secret<T>>`
attribute fields and return them from apply. Observation, listings,
planning and deletion see public fields only. An in-place apply receives
the authenticated prior private attributes.

For generated private attributes, `recreate_missing()` defaults to false,
and Spelter checks for loss even on an unchanged plan. Recover the object
or rotate the credential explicitly. A protected resource keeps its name and
cannot rotate: `state delete` forgets it once its object is gone, together
with the private attributes state holds for it. State-only drift repair
cannot issue new credentials. See the [provider tests](../crates/spelter/tests/all/encrypted.rs)
and [state key setup](stacks.md#secrets).

## Share a build across declarations

Use `Output::shared(request)` across declarations, with every build option
in its equality. Each plan starts fresh. Results are public in closed
documents. Pin artifacts and verify the bytes when using them.

## Select clients without serializing credentials

Build clients lazily and read provider credentials through the service's
SDK or a provider-owned source. Keep them out of resource properties,
state, error messages, command arguments and `destination`. A client's
account identity and the token that reaches it have different lifetimes.

`.provider("west")` selects a client on one declaration, and
`provide_local_as` registers a local implementation of a named client for
`--local`. `provide` and `provide_local` configure the defaults. A
misspelled name fails before deployment.

- An alias cannot make two declarations own one physical object. With
  `destination` set to `None`, the engine treats the key as fully
  qualified, across local and remote aliases too, so separate emulators
  with overlapping names must supply distinct stable destinations.
- Keep old configurations until replacements and cleanup finish.
- Changing a client's real destination under the same name is a conflict.
  To move, give the new client a new name and review the replacement.

`spelter::profile()` reads the CLI's selection or `SPELTER_PROFILE`, and
`spelter::profile_for("SERVICE_PROFILE")` puts a service-specific variable
between the two. The provider maps a name to a configuration.

To support `cargo spelter auth status NAME`, register an `AuthProvider`
with [`contribute!`](../crates/spelter/src/contributions.rs), with setup
guidance and the names of environment variables. The check calls the
service with the default client and returns an `AuthIdentity` holding only
a public principal and optional destination. The CLI discards the
callback's errors and prints the guidance; do not log credentials in the
callback either. See the [Kubernetes check](../crates/spelter-kubernetes/src/cluster.rs).

Leave `profiles` and `login` as `None` unless your provider supports them.
`profiles` returns local names and an optional selector without running
credential helpers. `login` runs only on `auth login`, passes the requested
scopes to the native client and leaves credentials with it. Its errors are
public.

For logs, return a lazy stream, check the cutoff and return the newest
bounded history. The engine checks every source before polling and applies
the combined limit. See the [log tests](../crates/spelter/tests/all/logs.rs).

## Evolve state

Keep serialized properties compatible, with serde defaults for additive
changes, and preserve physical identity. Increment `version()` to reapply
each object once after a provider change. `upgrade(from)` returns what the
new version writes on an object version `from` recorded, which the plan
prints under the update; otherwise it says the update brings the object to
the new version. The next deploy records the new version, and a program
with an older provider refuses a stage a newer one saved. See the
[upgrade and configuration tests](../crates/spelter/tests/all/providers.rs).

Run the fixture against a disposable service first. For an existing
deployment, review the target, ownership marker and removal list before
accepting a change. The [AWS upgrade notes](aws.md#what-gets-deployed)
cover the extra Lambda and bucket requirements.

## Add a typed client

Implement [`Bindings<H>`](../crates/spelter/src/binding.rs) for a capability.
`grant` describes its resources, exact allowed operations and wiring.
`connect` receives resolved wiring in the runtime. Put a readable verb in
`may` and the real permission in `allow`. Review uses the latter.

The derive also builds a recursive `BindingContract`. At startup, Spelter
checks derived groups and tuples for missing or unexpected fields before
opening any client; a manual group can check itself. A host that runs a
separately compiled artifact can compare `Bindings::CONTRACT` with it, so
put only public metadata in the contract. Hosts whose artifact is the same
program, as Lambda's and Kubernetes' are, need no comparison.

Keep runtime clients independent of the deployment engine. A program that
finds handlers by repeating declarations must make the same choices without
deployment credentials. Check custom build flags and the resulting
artifact: a runtime flag alone cannot exclude arbitrary dependencies.

If your provider compiles an application binary, discover the
[`CargoWorkspace`](../crates/spelter/src/workspace.rs) in the application
directory and call `workspace.runtime_build(&mut command)` before adding
target-specific flags. It selects the runtime configuration and keeps
Cargo's outputs and build records apart. Use the executable path Cargo
reports, or resolve it under `workspace.target_directory()`, so the digest
pins the right program.

If a client can be built from existing bindings, derive `Bindings` on the
inputs and implement `Connector::open(self)`; a `Connected<Inputs>` field
then holds the ready client, as in [Links' Postgres login](../examples/links/src/database.rs).
For a new host, `Given::of` collects fields, `static_grants` reads literal
grants and `target` attaches a dependency to a field. For Workers see
[capabilities](cloudflare.md#capabilities).

## Prove the lifecycle against a fixture

[`check_provider`](../crates/spelter/src/testing.rs) uses the real engine.
Implement [`ProviderFixture`](../crates/cargo-spelter/templates/conformance.rs)
for a disposable account, namespace or in-memory service that starts
empty; the suite edits and deletes objects.

Test create, update and replacement against observations independent of
the provider, including foreign occupants, lost confirmations, drift, loss,
teardown and a secret canary. A generated address must recover without
adoption; a hand-picked one may need it, so declare those cases honestly.
Use a consumer to test forecasts. Run `check_approvals` against the empty
fixture too; it needs a stable address, reported access and inputs a fresh
host can resolve.

See the same tests against [real Kubernetes ConfigMaps](../crates/spelter-kubernetes/tests/cluster.rs)
and [emulated SQS queues](../examples/jobs/tests/queue.rs), where the
fixture checks resources through the service client.

`cargo spelter test-provider --env TEST_PROFILE` forwards a variable, by
name, only to the compiled test executable; the launcher limits the build
environment. Native build scripts and tests can still open files and make
network requests, so use trusted dependencies and isolated credentials. A
filter that runs no passing tests fails.
