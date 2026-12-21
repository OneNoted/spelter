import Protocol
set_option warningAsError true
namespace Spelter

inductive Mode where
  | create | recreate | update | rename | replace | record | reissue
  deriving DecidableEq

structure Request where
  mode : Mode
  id : Nat
  revision : Nat
  target : Target
  first : Bool
  removal : OnRemoval
  protect : Bool
  permission : Adoption
  deriving DecidableEq

abbrev Program := Option Request

def dispose (w : World) (s : Saved) (x : Target) (next : Option Saved) : List Event :=
  if s.removal.retains then [.release x next]
  else if replaced w x then [.abandon x next]
  else [.delete x, .save next]

theorem deleteOrDestroy (w : World) (s : Saved) (x : Target) (n : Option Saved) :
    dispose w {s with removal := .delete} x n =
    dispose w {s with removal := .destroy} x n := by rfl

def holding (w : World) (s : Saved) : World := { w with row := some s, deleted := none }

def drain (w : World) (s : Saved) : List Old → Saved × World × List Event
  | [] => (s, w, [])
  | a :: as =>
    let next := dropOld s a.name
    let es := dispose (holding w s) s a.name (some next)
    let (last, after, tail) := drain (run (holding w s) es) next as
    (last, after, es ++ tail)

def finish (w : World) (s : Saved) (d : Request) : List Event :=
  let (ready, cleaned, early) := drain w s (s.old.filter Old.first)
  let live := { ready with status := .live, revision := d.revision,
                           removal := d.removal, protect := d.protect, confirmed := true }
  let write := Event.apply ready.current d.permission
  let after := perform (holding cleaned ready) write
  early ++ [write, .save (some live)] ++ (drain after live live.old).2.2

def removeAll (w : World) (s : Saved) : List Event :=
  let row := if s.removal.retains then s else {s with status := .delete}
  let (last, after, cleanup) := drain w row row.old
  (if s.removal.retains then [] else [.save (some row)]) ++ cleanup ++
    dispose (holding after last) last last.current none

def interrupted (s : Saved) := [.create, .replace, .delete].contains s.status

def intent (s : Saved) (d : Request) : Option Saved := do
  let same := s.current.address == d.target.address
  let retry := interrupted s
  let reissue := retry && same && d.mode == .reissue && s.current != d.target
  let resumeHere := retry && same && !reissue
  let replacing := if retry then !same || reissue else d.mode == .replace
  if replacing && (s.protect || d.protect) then failure
  if replacing && same && (!d.first || s.removal.retains || d.removal.retains) then failure
  if resumeHere && (s.removal.retains || d.removal.retains) &&
      s.old.any (fun a => a.first && a.name.address == s.current.address) then failure
  if !retry && !replacing && !same then failure
  let restored := s.old.find? (fun o => o.name.address == d.target.address)
  let x := if replacing then (restored.map Old.name).getD d.target else s.current
  let old := s.old.filter (·.name != x) ++
    (if x == s.current then [] else [⟨s.current, (!retry || reissue) && d.first, s.confirmed⟩])
  let status := if retry then (if s.status == .replace then Status.replace else .create)
    else if replacing then .replace else if d.mode == .recreate then .create else .update
  return { s with
           status, current := x, old, protect := s.protect || d.protect,
           revision := if status == .update then s.revision else d.revision,
           removal := if status == .update then s.removal else d.removal }

def prepare (w : World) (s : Saved) (d : Request) : Option Saved := do
  let retiring := s.old.find? fun a => a.first && a.name.address == s.current.address
  let found := w.cloud.find? (·.name.address == s.current.address)
  if let some a := retiring then
    if found.any (fun o => o.kind != .managed || o.name != a.name) then failure
    return {s with confirmed := false}
  if !decide (authorized w s.current d.permission) then failure
  return {s with confirmed := found.any (fun o => o.name == s.current && o.kind == .managed)}

