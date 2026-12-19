import Lean.Data.Json

set_option warningAsError true
#guard Lean.versionString == "4.35.0"

namespace Spelter
open Lean (FromJson ToJson)

/- Opaque values are canonical JSON strings. step only copies these, or
   compares them for equality. In particular an absent observation differs
   from an observation of JSON null. Versions come from Rust u32s. -/
abbrev Payload := String

inductive Status where
  | live | create | replace | update | delete
  deriving BEq, DecidableEq, FromJson, ToJson

inductive OnRemoval where
  | delete | retain | destroy
  deriving DecidableEq, FromJson, ToJson

def OnRemoval.retains (r : OnRemoval) := r == .retain

structure Link where
  resource : String
  rest : Payload
  deriving BEq, FromJson, ToJson

structure Attempt where
  key : String -- instance, not physical address
  version : Nat
  naming : Option String
  provider : Payload
  destination : Option String
  secrets : Payload
  props : Payload
  given : Payload
  attrs : Option Payload
  upstream : List String
  deriving FromJson, ToJson

structure Generation where
  data : Attempt
  encrypted : Option Payload
  access : Option Payload
  joined : Option Payload
  deriving FromJson, ToJson

structure Retired where
  key : String
  version : Nat
  naming : Option String
  provider : Payload
  destination : Option String
  props : Payload
  attrs : Option Payload
  upstream : List String
  first : Bool
  deriving FromJson, ToJson

structure Row where
  approval : Option String
  defaultProvider : Bool
  links : List Link
  id : String
  kind : String
  origin : Option String
  status : Status
  removal : OnRemoval
  protect : Bool
  current : Generation
  retired : List Retired
  deriving FromJson, ToJson

structure RecordData where
  defaultProvider : Bool
  links : List Link
  joined : Option Payload
  destination : Option String
  secrets : Payload
  props : Payload
  given : Payload
  upstream : List String
  removal : OnRemoval
  protect : Bool
  deriving FromJson, ToJson

inductive Transition where
  | rename (id : String)
  | upgrade (kind : String) (version : Nat) (props : Payload) (links : List Link)
  | upgradeRetired (key : String) (version : Nat) (props : Payload)
  | redirect (ids : List (String × String))
  | checkpoint (approval : Option String)
  | create (defaultProvider : Bool) (id kind : String) (origin : Option String)
      (removal : OnRemoval) (protect : Bool) (generation : Attempt)
  | resume (first : Bool) (generation : Attempt) (removal : OnRemoval) (protect : Bool)
  | recreate (generation : Attempt) (removal : OnRemoval) (protect : Bool)
  | update (upstream : List String) (protect : Bool)
  | replace (generation : Attempt) (first : Bool) (removal : OnRemoval)
  | confirm (recorded : RecordData) (encrypted access : Option Payload) (attrs : Payload)
  | record (recorded : RecordData)
  | drop (key : String)
  | delete
  | forget
  deriving FromJson, ToJson

-- Compare UTF-8 bytes directly as Rust does. This also keeps String
-- iteration and its dependency on Classical.choice out of the proof.
def bytes (s : String) := s.toUTF8.data.toList.map UInt8.toNat

def validId (s : String) : Bool :=
  ((bytes s).splitOn 47).all fun part =>
    !part.isEmpty && part.all fun b =>
      (Char.ofNat b).isAlphanum || (bytes "-_.").contains b

def reconcile (s : Status) := if s == .live then Status.update else s

def Attempt.retire (a : Attempt) (first : Bool) : Retired :=
  ⟨a.key, a.version, a.naming, a.provider, a.destination, a.props, a.attrs, a.upstream, first⟩

def start (r : Row) (s : Status) (g : Attempt) (removal : OnRemoval) (protect first : Bool) : Row :=
  let old := r.current.data
  { r with status := s, removal, protect := r.protect || protect, current := ⟨g, none, none, none⟩
           retired := r.retired.filter (·.key != g.key) ++
             (if old.key == g.key then [] else [old.retire first]) }

def record (r : Row) (d : RecordData) : Row :=
  let a := { r.current.data with
    destination := d.destination, secrets := d.secrets,
    props := d.props, given := d.given, upstream := d.upstream }
  { r with links := d.links, defaultProvider := d.defaultProvider, removal := d.removal
           protect := d.protect, current := { r.current with data := a, joined := d.joined } }

