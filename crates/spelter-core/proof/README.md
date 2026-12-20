# What Lean checks

Run `scripts/check proof` with Lean 4.35.0. No Mathlib is needed.
The check permits only `propext` and `Quot.sound`.
Lifecycle replay runs offline. [Approval](../../../docs/approvals.md)
with `--proof` can invoke Lean during deployment.

`Lifecycle.lean` models every field and all 15 row transitions.
It treats copied values as opaque JSON and groups all errors together.
`Protocol.lean` tracks one resource, its candidates and older generations.
An object has one physical address, an instance ID and an ownership state.
Delete succeeds even at an empty address. Release coincides with the
durable drop or forget that leaves the object. A crash can occur after
any event and loses the last delete receipt.

Safety covers legal paths from sound states. A managed object must remain
accounted for until deletion or release. Protection covers the current
generation. Cleanup of older generations can proceed. A reservation alone
never acquires an occupant. After a crash, taking back a released object
still needs [adoption](../../../docs/providers.md). Abandoning an
unconfirmed attempt leaves a different occupant alone. Destroy and Delete
have identical disposal events here. Collateral deletion is outside the model.

[Recovery](Recovery.lean) checks interruptions and edited retries from
canonical single-resource starts, comparing fresh names up to renaming.
It assumes stable addresses, successful calls and no outside writes.
Recreation requires permission and the missing object must still be absent.
The availability result concerns gaps during modeled replacements only.

Replay compares Rust row transitions and per-resource effect and checkpoint
traces with Lean. Simulation separately checks refusal reasons, contents,
selection and deletion order. Even a lost consumer counts until released.

Replay omits reads, output writes and program callbacks. It uses the tag
for cloud-assigned names and trusts the projection. It does not check exact
planner choices or prove Rust or provider behavior. Cross-resource order,
dependency graphs, cycles, renames across rows, saved plans and concurrency
are outside this proof. Simulation does not test concurrent deploys,
delayed visibility of writes, secret handling or client wiring. Locks
have separate tests. [Fence](Fence.lean) covers D1, where a write that got
no answer can still land later: the deploy gives up that lock ID and takes
the stage under a new one before it writes again, so every write that
changes the stage was computed from what the stage held.