def recover (w : World) (p : Program) : Option (List Event) := do
  match w.row, p with
  | none, none => return []
  | some s, none =>
    if s.protect then none else return removeAll w s
  | none, some d =>
    let s ← prepare w ⟨d.id,d.revision,.create,d.target,[],d.removal,d.protect,false⟩ d
    return .save (some s) d.permission :: finish w s d
  | some s, some d =>
    let found := w.cloud.find? (·.name.address == d.target.address)
    if s.status == .live && s.id == d.id && s.revision == d.revision &&
        s.current.address == d.target.address && found == some ⟨s.current,.managed⟩ then
      let live := {s with removal := d.removal, protect := d.protect}
      return (if s == live then [] else [.save (some live)]) ++ (drain w live live.old).2.2
    if d.mode == .recreate && !interrupted s && found == some ⟨s.current,.managed⟩ then failure
    let moved := if s.id == d.id then s else {s with id := d.id, status := reconcile s.status}
    let proposed ← intent moved d
    let next ← prepare w proposed d
    return (if moved == s then [] else [.save (some moved)]) ++
      [.save (some next) d.permission] ++ finish w next d

inductive Action where
  | create | adopt | takeBack | recreate | recreateAdopt | recreateBack | update | rename | record
  | delete | forget | later | early | reuse | lostReply
  | removeReplaced | retireReplaced | recreateCopy | removeCopy | childOfOurs | removeChild
  deriving DecidableEq

def original : Target := ⟨0,0⟩
def successor : Target := ⟨1,1⟩
def shared : Target := ⟨0,1⟩
def ourParent : Target := ⟨5,5⟩

def initial (a : Action) (removal : OnRemoval) (protect : Bool) : World :=
  let live : Saved := ⟨0,0,.live,original,[],removal,protect,true⟩
  let old : Cloud := [⟨original,.managed⟩]
  let child : Cloud := [⟨⟨0,3⟩,.child ourParent⟩]
  match a with
  | .create => ⟨none,[],none,[]⟩
  | .lostReply => ⟨some {live with status := .create, confirmed := false, removal := .delete, protect := false},old,none,[]⟩
  | .adopt => ⟨none,[⟨⟨0,2⟩,.foreign⟩],none,[]⟩
  | .takeBack => ⟨none,[⟨⟨0,2⟩,.released⟩],none,[]⟩
  | .recreate => ⟨some live,[],none,[]⟩
  | .recreateAdopt => ⟨some live,[⟨⟨0,2⟩,.foreign⟩],none,[]⟩
  | .recreateBack => ⟨some live,[⟨⟨0,2⟩,.released⟩],none,[]⟩
  | .delete => ⟨some {live with removal := if removal.retains then .delete else removal, protect := false},old,none,[]⟩
  | .forget => ⟨some {live with removal := .retain, protect := false},old,none,[]⟩
  | .reuse => ⟨some {live with removal := if removal.retains then .delete else removal, protect := false},old,none,[]⟩
  | .later | .early => ⟨some {live with protect := false},old,none,[]⟩
  | .removeReplaced => ⟨some {live with protect := false},[⟨⟨0,2⟩,.foreign⟩],none,[]⟩
  | .retireReplaced => ⟨some {live with protect := false},[⟨⟨0,2⟩,.claimed⟩],none,[]⟩
  | .recreateCopy => ⟨some live,[⟨original,.copy⟩],none,[]⟩
  | .removeCopy => ⟨some {live with protect := false},[⟨original,.copy⟩],none,[]⟩
  | .childOfOurs => ⟨none,child,none,[ourParent]⟩
  | .removeChild => ⟨some {live with protect := false},child,none,[ourParent]⟩
  | _ => ⟨some live,old,none,[]⟩

