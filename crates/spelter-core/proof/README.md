# What Lean checks

Run `scripts/check proof` with Lean 4.35.0. No Mathlib is needed.
The check permits only `propext` and `Quot.sound`.
The engine never calls Lean during deployment.

`Lifecycle.lean` models every field and all 15 row transitions.
It treats copied values as opaque JSON and groups all errors together.
`Protocol.lean` tracks one resource, its candidates and older generations.
An object has one physical address, an instance ID and an ownership state.
Delete succeeds even at an empty address. Release coincides with the
durable drop or forget that leaves the object. A crash can occur after
any event and loses the last delete receipt.

## Returning to an occupied address

The provider reports who holds the object. The engine first selects a
matching current or retired generation by address and configuration.
For a delete-first replacement that shares a slot, it checks the retiring
generation. A different occupant there stops the replacement.

| Report after selection | Decision |
| --- | --- |
| Ours | Proceed |
| Generation still held by any stage row | Refuse, even with adoption. This includes the same resource through another configuration |
| Generation held by no row | Take back if the deploy or resource requests adoption |
| Foreign | Use the resource setting if present, otherwise the deploy flag |
| Claimed | Always refuse |

A retained stage can be destroyed and deployed again. The new intent can
reserve the released address. It holds a different instance ID. Until a
permitted apply at that address, the original object stays exactly as it
was left. A crash after reservation requires fresh permission on retry.
Removing the unconfirmed attempt when another tag occupies the address
abandons the attempt without deleting the occupant. Even `Destroy` cannot
override ownership.

## Theorems

- `wellFormed` preserves distinct current and retired instance IDs.
- `protectedRow` preserves the current ID and lets only confirm or record lift protection.
- `stepPolicy` proves that relabeling removal policies commutes with every
  row step, including errors. Rust and Lean compare the original values.
- `deleteOrDestroy` gives identical disposal events for `Delete` and
  `Destroy` with the same next checkpoint. Only `Retain` releases. Changing
  policy can itself require a save. What a deletion may take with it is
  outside this model.
- `ownership` checks all four holder reports for arbitrary adoption
  settings and stage membership.
- `initialSound` checks the starting conditions of every modeled action.
- `acceptedPath` turns an accepted event list into a legal execution.
- `traceSound` checks the starting assumptions as well as the execution.
- `splitPath` gives a legal prefix and continuation at every crash point.
- `noOrphan` keeps every managed object, including one just taken back,
  named in the durable row.
- `releaseOnly` locates the release and the preceding retained checkpoint.
- `releasedSurvives` preserves the released address, instance and status
  unless an apply addresses it with adoption permission.
- `retainedSurvives` keeps an object managed or released until a save
  turns retention off or a permitted apply takes it back.
- `noDestruction` also excludes temporary deletion and overwrite by another
  owner under those conditions. Changing policy alone cannot harm a release.
- `protectedCurrent` bars replacement and removal until a live save lifts protection.
  Cleanup of a different generation can still proceed.
- `retiredExit` accounts for a lost reference by deletion, release or
  abandonment of an unconfirmed attempt. Rollback may restore it as current.
- `managedExit` requires a delete or release for an actual managed object to disappear.
- `recoveryConverges` reaches the same clean row and cloud after any one
  crash, including a crash during take-back.
- `editedRetries` checks every prefix of a replacement and its changed
  retry. In this matrix a return to a release succeeds exactly when the
  retry requests adoption and does not protect the replacement.
- `availability` finds a gap only in a nonretaining delete-first replacement.

## Scope

Safety holds for arbitrary legal paths from sound states.
`Recovery.lean` checks 14 actions from canonical single-resource starts,
three policies and both protection settings. These include making a missing
object again at an empty address and adopting a foreign or released object
at that address. `recreationNeedsPermission` checks refusal without permission,
including after a stop, and refusal if the missing object reappears. The 432 edited retries cross
three replacement orders, three starting policies, four edits, three new
policies, protection and adoption. Each checks all interruption points.
It compares projected rows with fresh names fixed up to renaming.
It assumes stable addresses, successful calls and no outside writes.

