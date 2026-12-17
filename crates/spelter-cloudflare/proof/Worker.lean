import Lean.Data.Json

/- The publisher runs this file directly. Its inputs are data from Rust,
   never Lean code from the application or its release directory. -/
set_option warningAsError true
#guard Lean.versionString == "4.35.0"

namespace Spelter

open Lean (FromJson)

structure Field where
  name : String
  kind : String
  deriving FromJson, DecidableEq

structure Contract where
  handler : String
  fields : List Field
  deriving FromJson, DecidableEq

structure Release where
  required : Contract
  declared : Contract
  variables : List String
  resources : List String
  deriving FromJson

def publicKinds : List String :=
  ["String", "bool", "i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64"]

/-- Requirements come from the Worker module, declarations from the native
    build, and the two name lists from the actual upload bindings. -/
def acceptsRelease (r : Release) : Bool :=
  decide (r.required = r.declared ∧
          r.variables = r.declared.fields.map Field.name ∧
          r.variables.Nodup ∧ r.resources = []) &&
  r.declared.fields.all (fun f => publicKinds.contains f.kind)

/-- Every required name appears once among the public variables, and its
    type matches the declaration. No extra names or handles can ride along.
    Rust separately checks that the actual values parse as those types. -/
theorem exactBindings (r : Release) (h : acceptsRelease r = true) :
    r.required.handler = r.declared.handler ∧
    (∀ f ∈ r.required.fields, r.variables.count f.name = 1 ∧
      f ∈ r.declared.fields ∧ f.kind ∈ publicKinds) ∧
    (∀ name ∈ r.variables, ∃ f ∈ r.required.fields, f.name = name) ∧
    r.resources = [] := by
  simp only [acceptsRelease, Bool.and_eq_true, decide_eq_true_eq,
    List.all_eq_true, List.contains_iff_mem] at h
  obtain ⟨⟨same, names, unique, empty⟩, kinds⟩ := h
  rw [same]
  refine ⟨rfl, ?_, ?_, empty⟩
  · intro f member
    refine ⟨unique.count_of_mem ?_, member, kinds f member⟩
    rw [names]
    exact List.mem_map_of_mem member
  · intro name member
    rw [names] at member
    exact List.mem_map.mp member

structure Target where
  account : String
  stack : String
  domain : String
  deriving FromJson

def Target.worker (t : Target) : String :=
  "/accounts/" ++ t.account ++ "/workers/scripts/" ++ t.stack

structure Change where
  id : String
  kind : String
  target : Option String
  action : String
  conditional : Bool
  renamed : Bool
  leftovers : Nat
  removals : Nat
  lifecycle : Bool
  grants : Nat
  properties : List String
  deriving FromJson

structure Plan where
  stack : String
  stage : String
  changes : List Change
  deriving FromJson

structure Review where
  target : Target
  release : Release
  plan : Plan
  expectedDigest : String
  deriving FromJson

def simple (c : Change) : Bool :=
  !c.conditional && !c.renamed && c.leftovers == 0 && c.removals == 0 &&
  !c.lifecycle && c.grants == 0

def mutableProps : List String :=
  ["bundle", "assets", "vars", "cpu_ms", "subrequests", "compatibility_date"]

def site (t : Target) (c : Change) : Bool :=
  simple c && c.id == "Site" && c.kind == "Cloudflare.WorkerScript" &&
  c.target == some t.worker && (c.action == "update" || c.action == "noop") &&
  c.properties.all (fun key => mutableProps.contains key)

def apex (t : Target) (c : Change) : Bool :=
  simple c && c.id == "Apex" && c.kind == "Cloudflare.CustomDomain" &&
  c.target == some t.domain && c.action == "noop"

def acceptsChanges (t : Target) : List Change → Bool
  | [a, b] => (site t a && apex t b) || (site t b && apex t a)
  | _ => false

def approve (r : Review) : Bool :=
  acceptsRelease r.release && r.plan.stack == r.target.stack &&
  r.plan.stage == "prod" && acceptsChanges r.target r.plan.changes

/-- Count a write by its requested effect, independently of the policy. -/
def writes (cs : List Change) : List Change :=
  cs.filter (fun c => c.action != "noop")

def permitted (t : Target) (c : Change) : Prop :=
    c.id = "Site" ∧ c.kind = "Cloudflare.WorkerScript" ∧
    c.action = "update" ∧ c.target = some t.worker ∧
    c.conditional = false ∧ c.renamed = false ∧ c.leftovers = 0 ∧
    c.removals = 0 ∧ c.lifecycle = false ∧ c.grants = 0 ∧
    ∀ key ∈ c.properties, key ∈ mutableProps