def program (a : Action) (removal : OnRemoval) (protect : Bool) : Program :=
  let base : Request := ⟨.create,0,1,original,false,removal,protect,⟨false,none⟩⟩
  match a with
  | .create | .childOfOurs => some base
  | .lostReply => some {base with mode := .reissue, target := shared, first := true, removal := .delete, protect := false}
  | .adopt => some {base with permission := ⟨false,some true⟩}
  | .takeBack => some {base with permission := ⟨true,some false⟩}
  | .recreate => some {base with mode := .recreate}
  | .recreateAdopt | .recreateCopy => some {base with mode := .recreate, permission := ⟨false,some true⟩}
  | .recreateBack => some {base with mode := .recreate, permission := ⟨true,some false⟩}
  | .update => some {base with mode := .update}
  | .rename => some {base with mode := .rename, id := 1}
  | .record => some {base with mode := .record, revision := 0, protect := !protect, removal := if removal.retains then .delete else .retain}
  | .delete | .forget | .removeReplaced | .removeCopy | .removeChild => none
  | .later | .early | .retireReplaced => some {base with
                              mode := .replace, target := successor,
                              first := a == .early, protect := false}
  | .reuse => some {base with
                              mode := .replace, target := shared, first := true,
                              removal := if removal.retains then .delete else removal, protect := false}

def settled (v : World) (p : Program) : Bool :=
  let managed := (v.cloud.filter (·.kind == .managed)).map Object.name
  match v.row, p with
  | none, none => managed.isEmpty
  | some r, some d =>
    r == ⟨d.id,d.revision,.live,d.target,[],d.removal,d.protect,true⟩ && managed == [r.current]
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
private theorem allActions (a : Action) (r : OnRemoval) (b : Bool) :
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

theorem recoveryConverges (a : Action) (r : OnRemoval) (b : Bool) (n : Nat) :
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

def replacement (o : Order) (r : OnRemoval) :=
  let a := orderAction o
  let w := initial a r false
  (w, (recover w (program a r false)).getD [])

theorem availability (o : Order) (r : OnRemoval) (valid : o = .sameAddress → r.retains = false) :
    let (w, es) := replacement o r
    let missing := gap original (if o == .sameAddress then shared else successor)
    (∃ n, missing (run w (es.take n)) = true) ↔ o ≠ .createFirst ∧ r.retains = false := by
  dsimp only
  constructor
  · rintro ⟨n,h⟩
    by_cases cond : o ≠ .createFirst ∧ r.retains = false
    · exact cond
    · have safe : prefixes (replacement o r).1
          (fun w => !gap original (if o == .sameAddress then shared else successor) w)
          (replacement o r).2 = true := by
        cases o <;> cases r <;> first | decide +kernel | simp_all [OnRemoval.retains]
      have q := eachPrefix safe n
      simp only [h, Bool.not_true, Bool.false_eq_true] at q
  · rintro ⟨ne,off⟩
    exact ⟨2, by cases o <;> cases r <;> first | contradiction | decide +kernel | simp [OnRemoval.retains] at off⟩

def forgotten := run (initial .forget .retain false) [.release original none]
def returning (p : Adoption) : Program :=
  some ⟨.create,0,1,shared,false,.delete,false,p⟩
def refused : Adoption := ⟨false,none⟩
def requested : Adoption := ⟨true,some false⟩
def returned := (recover forgotten (returning requested)).getD []
def reserved := run forgotten (returned.take 1)
#guard forgotten.row.isNone && present forgotten.cloud original
#guard (recover forgotten (returning refused)).isNone
#guard admissible forgotten returned && settled (run forgotten returned) (returning requested)
#guard reserved.cloud == forgotten.cloud && reserved.row.isSome
#guard (recover reserved (returning refused)).isNone
#guard !admissible reserved [.apply shared refused]
#guard admissible reserved [.apply shared requested]
#guard !present (run forgotten returned).cloud original
#guard (recover reserved none).any fun es =>
  admissible reserved es && run reserved es == forgotten

theorem recreationNeedsPermission (r : OnRemoval) (b : Bool) :
    let w := initial .recreateAdopt r b
    let es := (recover w (program .recreateAdopt r b)).getD []
    let pending := run w (es.take 1)
    recover w (program .recreate r b) = none ∧
    recover pending (program .recreate r b) = none ∧
    recover (initial .recreateBack r b) (program .recreate r b) = none ∧
    recover (initial .update r b) (program .recreateAdopt r b) = none := by
  cases r <;> cases b <;> decide +kernel

