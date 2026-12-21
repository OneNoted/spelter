# What Lean checks

Run `scripts/check proof` with Lean 4.35.0; no Mathlib is needed, and only
the axioms `propext` and `Quot.sound` are allowed. Lifecycle replay runs
offline. [Approval](../../../docs/approvals.md) with `--proof` can run Lean
during deployment.

`Lifecycle.lean` models every field and all 15 row transitions, treating
copied values as opaque JSON and grouping all errors together.

`Protocol.lean` tracks one resource, its candidates and older generations:

- An object has one physical address, an instance ID and an ownership
  state. It may be a copy bearing a resource's marks, or a child that is
  Spelter's through a parent another row of the stage holds.
- Who holds an object reads the world: a copy is the resource's own only
  while state has no confirmed identity for it.
- A save names a new generation only by an instance no object carries yet,
  and clears a recorded identity only with an adoption that would take
  every object at the address it does not own.
- Delete succeeds even at an empty address, and only where everything at
  the address is the resource's own. Release coincides with the durable
  drop or forget that leaves the object.
- A crash can occur after any event and loses the last delete receipt.

Safety covers legal paths from sound states:

- A managed object stays accounted for until deletion or release.
- Protection covers the current generation; older generations can still be
  cleaned up.
- A reservation alone never acquires an occupant. After a crash, taking
  back a released object still needs [adoption](../../../docs/providers.md).
- A resource whose object is gone with another in its place is never
  deleted. It is forgotten, confirmed or not, and the occupant stays.
- A claimed object survives every path. A foreign object, a child of
  someone else's and a copy of a confirmed generation leave only through a
  write that adoption allows, or, for a copy, the save that gave up its
  identity with that adoption.

Destroy and Delete have identical disposal events here. Collateral deletion
is outside the model.

[Recovery](Recovery.lean) checks interruptions and edited retries from
canonical single-resource starts, comparing fresh names up to renaming.
It assumes stable addresses, successful calls and no outside writes.
Recreation requires permission and the missing object must still be absent.
The availability result concerns gaps during modeled replacements only.

Replay compares Rust row transitions and per-resource effect and checkpoint
traces with Lean. Simulation separately checks refusal reasons, contents,
selection and deletion order. Even a lost consumer counts until released.

Replay omits reads, output writes and program callbacks, uses the tag for
cloud-assigned names and trusts the projection. It does not check exact
planner choices or prove Rust or provider behavior. Cross-resource order,
dependency graphs, cycles, renames across rows, saved plans and concurrency
are outside this proof. Simulation does not test concurrent deploys,
delayed visibility of writes, secret handling or client wiring.

Locks have separate tests, and [Fence](Fence.lean) covers D1. There, writes,
claims and releases are requests that can land late or never, other
clients claim, write and release, and an operator can unlock at any time.
A deploy:

- starts holding nothing and sends at most one claim per lock ID;
- holds an ID only once a read under it found the stage as the deploy last
  knew it, and writes only under that ID;
- after a write that got no answer, releases the ID before claiming a new
  one;
- may forget what it read and read again, give up an ID once a release
  shows it no longer holds the stage, and release any ID it claimed.

Every request the D1 guard sends is a step of this deploy. Reads without a
lock and creating the table are not modelled; neither changes the lock or
the stage. Under these rules, every write that changes the stage was
computed from what the stage held. Two examples lose an update: reading an
ID again without releasing it, and claiming an ID twice. A claim that lands
after the deploy released its IDs and stopped leaves the stage locked under
an ID nobody holds; nothing is written under it, and the model says nothing
about that lock.