Rust agreed with Lean on 75,781 distinct recorded triples and 26,164
enumerated triples. The latter cross 211 row shapes with 124 transitions
and up to two retired instances. Both include all three removal policies.
The native executable reads one JSON request per line.

Replay also checked 134,434 per-resource traces across 77,769 deployments
and repairs and 156 direct lock probes. All 16,102 runs without lifecycle
writes check their starting states with empty event lists. The event rules
check provider effects and row writes. The simulation separately checks
the reason for a refusal, absence of writes, the complete object contents,
selection boundaries and deletion order. A lost consumer still counts at
deletion unless a retained checkpoint explicitly let it go.

Replay omits reads, output writes and program callbacks. It uses the tag
for cloud-assigned names and trusts the projection. It does not check exact
planner choices or prove Rust or provider behavior. Cross-resource order,
dependency graphs, cycles, renames across rows, saved plans and concurrency
remain simulation coverage only.

## Deliberate breakages

The original simulation caught missing update intent in 179 to 408 cases
per provider, following a stale forecast in 32 and reversed deletion order
in 152 to 263. The following experiments changed one rule at a time and
restored it before the full checks.

| Fault in the model | What failed |
| --- | --- |
| Save Delete on every creation | `stepPolicy` |
| Release on Destroy | `deleteOrDestroy`, 8 action cases, 126 edited retries and `availability` |
| Refuse all released targets | 6 convergence cases, 6 edited retries and 5 guards |
| Ignore the deploy flag on a release | 6 convergence cases, 6 edited retries and 4 guards |
| Skip authorization on rollback to revision zero | 6 edited retries |
| Allow claimed or still-held objects | `ownership` in both experiments, also `managedExit` for held objects |
| Let a different generation in without adoption | `ownership` and the induction steps for `releasedSurvives`, `managedExit` and `noDestruction` |
| Let deletion match a released tag | Induction steps for `releasedSurvives` and `noDestruction` |
| Forget the row on apply | Preservation for `noOrphan`, retention, protection and `retiredExit` |
| Drop a reference without a delete receipt | Preservation and `retiredExit` |
| Allow retained deletion or nonretaining release | `retainedSurvives` and `noDestruction`, or `releaseOnly`, respectively |
| Allow protected forget | Protection on drop |
| Start take-back with an unnamed managed object, or omit the initial naming check | `initialSound` or `traceSound`, respectively |
| Remove the shared-slot retry guard | 36 edited retries and the refusal guard |
| Disable delete-first order | `availability` |
| Delete instead of abandoning the occupied attempt | The guard that removes a crashed reservation |

Each of seeds 1, 2 and 3 caught each of the following faults independently.
The counts are failing seeds, with each run stopping at its first finding.

| Fault in the engine or simulation | What failed |
| --- | --- |
| Permit every take-back, skip ownership on interrupted rows, or skip it when no row exists | 3/3 for each. The no-adoption check and native replay both caught the write |
| Refuse all take-backs | 3/3 on rollback with adoption |
| Report the generic foreign-object conflict instead | 3/3 on the specific adoption message |
| Count a write before refusing | 3/3 on the zero-effect check |
| Drop the provider's adopting flag | 3/3 on provider effects |
| Use the logical ID for regional names after rename | 3/3 left an extra object |
| Delete instead of forgetting a retained resource | 3/3 on plan versus deployment |
| Miss a release at Drop or Forget | 3/3 each on cloud contents |
| Publish outputs on a partial return | 3/3 at the selected return |
| Exclude locks that start with a release | 3/3 on capture counts. Seed 1 captured only 289 of 352 regional deploys |

Changing Destroy to Delete only in the expected Rust output disagreed with
Lean on 2,113 of 26,164 enumerated cases. Clearing the captured deploy
flag let the simulation pass and made Lean
reject 12, 13 and 15 runs respectively. Removing partial returns passed
isolated seeds but failed the 24-seed coverage check with zero partial
returns. Counting only row-held consumers missed the lost consumer in the
focused deletion test. Counting every consumer failed its released case.
The destroy and redeploy test caught either source of adoption being
ignored, retaining on Destroy, and refusing to abandon a failed take-back.
