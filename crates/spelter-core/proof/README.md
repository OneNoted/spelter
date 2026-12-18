# What Lean checks

Run `scripts/check proof` with Lean 4.35.0. No Mathlib is needed.
The check permits only `propext` and `Quot.sound`.
The engine never calls Lean during deployment.

`Lifecycle.lean` models every field and all 15 row transitions.
It treats copied values as opaque JSON and groups all errors together.
`Protocol.lean` tracks one resource, its candidates and older generations.
An object has one physical address, an instance ID and an ownership state.
Apply replaces the occupant. Delete succeeds even at an empty address.
Release coincides with the durable drop or forget that leaves the object.
A crash can occur after any event and loses the last delete receipt.

## Theorems

- `wellFormed` preserves distinct current and retired instance IDs.
- `protectedRow` preserves the current ID and lets only confirm or record lift protection.
- `initialSound` checks the starting conditions of every modeled action.
- `acceptedPath` turns an accepted event list into a legal execution.
- `traceSound` checks the starting assumptions as well as the execution.
- `splitPath` gives a legal prefix and continuation at every crash point.
- `noOrphan` keeps every managed object named in the durable row.
- `releaseOnly` locates the release and the preceding retained checkpoint.
- `releasedSurvives` preserves a released object across further deployments.
- `retainedSurvives` keeps the object present until a save turns retention off.
- `noDestruction` also excludes temporary deletion and overwrite by another owner.
- `protectedCurrent` bars replacement and removal until a live save lifts protection.
  Cleanup of a different generation can still proceed.
- `retiredExit` requires deletion or release to lose the last reference.
  A rollback may instead restore a retired instance as current.
- `recoveryConverges` reaches the same clean row and cloud after any one crash.
- `editedRetries` checks every prefix of a replacement and its changed retry.
- `availability` finds a gap only in a nonretaining delete-first replacement.

## Scope

Safety holds for arbitrary legal paths from sound states.
`Recovery.lean` checks 11 actions from canonical single-resource starts.
It compares projected rows with fresh names fixed up to renaming.
It assumes stable addresses, successful calls and no outside writes.
Retries can change policy, roll back, pick a third target or remove the row.
The model refuses reuse of a released name. Rust lacks that history.
The ignored regional retry regression shows where stack ownership falls short.

Rust was tested equal to the model on 66,118 recorded triples and 26,164 enumerated ones.
The latter cross 211 row shapes with 124 transitions, up to two retired instances.
Both cross the three removal choices: delete, retain, and destroy, which the model sees as not retaining.
The native executable reads one JSON pair per line and returns a row, absence or error.
The test also checks 81,476 per-resource traces against the event rules.
This samples writes and provider effects, including interrupted deployments.
It omits reads, empty traces, output writes and program callbacks.
It uses the tag for cloud-assigned names and trusts the projection.
It does not check exact planner choices or prove Rust or provider behavior.
Cross-resource order, dependency graphs, cycles, renames across rows,
saved plans and concurrency remain simulation coverage only.
