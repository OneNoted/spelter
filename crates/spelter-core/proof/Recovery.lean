import Protocol
set_option warningAsError true
namespace Spelter

/- Planning for one resource. A program supplies the provider's proposed
   target, order and revision. Equal revisions mean equal inputs. Fresh
   tokens are fixed across comparison runs (alpha-renaming before intent).
   We assume observation, approval and provider calls eventually succeed.
   A changed request can select a retired name or a third address. -/
inductive Mode where
  | create | adopt | recreate | update | rename | replace | record
  deriving DecidableEq

structure Request where
  mode : Mode
  id : Nat
  revision : Nat
  target : Target
  first : Bool
  retain : Bool
  protect : Bool
  deriving DecidableEq

abbrev Program := Option Request

def dispose (s : Saved) (x : Target) (next : Option Saved) : List Event :=
  if s.retain then [.release x next] else [.delete x, .save next]

def drain (s : Saved) : List Old → Saved × List Event
  | [] => (s, [])
  | a :: as =>
    let next := dropOld s a.name
    let (last, tail) := drain next as
    (last, dispose s a.name (some next) ++ tail)

def finish (s : Saved) (d : Request) : List Event :=
  let (ready, early) := drain s (s.old.filter Old.first)
  let live := { ready with status := .live, revision := d.revision,
                           retain := d.retain, protect := d.protect }
  early ++ [.apply ready.current, .save (some live)] ++ (drain live live.old).2

def removeAll (s : Saved) : List Event :=
  let row := if s.retain then s else {s with status := .delete}
  let (last, cleanup) := drain row row.old
  (if s.retain then [] else [.save (some row)]) ++ cleanup ++ dispose last last.current none

def interrupted (s : Saved) := [.create, .replace, .delete].contains s.status

-- Selection precedes all writes, even a delete-first call. The same
-- physical address is not proof of the same generation.
def intent (s : Saved) (d : Request) : Option Saved := do
  let same := s.current.address == d.target.address
  let retry := interrupted s
  let resumeHere := retry && same
  let replacing := if retry then !same else d.mode == .replace
  if replacing && (s.protect || d.protect) then failure
  if replacing && same && (!d.first || s.retain || d.retain) then failure
  if resumeHere && (s.retain || d.retain) &&
      s.old.any (fun a => a.first && a.name.address == s.current.address) then failure
  if !retry && !replacing && !same then failure
  let restored := s.old.find? (fun o => o.name.address == d.target.address)
  let x := if replacing then (restored.map Old.name).getD d.target else s.current
  let old := s.old.filter (·.name != x) ++
    (if x == s.current then [] else [⟨s.current, !retry && d.first⟩])
  let status := if retry then (if s.status == .replace then Status.replace else .create)
    else if replacing then .replace else if d.mode == .recreate then .create else .update
  return { s with
           status, current := x, old, protect := s.protect || d.protect,
           revision := if status == .update then s.revision else d.revision,
           retain := if status == .update then s.retain else d.retain }

def recover (w : World) (p : Program) : Option (List Event) := do
  match w.row, p with
  | none, none => return []
  | some s, none =>
    if s.protect then none else return removeAll s
  | r, some d =>
    let found := w.cloud.find? (·.name.address == d.target.address)
    -- Intended refusal for released names. A foreign object is a separate
    -- adoption case. A reappearing drift target invalidates recreation.
    if found.any (·.kind == .released) then failure
    if found.any (·.kind == .foreign) && d.mode != .adopt then failure
    match r with
    | none =>
      let s : Saved := ⟨d.id,d.revision,.create,d.target,[],d.retain,d.protect⟩
      return .save (some s) :: finish s d
    | some s =>
      if s.status == .live && s.id == d.id && s.revision == d.revision &&
          s.current.address == d.target.address && found.isSome then
        let live := {s with retain := d.retain, protect := d.protect}
        return (if s == live then [] else [.save (some live)]) ++ (drain live live.old).2
      if d.mode == .recreate && !interrupted s && found.isSome then failure
      let moved := if s.id == d.id then s else {s with id := d.id, status := reconcile s.status}
      let next ← intent moved d
      return (if moved == s then [] else [.save (some moved)]) ++
        [.save (some next)] ++ finish next d

-- A complete set of equality patterns for a single action starting
-- quiescent. Names 0 and 1 denote distinct owners, even in the final case.
inductive Action where
  | create | adopt | recreate | update | rename | record
  | delete | forget | later | early | reuse
  deriving DecidableEq

def original : Target := ⟨0,0⟩
def successor : Target := ⟨1,1⟩
def shared : Target := ⟨0,1⟩

