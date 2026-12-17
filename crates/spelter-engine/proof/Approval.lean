import Lean.Data.Json

/- The data here is projected by the trusted host. In particular, this
   theorem does not prove that a native provider implements its contract. -/
set_option warningAsError true
#guard Lean.versionString == "4.35.0"

namespace Spelter

open Lean (FromJson)

structure Effect where
  stack : String
  stage : String
  id : String
  kind : String
  action : String
  localProvider : Bool
  configuration : Option String
  version : Nat
  destination : Option String
  target : String
  generation : String
  inputs : String
  permissions : String
  deleteFirst : Bool
  deriving FromJson, DecidableEq

structure Authorization where
  reviewed : String
  claimed : String
  approved : List Effect
  requested : List Effect
  deriving FromJson

def valid (e : Effect) : Bool :=
  ["create", "update", "replace", "delete"].contains e.action &&
  e.target != "" && e.generation != "" && e.inputs != "" && e.permissions != ""

def accepts (a : Authorization) : Bool :=
  decide (a.reviewed = a.claimed ∧ a.approved.Nodup ∧ a.requested.Nodup) &&
  a.approved.all valid && a.requested.all (fun e => a.approved.contains e)

/-- A retry may leave work out. It cannot change a single committed field,
    substitute a provider, expand permissions, or repeat a completed operation. -/
theorem exactAuthorization (a : Authorization) : accepts a = true ↔
    ((a.reviewed = a.claimed ∧ a.approved.Nodup ∧ a.requested.Nodup) ∧
     ∀ e ∈ a.approved, valid e = true) ∧
    ∀ e ∈ a.requested, e ∈ a.approved := by
  simp [accepts, List.all_eq_true]

theorem authorized {a : Authorization} (ok : accepts a = true)
    {e : Effect} (asked : e ∈ a.requested) : e ∈ a.approved :=
  ((exactAuthorization a).mp ok).2 e asked

/-- Include all earlier operations that still have a durable confirmation.
    Pending work after a lost reply must remain retryable. -/
def resumes (a : Authorization) (previous : List Effect) : Bool :=
  accepts { a with requested := previous ++ a.requested }

theorem noReplay {a : Authorization} {previous : List Effect}
    (ok : resumes a previous = true) {e : Effect} (done : e ∈ previous) :
    e ∉ a.requested := by
  have unique : (previous ++ a.requested).Nodup :=
    ((exactAuthorization _).mp ok).1.1.2.2
  exact fun asked => (List.nodup_append.mp unique).2.2 e done e asked rfl

theorem resumedAuthorization {a : Authorization} {previous : List Effect}
    (ok : resumes a previous = true) {e : Effect} (asked : e ∈ a.requested) :
    e ∈ a.approved := by
  exact authorized (a := { a with requested := previous ++ a.requested }) ok
    (List.mem_append.mpr (Or.inr asked))

/-- Composition of two checks. A receipt checked against a fresh plan
    is bounded by the original review if the fresh plan passed preflight. -/
theorem composition {plan receipt : Authorization}
    (checkedPlan : accepts plan = true) (checkedReceipt : accepts receipt = true)
    (link : receipt.approved = plan.requested)
    {e : Effect} (completed : e ∈ receipt.requested) : e ∈ plan.approved := by
  apply authorized checkedPlan
  rw [← link]
  exact authorized checkedReceipt completed

theorem noPermissionExpansion {a : Authorization} (ok : accepts a = true)
    {e : Effect} (asked : e ∈ a.requested) :
    ∃ p ∈ a.approved, p.id = e.id ∧ p.target = e.target ∧
      p.destination = e.destination ∧ p.permissions = e.permissions ∧
      p.inputs = e.inputs ∧ p.action = e.action :=
  ⟨e, authorized ok asked, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-- Preflight is allowed to shrink a review when resuming. After preflight
    every requested logical operation must have exactly one confirmation. -/
def finishes (a : Authorization) : Bool :=
  accepts a && a.approved.all (fun e => a.requested.contains e)

theorem exactCompletion {a : Authorization} (ok : finishes a = true) :
    a.approved.Nodup ∧ a.requested.Nodup ∧
    ∀ e, e ∈ a.requested ↔ e ∈ a.approved := by
  have h : accepts a = true ∧ ∀ e ∈ a.approved, e ∈ a.requested := by
    simpa [finishes, List.all_eq_true] using ok
  have distinct := ((exactAuthorization a).mp h.1).1.1.2
  exact ⟨distinct.1, distinct.2, fun e => ⟨authorized h.1, h.2 e⟩⟩

/- The runtime policy is separate from the approval. A narrower binding
   set is allowed. A statement that only looks narrower must be reviewed.
   Provider statements and import identities are canonical JSON strings. -/