def confined (t : Target) (cs : List Change) : Prop :=
  writes cs = [] ∨ ∃ c, writes cs = [c] ∧ permitted t c

private theorem pair (t : Target) (s d : Change)
    (hs : site t s = true) (hd : apex t d = true) :
    confined t [s, d] ∧ confined t [d, s] := by
  simp only [site, simple, Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true',
    beq_iff_eq, List.all_eq_true, List.contains_iff_mem, and_assoc] at hs
  simp only [apex, Bool.and_eq_true, beq_iff_eq] at hd
  obtain ⟨cond, rename, old, removed, lifecycle, grants, id, kind, addr, action, props⟩ := hs
  have domain := hd.2
  rcases action with update | noop
  · constructor <;> right <;>
      refine ⟨s, ?_, id, kind, update, addr, cond, rename, old, removed, lifecycle, grants, props⟩ <;>
      simp [writes, update, domain]
  · constructor <;> left <;> simp [writes, noop, domain]

private theorem unpack (r : Review) (h : approve r = true) :
    ∃ s d, (r.plan.changes = [s, d] ∨ r.plan.changes = [d, s]) ∧
      site r.target s = true ∧ apex r.target d = true := by
  have changes := (Bool.and_eq_true _ _).mp h |>.2
  unfold acceptsChanges at changes
  split at changes
  · rename_i a b shape
    simp only [Bool.or_eq_true, Bool.and_eq_true] at changes
    rcases changes with ab | ba
    · exact ⟨a, b, .inl shape, ab⟩
    · exact ⟨b, a, .inr shape, ba⟩
  · contradiction

/-- Every approved plan is for the intended production stack and contains
    at most one write, an in-place update at its exact account and name. -/
theorem confinedWrites (r : Review) (h : approve r = true) :
    acceptsRelease r.release = true ∧ r.plan.stack = r.target.stack ∧
    r.plan.stage = "prod" ∧ confined r.target r.plan.changes := by
  obtain ⟨s, d, order, hs, hd⟩ := unpack r h
  simp only [approve, Bool.and_eq_true, beq_iff_eq] at h
  obtain ⟨⟨⟨release, stack⟩, prod⟩, _⟩ := h
  refine ⟨release, stack, prod, ?_⟩
  rcases order with sd | ds
  · rw [sd]; exact (pair _ _ _ hs hd).1
  · rw [ds]; exact (pair _ _ _ hs hd).2

/-- The expected hostname is present exactly once and stays put, even
    when the Worker itself needs no write. -/
theorem unchangedDomain (r : Review) (h : approve r = true) :
    ∃ d, r.plan.changes.filter (fun c => c.kind == "Cloudflare.CustomDomain") = [d] ∧
      d.id = "Apex" ∧ d.target = some r.target.domain ∧ d.action = "noop" := by
  obtain ⟨s, d, order, hs, hd⟩ := unpack r h
  simp only [site, apex, Bool.and_eq_true, beq_iff_eq, and_assoc] at hs hd
  obtain ⟨_, _, kind, _⟩ := hs
  obtain ⟨_, id, domain, addr, action⟩ := hd
  refine ⟨d, ?_, id, addr, action⟩
  have siteOnly : (s.kind == "Cloudflare.CustomDomain") = false := by rw [kind]; rfl
  have domainOnly : (d.kind == "Cloudflare.CustomDomain") = true := by rw [domain]; rfl
  rcases order with sd | ds
  · simp [sd, siteOnly, domainOnly]
  · simp [ds, siteOnly, domainOnly]

/-- A no-op could still clear protection or run pending cleanup.
    Check all rows, including those absent from the write list. -/
theorem noSideEffects (r : Review) (h : approve r = true) :
    ∀ c ∈ r.plan.changes, c.conditional = false ∧ c.renamed = false ∧
      c.leftovers = 0 ∧ c.removals = 0 ∧ c.lifecycle = false ∧ c.grants = 0 := by
  obtain ⟨s, d, order, hs, hd⟩ := unpack r h
  simp only [site, apex, Bool.and_eq_true, and_assoc] at hs hd
  intro c member
  have clean : simple c = true := by
    rcases order with sd | ds
    · simp [sd] at member
      rcases member with head | tail
      · exact head ▸ hs.1
      · exact tail ▸ hd.1
    · simp [ds] at member
      rcases member with head | tail
      · exact head ▸ hd.1
      · exact tail ▸ hs.1
  simpa only [simple, Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq, and_assoc] using clean