def upgradeOld (key : String) (v : Nat) (p : Payload) : List Retired → Option (List Retired)
  | [] => none
  | a :: rest =>
    if a.key == key && a.version < v then some ({ a with version := v, props := p } :: rest)
    else (upgradeOld key v p rest).map (a :: ·)

-- The wire format distinguishes rejection, removal and a saved checkpoint.
inductive Result where
  | error | absent | saved (row : Row)
  deriving ToJson

def save (r : Row) := Result.saved { r with approval := none }

def step : Option Row → Transition → Result
  | none, .create dp id kind origin removal protect a =>
    save ⟨none, dp, [], id, kind, origin, .create, removal, protect, ⟨a, none, none, none⟩, []⟩
  | none, _ | some _, .create .. => .error
  | some r, .checkpoint approval => .saved { r with approval }
  | some r, .rename id =>
    if id != r.id && validId id then
      let name := fun n => n <|> some r.id
      let a := { r.current.data with naming := name r.current.data.naming }
      save { r with id, status := reconcile r.status, current := { r.current with data := a }
                    retired := r.retired.map fun x => { x with naming := name x.naming } }
    else .error
  | some r, .upgrade kind v props links =>
    if !kind.isEmpty && v >= r.current.data.version &&
        (kind != r.kind || v > r.current.data.version) then
      let a := { r.current.data with version := v, props }
      save { r with kind, links, status := reconcile r.status, current := { r.current with data := a } }
    else .error
  | some r, .upgradeRetired key v props =>
    match upgradeOld key v props r.retired with
    | none => .error
    | some retired => save { r with retired }
  | some r, .redirect ids =>
    let redirect := fun id => (ids.lookup id).getD id
    let edges := fun (xs : List String) => (xs.map redirect).eraseDups.mergeSort (fun a b => !(bytes b).lex (bytes a))
    let links := r.links.map fun l => { l with resource := redirect l.resource }
    let a := { r.current.data with upstream := edges r.current.data.upstream }
    let old := r.retired.map fun x => { x with upstream := edges x.upstream }
    if links == r.links && a.upstream == r.current.data.upstream &&
        old.map Retired.upstream == r.retired.map Retired.upstream then .saved r
    else save { r with links, current := { r.current with data := a }, retired := old }
  | some r, .resume first a removal protect =>
    if (!r.protect || r.current.data.key == a.key) &&
        (!first || r.current.data.key == a.key || !r.retired.any Retired.first) &&
        [.create, .replace, .delete].contains r.status then
      save (start r (if r.status == .replace then .replace else .create) a removal protect first)
    else .error
  | some r, .recreate a removal protect =>
    let c := r.current.data
    if [.live, .update].contains r.status && a.key == c.key && a.provider == c.provider &&
        a.naming == c.naming && a.attrs.isNone then
      save (start r .create a removal protect false)
    else .error
  | some r, .update upstream protect =>
    if [.live, .update].contains r.status then
      let us := upstream.foldl (fun xs x => if xs.contains x then xs else xs ++ [x]) r.current.data.upstream
      let a := { r.current.data with upstream := us }
      save { r with status := .update, protect := r.protect || protect, current := { r.current with data := a } }
    else .error
  | some r, .replace a first removal =>
    if !r.protect && [.live, .update].contains r.status then
      save (start r .replace a removal false first)
    else .error
  | some r, .confirm d encrypted access attrs =>
    if [.create, .replace, .update].contains r.status then
      let n := record r d
      save { n with status := .live, current := ⟨{ n.current.data with attrs := some attrs }, encrypted, access, d.joined⟩ }
    else .error
  | some r, .record d => if r.status == .live then save (record r d) else .error
  | some r, .drop key =>
    if r.retired.any (·.key == key) then save { r with retired := r.retired.filter (·.key != key) }
    else .error
  | some r, .delete => if !r.protect then save { r with status := .delete } else .error
  | some r, .forget => if !r.protect && r.retired.isEmpty then .absent else .error

-- The row machine stores the policy verbatim. It never branches on it.
-- In particular, substituting Destroy for Delete commutes with every step,
-- including rejected transitions and changes to a different policy.
def Row.mapRemoval (f : OnRemoval → OnRemoval) (r : Row) : Row :=
  { r with removal := f r.removal }

def Transition.mapRemoval (f : OnRemoval → OnRemoval) : Transition → Transition
  | .create dp id k o r p a => .create dp id k o (f r) p a
  | .resume first a r p => .resume first a (f r) p
  | .recreate a r p => .recreate a (f r) p
  | .replace a first r => .replace a first (f r)
  | .confirm d e c a => .confirm { d with removal := f d.removal } e c a
  | .record d => .record { d with removal := f d.removal }
  | t => t