def initial (a : Action) (retain protect : Bool) : World :=
  let live : Saved := ⟨0,0,.live,original,[],retain,protect⟩
  let old : Cloud := [⟨original,.managed⟩]
  match a with
  | .create => ⟨none,[],none⟩
  | .adopt => ⟨none,[⟨⟨0,2⟩,.foreign⟩],none⟩
  | .recreate => ⟨some live,[],none⟩
  | .delete => ⟨some {live with retain := false, protect := false},old,none⟩
  | .forget => ⟨some {live with retain := true, protect := false},old,none⟩
  | .reuse => ⟨some {live with retain := false, protect := false},old,none⟩
  | .later | .early => ⟨some {live with protect := false},old,none⟩
  | _ => ⟨some live,old,none⟩

def program (a : Action) (retain protect : Bool) : Program :=
  let base : Request := ⟨.create,0,1,original,false,retain,protect⟩
  match a with
  | .create => some base
  | .adopt => some {base with mode := .adopt}
  | .recreate => some {base with mode := .recreate}
  | .update => some {base with mode := .update}
  | .rename => some {base with mode := .rename, id := 1}
  | .record => some {base with mode := .record, revision := 0, protect := !protect, retain := !retain}
  | .delete | .forget => none
  | .later | .early => some {base with
                              mode := .replace, target := successor,
                              first := a == .early, protect := false}
  | .reuse => some {base with
                              mode := .replace, target := shared, first := true,
                              retain := false, protect := false}

def settled (v : World) (p : Program) : Bool :=
  let managed := (v.cloud.filter (·.kind == .managed)).map Object.name
  match v.row, p with
  | none, none => managed.isEmpty
  | some r, some d =>
    r == ⟨d.id,d.revision,.live,d.target,[],d.retain,d.protect⟩ && managed == [r.current]
  | _, _ => false

def restart (w : World) : World := { w with deleted := none }

def completes (w : World) (p : Program) (v : World) : Bool :=
  match recover w p with
  | none => false
  | some es => admissible w es && run w es == v

def cuts (p : Program) (v w : World) : List Event → Bool
  | [] => completes (restart w) p v
  | e :: es => completes (restart w) p v && cuts p v (perform w e) es

def converges (w : World) (p : Program) : Bool :=
  match recover w p with
  | none => false
  | some es =>
    let v := run w es
    admissible w es && settled v p && cuts p v w es

set_option maxRecDepth 8000 in
set_option maxHeartbeats 4000000 in
private theorem allActions (a : Action) (r b : Bool) :
    converges (initial a r b) (program a r b) = true := by
  cases a <;> cases r <;> cases b <;> decide +kernel

private theorem cutAt {w es p v} (h : cuts p v w es = true) (n : Nat) :
    completes (restart (run w (es.take n))) p v = true := by
  induction es generalizing w n with
  | nil => rw [List.take_nil]; exact h
  | cons e es ih =>
    obtain ⟨here, rest⟩ := Bool.and_eq_true_iff.mp h
    cases n with
    | zero => exact here
    | succ n => exact ih rest n

-- No successful-run premise. The two deployments must exist, pass the
-- event rules and reach exactly the same cloud (including released names).
theorem recoveryConverges (a : Action) (r b : Bool) (n : Nat) :
    let w := initial a r b
    let p := program a r b
    ∃ es retry v, recover w p = some es ∧ Path w es v ∧ settled v p = true ∧
      recover (restart (run w (es.take n))) p = some retry ∧
      Path (restart (run w (es.take n))) retry v := by
  have h := allActions a r b
  unfold converges at h
  split at h
  · contradiction
  · rename_i es plan
    simp only [admissible, Bool.and_eq_true] at h
    have again := cutAt h.2 n
    unfold completes at again
    split at again
    · contradiction
    · rename_i retry resumed
      obtain ⟨ok,eq⟩ := Bool.and_eq_true_iff.mp again
      exact ⟨es,retry,_,plan,acceptedPath h.1.1.1,h.1.2,resumed,
        (eq_of_beq eq) ▸ (acceptedPath (Bool.and_eq_true_iff.mp ok).1)⟩

def prefixes (w : World) (f : World → Bool) : List Event → Bool
  | [] => f w
  | e :: es => f w && prefixes (perform w e) f es

private theorem eachPrefix {w f es} (h : prefixes w f es = true) (n : Nat) :
    f (run w (es.take n)) = true := by
  induction es generalizing w n with
  | nil => rw [List.take_nil]; exact h
  | cons e es ih =>
    obtain ⟨here, rest⟩ := Bool.and_eq_true_iff.mp h
    cases n with
    | zero => exact here
    | succ n => exact ih rest n

def present (c : Cloud) (x : Target) : Bool := c.any (·.name == x)

def gap (x y : Target) (w : World) := !present w.cloud x && !present w.cloud y

inductive Order where
  | createFirst | deleteFirst | sameAddress
  deriving DecidableEq

def orderAction : Order → Action
  | .createFirst => .later
  | .deleteFirst => .early
  | .sameAddress => .reuse

def replacement (o : Order) (r : Bool) :=
  let a := orderAction o
  let w := initial a r false
  (w, (recover w (program a r false)).getD [])