def occupied (k : Kind) : World := ⟨none,[⟨original,k⟩],none,[]⟩
#guard (recover (occupied .held) (returning requested)).isNone
#guard (recover (occupied .claimed) (returning ⟨true,some true⟩)).isNone
#guard (recover (occupied .foreign) (returning requested)).isNone
#guard (recover (occupied .foreign) (returning ⟨false,some true⟩)).isSome
#guard (recover forgotten (returning ⟨false,some true⟩)).isSome

def theirParent : Target := ⟨6,6⟩
def adopting : Adoption := ⟨false,some true⟩

def facing (o : Object) (confirmed : Bool) (status : Status) : World :=
  ⟨some ⟨0,0,status,original,[],.delete,false,confirmed⟩,[o],none,[ourParent]⟩

def standing (o : Object) (confirmed : Bool) : Holder × List Bool :=
  let writing := facing o confirmed (if confirmed then .update else .create)
  let removing := facing o confirmed .delete
  (holder removing original o,
    [decide (allows writing (.apply original refused)), decide (allows writing (.apply original adopting)),
     decide (allows removing (.delete original)), decide (allows removing (.abandon original none))])

#guard standing ⟨⟨0,2⟩,.foreign⟩ true == (.foreign, [false,true,false,true])
#guard standing ⟨⟨0,2⟩,.foreign⟩ false == (.foreign, [false,true,false,true])
#guard standing ⟨original,.copy⟩ true == (.foreign, [false,true,false,true])
#guard standing ⟨original,.copy⟩ false == (.ours, [true,true,true,false])
#guard standing ⟨⟨0,2⟩,.copy⟩ true == (.foreign, [false,true,false,true])
#guard standing ⟨⟨0,2⟩,.copy⟩ false == (.foreign, [false,true,false,true])
#guard standing ⟨⟨0,2⟩,.claimed⟩ true == (.claimed, [false,false,false,true])
#guard standing ⟨⟨0,2⟩,.claimed⟩ false == (.claimed, [false,false,false,true])
#guard standing ⟨⟨0,2⟩,.released⟩ true == (.generation 2, [false,true,false,true])
#guard standing ⟨⟨0,2⟩,.released⟩ false == (.generation 2, [false,true,false,true])
#guard standing ⟨⟨0,2⟩,.held⟩ true == (.generation 2, [false,false,false,true])
#guard standing ⟨⟨0,2⟩,.held⟩ false == (.generation 2, [false,false,false,true])
#guard standing ⟨⟨0,3⟩,.child ourParent⟩ true == (.ours, [true,true,true,false])
#guard standing ⟨⟨0,3⟩,.child ourParent⟩ false == (.made, [true,true,true,false])
#guard standing ⟨⟨0,3⟩,.child theirParent⟩ true == (.foreign, [false,true,false,true])
#guard standing ⟨⟨0,3⟩,.child theirParent⟩ false == (.foreign, [false,true,false,true])

def copied : World := ⟨some ⟨0,0,.live,original,[],.delete,false,true⟩,[⟨original,.copy⟩],none,[]⟩
def overwrite (p : Adoption) : List Event :=
  [.save (some ⟨0,1,.create,original,[],.delete,false,false⟩) p, .apply original refused]
#guard !admissible copied (overwrite refused)
#guard admissible copied (overwrite adopting)
#guard !admissible ⟨none,[⟨original,.copy⟩],none,[]⟩
  [.save (some ⟨0,1,.create,original,[],.delete,false,false⟩) adopting]

def planned (a : Action) (r : OnRemoval) : List Event := (recover (initial a r false) (program a r false)).getD []
def deletes (es : List Event) : Bool := es.any fun | .delete _ => true | _ => false
def forgets (es : List Event) : Bool := es.any fun | .abandon x _ => x == original | _ => false
def occupantStays (a : Action) (r : OnRemoval) : Bool :=
  (initial a r false).cloud.all (· ∈ (run (initial a r false) (planned a r)).cloud)