structure Route where
  name : String
  pointer : String
  deriving FromJson, DecidableEq

structure Binding where
  field : String
  statement : String
  deriving FromJson, DecidableEq

structure Subject where
  id : String
  kind : String
  lookup : Bool
  localProvider : Bool
  configuration : Option String
  version : Option Nat
  destination : Option String
  target : Option String
  additional : Option String
  deriving FromJson, DecidableEq

structure Access where
  subject : Subject
  bindings : List Binding
  secrets : List Route
  imports : List Route
  deriving FromJson

structure Policy where
  format : String
  stack : String
  stage : String
  resolved : Bool
  resources : List Access
  secretOutputs : List Route
  importedOutputs : List Route
  deriving FromJson

structure Comparison where
  permitted : Policy
  requested : Policy
  deriving FromJson

def disclosed (s : Subject) : Bool :=
  s.version.isSome && s.additional.isSome && s.target.getD "" != ""

def covered (p r : Access) : Bool :=
  disclosed r.subject && decide (p.subject = r.subject) &&
  r.bindings.all p.bindings.contains &&
  r.secrets.all p.secrets.contains &&
  r.imports.all p.imports.contains

def permits (c : Comparison) : Bool :=
  let p := c.permitted
  let r := c.requested
  decide (r.format = "spelter.permissions.v1" ∧ p.format = r.format ∧
          p.stack = r.stack ∧ p.stage = r.stage) &&
  p.resolved && r.resolved &&
  r.secretOutputs.all p.secretOutputs.contains &&
  r.importedOutputs.all p.importedOutputs.contains &&
  r.resources.all (fun entry => p.resources.any (fun allowed => covered allowed entry))

theorem exactCoverage (p r : Access) : covered p r = true ↔
    (((disclosed r.subject = true ∧ p.subject = r.subject) ∧
       ∀ b ∈ r.bindings, b ∈ p.bindings) ∧
       ∀ s ∈ r.secrets, s ∈ p.secrets) ∧
       ∀ i ∈ r.imports, i ∈ p.imports := by
  simp [covered, List.all_eq_true]

theorem exactPolicy (c : Comparison) : permits c = true ↔
    (((((c.requested.format = "spelter.permissions.v1" ∧
         c.permitted.format = c.requested.format ∧
         c.permitted.stack = c.requested.stack ∧
         c.permitted.stage = c.requested.stage) ∧
       c.permitted.resolved = true) ∧ c.requested.resolved = true) ∧
       ∀ s ∈ c.requested.secretOutputs, s ∈ c.permitted.secretOutputs) ∧
       ∀ i ∈ c.requested.importedOutputs, i ∈ c.permitted.importedOutputs) ∧
       ∀ r ∈ c.requested.resources, ∃ p ∈ c.permitted.resources, covered p r = true := by
  simp [permits, List.all_eq_true, List.any_eq_true]

/-- Every named input is permitted for the exact target and field that
    receives it, including on read-only resources. -/
theorem authorizedSecret {c : Comparison} (ok : permits c = true)
    {r : Access} (member : r ∈ c.requested.resources) {s : Route} (used : s ∈ r.secrets) :
    ∃ p ∈ c.permitted.resources, p.subject = r.subject ∧ s ∈ p.secrets := by
  obtain ⟨p, hp, yes⟩ := ((exactPolicy c).mp ok).2 r member
  have h := (exactCoverage p r).mp yes
  exact ⟨p, hp, h.1.1.1.2, h.1.2 s used⟩

theorem authorizedBinding {c : Comparison} (ok : permits c = true)
    {r : Access} (member : r ∈ c.requested.resources) {b : Binding} (used : b ∈ r.bindings) :
    ∃ p ∈ c.permitted.resources, p.subject = r.subject ∧ b ∈ p.bindings := by
  obtain ⟨p, hp, yes⟩ := ((exactPolicy c).mp ok).2 r member
  have h := (exactCoverage p r).mp yes
  exact ⟨p, hp, h.1.1.1.2, h.1.1.2 b used⟩

structure Check where
  previous : List Effect
  authorization : Authorization
  receipt : Bool
  deriving FromJson

end Spelter

def main : IO UInt32 := do
  let input ← (← IO.getStdin).readToEnd
  let result := Lean.Json.parse input >>= fun json => do
    match json.getObjVal? "policy" with
    | .ok policy => return Spelter.permits (← Lean.fromJson? policy)
    | .error _ =>
        let check ← Lean.fromJson? (α := Spelter.Check) json
        if check.receipt then
          return check.previous.isEmpty && Spelter.finishes check.authorization
        return Spelter.resumes check.authorization check.previous
  match result with
  | .ok passed =>
      if passed then
        IO.println "verified"
        return 0
      return 1
  | .error _ => return 2