def Result.mapRemoval (f : OnRemoval → OnRemoval) : Result → Result
  | .saved r => .saved (r.mapRemoval f)
  | other => other

theorem stepPolicy (f : OnRemoval → OnRemoval) (r : Option Row) (t : Transition) :
    step (r.map (Row.mapRemoval f)) (t.mapRemoval f) = (step r t).mapRemoval f := by
  cases r <;> cases t <;>
    simp only [Option.map, Transition.mapRemoval, Row.mapRemoval, step] <;>
    first | rfl | split <;> rfl

def WellFormed (r : Row) : Prop :=
  (r.current.data.key :: r.retired.map Retired.key).Nodup

private theorem upgraded {xs ys : List Retired} {k v p} (h : upgradeOld k v p xs = some ys) :
    ys.map Retired.key = xs.map Retired.key := by
  induction xs generalizing ys with
  | nil => simp [upgradeOld] at h
  | cons a xs ih =>
    simp only [upgradeOld] at h
    split at h
    · cases h; rfl
    · cases e : upgradeOld k v p xs <;> simp [e] at h
      subst ys
      simp [ih e]

private theorem filtered (xs : List Retired) (k : String) :
    (xs.filter (·.key != k)).map Retired.key = (xs.map Retired.key).filter (· != k) := by
  rw [List.filter_map]; rfl

private theorem started {r : Row} (h : WellFormed r) (a : Attempt) (first : Bool) :
    (a.key :: ((r.retired.filter (·.key != a.key) ++
      (if r.current.data.key == a.key then [] else [r.current.data.retire first])).map Retired.key)).Nodup := by
  simp only [WellFormed, List.nodup_cons] at h
  have hn := h.2.filter (fun x => x != a.key)
  simp only [List.map_append, filtered, List.nodup_cons, List.nodup_append]
  split <;> simp_all [Attempt.retire, List.mem_filter]
  · exact hn
  · exact ⟨Ne.symm (by assumption), hn⟩

theorem wellFormed {row : Option Row} {t : Transition} {next : Row}
    (h : ∀ r, row = some r → WellFormed r) (ok : step row t = .saved next) :
    WellFormed next := by
  cases row with
  | none => cases t <;> simp [step, save] at ok; subst next; simp [WellFormed]
  | some r =>
    have hr := h r rfl
    have nd := (List.nodup_cons.mp hr).2
    cases t <;> simp only [step] at ok
    all_goals try split at ok
    all_goals try contradiction
    all_goals simp only [save, Result.saved.injEq] at ok
    all_goals subst next
    all_goals first
      | exact hr
      | exact started hr _ _
      | simp only [WellFormed, List.map_map, Function.comp_def] at *; exact hr
      | rw [WellFormed, filtered, List.nodup_cons]
        exact ⟨fun a => (List.nodup_cons.mp hr).1 (List.mem_filter.mp a).1, nd.filter _⟩
      | rename_i e; rw [WellFormed, upgraded e]; exact hr

end Spelter

#guard Spelter.validId "A/b-3._"
#guard !Spelter.validId "A//b"
#guard !Spelter.validId "A/"
#guard !Spelter.validId "Å"
#guard !Spelter.validId ""

namespace Spelter

def policyWrite : Transition → Bool
  | .record .. | .confirm .. => true
  | _ => false

-- Protection in the full row machine, independent of the executor
-- projection. Even a failed creation cannot change identities on retry.
theorem protectedRow {r : Row} (lock : r.protect = true) (t : Transition) :
    match step (some r) t with
    | .error => True
    | .absent => False
    | .saved n => n.current.data.key = r.current.data.key ∧
        (n.protect = true ∨ policyWrite t = true) := by
  generalize eq : step (some r) t = result
  cases t <;> simp only [step] at eq
  all_goals try split at eq
  all_goals subst result
  all_goals simp only [save, start, record, policyWrite, lock, Bool.true_or, true_or, or_true, and_true, and_self]
  all_goals rename_i guard
  all_goals simp only [lock, Bool.not_true, Bool.false_or, Bool.false_and, Bool.false_eq_true, Bool.and_eq_true] at guard
  · exact (eq_of_beq guard.1.1).symm
  · exact eq_of_beq guard.1.1.1.2
  all_goals contradiction

end Spelter