inductive Decision where
  | deny | unchanged | update
  deriving DecidableEq, BEq

def decidePlan (r : Review) : Decision :=
  if approve r then
    if (writes r.plan.changes).isEmpty then .unchanged else .update
  else .deny

/-- Only this decision unlocks the provider's Worker update operation. -/
theorem updateAuthorized (r : Review) (h : decidePlan r = .update) :
    acceptsRelease r.release = true ∧ r.plan.stack = r.target.stack ∧
    r.plan.stage = "prod" ∧
    ∃ c, writes r.plan.changes = [c] ∧ permitted r.target c := by
  unfold decidePlan at h
  split at h
  · rename_i approved
    obtain ⟨checked, stack, prod, bound⟩ := confinedWrites r approved
    rcases bound with none | one
    · simp [none] at h
    · exact ⟨checked, stack, prod, one⟩
  · contradiction

theorem unchangedIsReadOnly (r : Review) (h : decidePlan r = .unchanged) :
    approve r = true ∧ writes r.plan.changes = [] := by
  unfold decidePlan at h
  split at h
  · rename_i approved
    split at h
    · rename_i empty
      exact ⟨approved, List.isEmpty_iff.mp empty⟩
    · contradiction
  · contradiction

/-- Recheck the proposed provider operation, including facts that can
    change after planning. No secret values enter this projection. -/
structure Upload where
  review : Review
  target : String
  digest : String
  variables : List String
  resources : List String
  activeVersion : Bool
  workersDev : Bool
  previewUrls : Bool
  deriving FromJson

def canUpload (u : Upload) : Bool :=
  decide (decidePlan u.review = .update ∧
          u.target = u.review.target.worker ∧
          u.digest = u.review.expectedDigest ∧
          u.variables = u.review.release.variables ∧ u.resources = [] ∧
          u.activeVersion = true ∧ u.workersDev = false ∧ u.previewUrls = false)

/-- The concrete operation must be the one approved write, with the
    independently computed release digest, exact public variables and no
    handles. Repairing a URL setting or initialising a new name is excluded. -/
theorem uploadMatchesPlan (u : Upload) (h : canUpload u = true) :
    (∃ c, writes u.review.plan.changes = [c] ∧ permitted u.review.target c ∧
      c.target = some u.target) ∧
    u.digest = u.review.expectedDigest ∧
    u.review.release.required.handler = u.review.release.declared.handler ∧
    (∀ f ∈ u.review.release.required.fields, u.variables.count f.name = 1 ∧
      f ∈ u.review.release.declared.fields ∧ f.kind ∈ publicKinds) ∧
    (∀ name ∈ u.variables, ∃ f ∈ u.review.release.required.fields, f.name = name) ∧
    u.resources = [] ∧ u.activeVersion = true ∧
    u.workersDev = false ∧ u.previewUrls = false := by
  simp only [canUpload, decide_eq_true_eq] at h
  obtain ⟨approved, addr, digest, names, empty, live, dev, preview⟩ := h
  obtain ⟨checked, _, _, c, only, allowed⟩ := updateAuthorized _ approved
  obtain ⟨handler, required, declared, _⟩ := exactBindings _ checked
  rw [names, addr]
  exact ⟨⟨c, only, allowed, allowed.2.2.2.1⟩, digest, handler, required, declared, empty, live, dev, preview⟩

end Spelter

def main (args : List String) : IO UInt32 := do
  let input ← (← IO.getStdin).readToEnd
  let result := Lean.Json.parse input >>= fun json =>
    match args with
    | ["release"] => do
        let r ← Lean.fromJson? json
        pure (if Spelter.acceptsRelease r then some "verified" else none)
    | ["plan"] => do
        let r ← Lean.fromJson? json
        pure (match Spelter.decidePlan r with
          | .deny => none
          | .unchanged => some "unchanged"
          | .update => some "update")
    | ["upload"] => do
        let u ← Lean.fromJson? json
        pure (if Spelter.canUpload u then some "upload" else none)
    | _ => .error "expected release, plan or upload"
  match result with
  | .ok (some token) => IO.println token; return 0
  | .ok none => return 1
  | .error _ => return 2
