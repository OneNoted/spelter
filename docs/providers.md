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
with the sandbox client. Each invocation starts empty. It never contacts
a live service. Replace the client and lifecycle together. Keep an independent
fixture that can catch the provider returning wrong attributes.

Generation prepares a lockfile. A Cargo rejection leaves the destination
empty.

By default the command uses the SDK checkout it was built from when available.
`--sdk /path/to/spelter` selects another checkout. `--sdk bundled` copies
the SDK sources into `vendor/`. Use one SDK source across the app.
Two copies of the same trait are incompatible types. Replace machine-specific
paths before sharing the project.

## Define the contract

Start from the [template](../crates/cargo-spelter/templates/provider.rs)
and [Provider](../crates/spelter/src/provider.rs). Give each operation
the same stable public destination and physical key. Saved plans need a
concrete address beyond the default instance ID. Use `describe` without
I/O for symbolic access and artifact digests. Missing disclosure fails
policy checks. Report no additional grants explicitly with
`Description::bindings_only()`.

Recheck ownership and destination on retries. Use service preconditions
or atomic creation. Read private input only through secret or private
wiring. Return confirmed attributes. Delete at the recorded address,
guard against replacements and accept an already missing object.
Paginate listings fully.

`Error::not_ready` requests a retry. Before a write or a deletion, read
the object again and call `request.may_write` with what it says; return a
conflict when it refuses. It allows what is the resource's own, and what
the engine found and decided to take, adoption included, while it is
unchanged.

### Find the object

Return `None` if nothing stands where the object would be. Identify it by
an immutable service ID or ownership marker. If the service chooses the
ID, look up the one in the recorded attributes first. If that object is
gone, report what stands at its address with `recorded: Different`, and
Spelter decides.

Without recorded attributes, report whatever stands where a new object
would go. A different object requires adoption, just as on the first
deploy. Report what you can see and let Spelter check state.

Report what the object says about who holds it as
[Evidence](../crates/spelter-core/src/ownership.rs), never a verdict:
Spelter decides from it with `judge`, the same way for every provider.
Reserving a name does not acquire it. A crash before confirmation can
require fresh adoption. Never delete an occupant to abandon a reservation.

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

Validate without writes. Check grants, prior state and adoption preconditions
early. Forecast only exact attributes. Leave unknowns unresolved. Recheck
once inputs resolve, including private wiring at apply. Respect protection.
A missing prior object requires a new plan. For same-name replacement use
`Forecast::replace_delete_first()`. Check the retiring instance before
deletion. The new one gets its own ID.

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
- Bound stalled reads. Give `Unseen` a stable identity and separate reason
  for forbidden or precisely bounded unknowns. Review compares identity
  alone. Return an error if you cannot bound the gap. Report `spared`
  only if the actual delete preserves everything unseen.
- Keep ordering deterministic. Plans can batch reads. Recheck before deletion,
  writes to existing objects and creates with losses or a recheck flag.
  New losses fail. Return one ordered `exists` answer per address to
  justify omissions. Other destinations and default answers count as present.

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
Choose `Observation::StateOnly` only if recreating the resource replaces
the only copy, since an external credential would stay live and untracked.

Declare issue-once values as direct `Secret<T>` or `Option<Secret<T>>`
attribute fields. Return them from apply. Observation, listings, planning
and deletion see public fields only. An in-place apply receives authenticated
prior private attributes.

For generated private attributes, `recreate_missing()` defaults to false.
Spelter checks for loss even on an unchanged plan. Recover the object or
rotate the credential explicitly. A protected resource keeps its name, so
rotating is not open to it: `state delete` forgets it once its object is
gone, with the private attributes state holds for it. State-only drift repair cannot issue
new credentials. See the [provider tests](../crates/spelter/tests/encrypted.rs)
and [state key setup](stacks.md#secrets).

## Share a build across declarations

Use `Output::shared(request)` across declarations. Include every build
option in equality. A later plan starts fresh. Results are public in closed
documents. Pin artifacts and verify bytes at use.

## Select clients without serializing credentials

Build clients lazily. Read provider credentials using the service's SDK
or a provider-owned source. Keep them out of resource properties, state,
error messages, command arguments and `destination`. A client's account
identity and the token used to reach it have different lifetimes.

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

For logs, return a lazy stream. Check cutoff and return the newest bounded
history. The engine checks every source before polling and applies the
combined limit. See [log tests](../crates/spelter/tests/logs.rs).

## Evolve state

Keep serialized properties compatible: use serde defaults for additive
changes. Increment `version()` to reapply each object once after a provider
change. Preserve physical identity. Return from `upgrade(from)` what the
new version writes on an object version `from` recorded; the plan prints
it under that update, and otherwise says the update brings the object up
to the new version. The next deploy records the new version; a program
with an older provider refuses a stage a newer one saved. See the
[upgrade and configuration tests](../crates/spelter/tests/providers.rs).

Run the fixture against a disposable service first. For an existing
deployment, review the target, ownership marker and removal list before
accepting a change. The [AWS upgrade notes](aws.md#what-gets-deployed) cover the
additional Lambda and bucket requirements.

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

Keep runtime clients independent of the deployment engine. A program
that finds handlers by repeating declarations must replay the same choices
without deployment credentials. Check custom build flags and the resulting
artifact. A runtime flag alone cannot exclude arbitrary dependencies.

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

Test create, update and replacement against observations independent of
the provider. Include foreign occupants, lost confirmations, drift, loss,
teardown and a secret canary. A generated address must recover without
adoption. A hand-picked address may require it. Declare such cases
honestly. Use a consumer to test forecasts. Run `check_approvals` against
the empty fixture too. It needs a stable address, reported access and
inputs resolvable on a fresh host.

See the same tests against [real Kubernetes ConfigMaps](../crates/spelter-kubernetes/tests/cluster.rs)
and [emulated SQS queues](../examples/jobs/tests/queue.rs). The fixture
checks resources through the service client, independent of provider
observations.

For a service-backed test, pass variables by name. These variables are
forwarded only to the compiled test executable. The launcher limits the
build environment. Native build scripts and tests can still open files
and make network requests, so use trusted dependencies and isolated
credentials.

Use `cargo spelter test-provider --env TEST_PROFILE` to forward a selected
variable. A filter that runs no passing tests fails.