-- Compare replacements of an existing object, excluding removal and
-- recreation after external loss. Retaining at a shared key is refused.
theorem availability (o : Order) (r : Bool) (valid : o = .sameAddress → r = false) :
    let (w, es) := replacement o r
    let missing := gap original (if o == .sameAddress then shared else successor)
    (∃ n, missing (run w (es.take n)) = true) ↔ o ≠ .createFirst ∧ r = false := by
  dsimp only
  constructor
  · rintro ⟨n,h⟩
    by_cases cond : o ≠ .createFirst ∧ r = false
    · exact cond
    · have safe : prefixes (replacement o r).1
          (fun w => !gap original (if o == .sameAddress then shared else successor) w)
          (replacement o r).2 = true := by
        cases o <;> cases r <;> first | decide +kernel | simp_all
      have q := eachPrefix safe n
      simp only [h, Bool.not_true, Bool.false_eq_true] at q
  · rintro ⟨ne,rfl⟩
    exact ⟨2, by cases o <;> first | contradiction | decide +kernel⟩

-- The two original counterexamples. Retained removal leaves an object
-- with no row. Unchecked apply can overwrite even a released object.
def forgotten := run (initial .forget true false) [.release original none]
#guard forgotten.row.isNone && present forgotten.cloud original
#guard !present (perform forgotten (.apply shared)).cloud original
def crashed := run (initial .reuse false false) ((replacement .sameAddress false).2.take 1)
def retryKeeping : Program := some ⟨.replace,0,1,shared,true,true,false⟩
-- Before the resumed-target guard, a retry saved retention, dropped
-- the previous generation without deleting it, then applied the successor.
def unsafeRetry : List Event :=
  let s : Saved := ⟨0,1,.replace,shared,[⟨original,true⟩],true,false⟩
  [.save (some s), .release original (some (dropOld s original)), .apply shared]
#guard !present (run crashed unsafeRetry).cloud original
#guard !admissible crashed unsafeRetry
#guard (recover crashed retryKeeping).isNone
#guard (recover crashed (program .reuse false false)).isSome
#guard (recover forgotten (program .create false false)).isNone

inductive Edit where
  | stay | rollback | third | remove
  deriving DecidableEq

def edited (o : Order) (e : Edit) (retain protect : Bool) : Program :=
  let fixed := o == .sameAddress
  -- Each plan proposes a fresh token. Only target selection can bring an
  -- old token back. A rollback asks for the original inputs and address.
  let rev := match e with | .stay => 1 | .rollback => 0 | _ => 2
  let address := if fixed then 0 else rev
  if e == .remove then none else
    some ⟨.replace,0,rev,⟨address,2⟩,o != .createFirst,retain,protect⟩

def retrySafe (p : Program) (w : World) : Bool :=
  let u := restart w
  admissible u ((recover u p).getD [])

set_option maxHeartbeats 8000000 in
set_option maxRecDepth 8000 in
private theorem edits (o : Order) (r : Bool) (e : Edit) (keep lock : Bool) :
    prefixes (replacement o r).1 (retrySafe (edited o e keep lock)) (replacement o r).2 = true := by
  cases o <;> cases r <;> cases e <;> cases keep <;> cases lock <;> decide +kernel

private theorem acceptedTake {w es} (ok : accepted w es = true) (n : Nat) :
    accepted w (es.take n) = true := by
  induction es generalizing w n with
  | nil => rw [List.take_nil]; exact ok
  | cons e es ih =>
    cases n with
    | zero => rfl
    | succ n =>
      obtain ⟨a,b⟩ := Bool.and_eq_true_iff.mp ok
      exact Bool.and_eq_true_iff.mpr ⟨a,ih b n⟩

private theorem combine {w u v xs ys} (p : Path w xs u) (q : Path u ys v) :
    Path w (xs ++ ys) v := by
  induction p with
  | nil => exact q
  | more a _ ih => exact .more a (ih q)
  | crash _ ih => exact .crash (ih q)

-- Refusal has the empty trace. The previous action need not have made
-- any progress, or may have run its last write and lost the reply.
theorem editedRetries (o : Order) (r : Bool) (e : Edit) (keep lock : Bool) (n m : Nat) :
    let (w, es) := replacement o r
    let before := es.take n
    let u := restart (run w before)
    let retry := ((recover u (edited o e keep lock)).getD []).take m
    Path w (before ++ retry) (run u retry) := by
  have first : accepted (replacement o r).1 (replacement o r).2 = true := by
    have h := allActions (orderAction o) r false
    unfold converges at h
    unfold replacement
    split at h
    · contradiction
    · rename_i es eq
      simp only [eq, Option.getD_some]
      simp only [admissible, Bool.and_eq_true] at h
      exact h.1.1.1
  have second := eachPrefix (edits o r e keep lock) n
  exact combine (acceptedPath (acceptedTake first n))
    (.crash (acceptedPath (acceptedTake (Bool.and_eq_true_iff.mp second).1 m)))

theorem initialSound (a : Action) (r b : Bool) : Sound (initial a r b) := by
  cases a <;> constructor <;>
    simp [initial, holds, kept, names, layout, exclusive]

end Spelter