#guard [OnRemoval.delete, .destroy].all fun r => [Action.removeReplaced, .retireReplaced, .removeCopy].all fun a =>
  forgets (planned a r) && !deletes (planned a r) && occupantStays a r
#guard [OnRemoval.delete, .destroy].all fun r => deletes (planned .removeChild r) && !forgets (planned .removeChild r)
#guard (planned .childOfOurs .delete).contains (.apply original refused)
#guard [OnRemoval.delete, .retain, .destroy].all fun r => [true, false].all fun b =>
  (recover (initial .recreateCopy r b) (program .recreate r b)).isNone
#guard (recover ⟨none,[⟨original,.child theirParent⟩],none,[ourParent]⟩ (returning refused)).isNone
#guard (recover ⟨none,[⟨original,.child theirParent⟩],none,[ourParent]⟩ (returning adopting)).isSome

def crashed := run (initial .reuse .delete false) ((replacement .sameAddress .delete).2.take 1)
def retryKeeping : Program := some ⟨.replace,0,1,shared,true,.retain,false,requested⟩
def unsafeRetry : List Event :=
  let s : Saved := ⟨0,1,.replace,shared,[⟨original,true,true⟩],.retain,false,false⟩
  [.save (some s), .release original (some (dropOld s original)), .apply shared requested]
#guard !present (run crashed unsafeRetry).cloud original
#guard !admissible crashed unsafeRetry
#guard (recover crashed retryKeeping).isNone
#guard (recover crashed (program .reuse .delete false)).isSome

inductive Edit where
  | stay | rollback | third | remove
  deriving DecidableEq

def edited (o : Order) (e : Edit) (removal : OnRemoval) (protect adopt : Bool) : Program :=
  let fixed := o == .sameAddress
  let rev := match e with | .stay => 1 | .rollback => 0 | _ => 2
  let address := if fixed then 0 else rev
  if e == .remove then none else
    some ⟨.replace,0,rev,⟨address,2⟩,o != .createFirst,removal,protect,⟨adopt,none⟩⟩

def returnsToRelease (u : World) (p : Program) : Bool :=
  p.any fun d => u.cloud.any fun o =>
    o.kind == .released && o.name.address == d.target.address

def retrySafe (p : Program) (w : World) : Bool :=
  let u := restart w
  let plan := recover u p
  admissible u (plan.getD []) &&
    (!returnsToRelease u p || plan.isSome == p.any (fun d => d.permission.takeBack && !d.protect))

set_option maxHeartbeats 60000000 in
set_option maxRecDepth 8000 in
private theorem edits (o : Order) (r : OnRemoval) (e : Edit) (keep : OnRemoval) (lock adopt : Bool) :
    prefixes (replacement o r).1 (retrySafe (edited o e keep lock adopt)) (replacement o r).2 = true := by
  cases o <;> cases r <;> cases e <;> cases keep <;> cases lock <;> cases adopt <;> decide +kernel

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

theorem editedRetries (o : Order) (r : OnRemoval) (e : Edit) (keep : OnRemoval) (lock adopt : Bool) (n m : Nat) :
    let (w, es) := replacement o r
    let before := es.take n
    let u := restart (run w before)
    let p := edited o e keep lock adopt
    let retry := ((recover u p).getD []).take m
    Path w (before ++ retry) (run u retry) ∧
      (returnsToRelease u p = true →
        (recover u p).isSome = p.any (fun d => d.permission.takeBack && !d.protect)) := by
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
  have second := eachPrefix (edits o r e keep lock adopt) n
  unfold retrySafe at second
  simp only [admissible, Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true', beq_iff_eq] at second
  refine ⟨combine (acceptedPath (acceptedTake first n))
    (.crash (acceptedPath (acceptedTake second.1.1 m))), ?_⟩
  intro hit
  exact second.2.resolve_left (fun miss => Bool.noConfusion (hit.symm.trans miss))

theorem initialSound (a : Action) (r : OnRemoval) (b : Bool) : Sound (initial a r b) := by
  cases a <;> constructor <;>
    simp [initial, original, holds, kept, names, layout, exclusive]

end Spelter
