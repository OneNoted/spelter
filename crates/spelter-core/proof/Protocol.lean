import Lifecycle
set_option warningAsError true
namespace Spelter
open Lean (FromJson)

structure Target where
  address : Nat
  owner : Nat
  deriving DecidableEq, FromJson

structure Old where
  name : Target
  first : Bool
  confirmed : Bool
  deriving DecidableEq, FromJson

structure Saved where
  id : Nat
  revision : Nat
  status : Status
  current : Target
  old : List Old
  removal : OnRemoval
  protect : Bool
  confirmed : Bool
  deriving DecidableEq, FromJson

structure Adoption where
  global : Bool
  resource : Option Bool
  deriving DecidableEq, FromJson

def Adoption.takeBack (p : Adoption) := p.global || p.resource == some true

inductive Event where
  | save (row : Option Saved) (permission : Adoption := ⟨false, none⟩)
  | apply (name : Target) (permission : Adoption)
  | delete (name : Target)
  | abandon (name : Target) (row : Option Saved)
  | release (name : Target) (row : Option Saved)
  deriving DecidableEq, FromJson

inductive Kind where
  | managed | released | foreign | held | claimed | copy
  | child (parent : Target)
  deriving DecidableEq, FromJson

structure Object where
  name : Target
  kind : Kind
  deriving DecidableEq, FromJson

abbrev Cloud := List Object

structure World where
  row : Option Saved
  cloud : Cloud
  deleted : Option Target := none
  parents : List Target := []
  deriving DecidableEq

instance : FromJson World where
  fromJson? j := do
    let parents ← match j.getObjVal? "parents" with
      | .ok ps => Lean.fromJson? ps
      | .error _ => pure []
    return { row := ← j.getObjValAs? _ "row", cloud := ← j.getObjValAs? _ "cloud",
             deleted := ← j.getObjValAs? _ "deleted", parents }

#guard ((Lean.Json.parse r#"{"row":null,"cloud":[],"deleted":null}"#).bind
  (Lean.fromJson? (α := World))).toOption == some ⟨none,[],none,[]⟩
#guard ((Lean.Json.parse r#"{"row":null,"cloud":[{"name":{"address":0,"owner":3},
    "kind":{"child":{"parent":{"address":5,"owner":5}}}},{"name":{"address":1,"owner":1},"kind":"copy"}],
    "deleted":null,"parents":[{"address":5,"owner":5}]}"#).bind (Lean.fromJson? (α := World))).toOption ==
  some ⟨none,[⟨⟨0,3⟩,.child ⟨5,5⟩⟩,⟨⟨1,1⟩,.copy⟩],none,[⟨5,5⟩]⟩
#guard ((Lean.Json.parse r#"{"row":null,"cloud":[],"deleted":null,"parents":7}"#).bind
  (Lean.fromJson? (α := World))).toOption == none

inductive Holder where
  | ours | made | generation (tag : Nat) | foreign | claimed
  deriving DecidableEq

def confirmedAt (r : Option Saved) (x : Target) : Bool :=
  r.any fun s => (s.current == x && s.confirmed) || s.old.any (fun a => a.name == x && a.confirmed)

def holder (w : World) (x : Target) (o : Object) : Holder :=
  match o.kind with
  | .foreign => .foreign
  | .claimed => .claimed
  | .copy => if o.name.owner == x.owner && !confirmedAt w.row x then .ours else .foreign
  | .child p => if w.parents.contains p then (if confirmedAt w.row x then .ours else .made) else .foreign
  | .managed => if o.name.owner == x.owner then .ours else .generation o.name.owner
  | .released | .held => .generation o.name.owner

def mayTake (p : Adoption) (owned : Nat → Bool) : Holder → Bool
  | .ours | .made => true
  | .generation i => !owned i && p.takeBack
  | .foreign => p.resource.getD p.global
  | .claimed => false

theorem ownership (p : Adoption) (owned : Nat → Bool) (i : Nat) :
    mayTake p owned .ours = true ∧
    mayTake p owned .made = true ∧
    mayTake p owned (.generation i) = (!owned i && p.takeBack) ∧
    mayTake p owned .foreign = p.resource.getD p.global ∧
    mayTake p owned .claimed = false := by
  exact ⟨rfl,rfl,rfl,rfl,rfl⟩

def own (w : World) (x : Target) (o : Object) : Bool :=
  match holder w x o with
  | .ours | .made => true
  | .generation _ | .foreign | .claimed => false

def replaced (w : World) (x : Target) : Prop :=
  (∀ o ∈ w.cloud, o ≠ ⟨x,.managed⟩) ∧ ∃ o ∈ w.cloud, o.name.address = x.address ∧ own w x o = false

def names (r : Option Saved) : List Target :=
  match r with
  | none => []
  | some s => s.current :: s.old.map Old.name

def authorized (w : World) (x : Target) (p : Adoption) : Prop :=
  ∀ o ∈ w.cloud, o.name.address = x.address →
    mayTake p (fun i => o.kind == .held || (names w.row).any (·.owner == i)) (holder w x o) = true

instance (w x p) : Decidable (authorized w x p) := by unfold authorized; infer_instance

def erase (c : Cloud) (x : Target) := c.filter (·.name.address != x.address)

def leave (c : Cloud) (x : Target) :=
  c.map fun o => if o.name = x ∧ o.kind = .managed then { o with kind := .released } else o

def perform (w : World) : Event → World
  | .save r _ | .abandon _ r => { w with row := r, deleted := none }
  | .apply x _ => { w with cloud := ⟨x, .managed⟩ :: erase w.cloud x, deleted := none }
  | .delete x => { w with cloud := erase w.cloud x, deleted := some x }
  | .release x r => { w with row := r, cloud := leave w.cloud x, deleted := none }

def run (w : World) (es : List Event) := es.foldl perform w

def holds (w : World) (x : Target) := ⟨x, .managed⟩ ∈ w.cloud
def kept (w : World) (x : Target) := ⟨x, .released⟩ ∈ w.cloud

def dropOld (s : Saved) (x : Target) : Saved :=
  { s with old := s.old.filter (·.name != x) }

def remove (r : Option Saved) (x : Target) (next : Option Saved) : Prop :=
  ∃ s, r = some s ∧
    ((x ∈ s.old.map Old.name ∧ x ≠ s.current ∧ next = some (dropOld s x)) ∨
     (x = s.current ∧ s.protect = false ∧ s.old = [] ∧ next = none))

def cleanup (r : Option Saved) (x : Target) (retain : Bool) : Prop :=
  ∃ s, r = some s ∧ s.removal.retains = retain ∧
    ((x ∈ s.old.map Old.name ∧ x ≠ s.current) ∨
     (x = s.current ∧ s.protect = false ∧ s.old = [] ∧ (retain = true ∨ s.status = .delete)))

def protects (r : Option Saved) (x : Target) : Prop :=
  ∃ s, r = some s ∧ s.protect = true ∧ s.current = x

def retaining (r : Option Saved) : Prop := ∃ s, r = some s ∧ s.removal.retains = true

def exclusive (r : Option Saved) : Prop :=
  ∀ x ∈ names r, ∀ y ∈ names r, x.address = y.address → x = y

def layout (r : Option Saved) : Prop :=
  ∀ s, r = some s → (s.removal.retains = true → exclusive r) ∧
    ∀ a ∈ s.old, a.name.address = s.current.address → a.first = true

def reserve (c : Cloud) (s : Saved) : Prop :=
  (∀ x ∈ names (some s), ∀ o ∈ c, o.kind = .released → x ≠ o.name) ∧
  layout (some s)

def writing (r : Option Saved) (x : Target) : Prop :=
  ∃ s, r = some s ∧ s.current = x ∧ s.status ≠ .delete ∧ s.status ≠ .live ∧
    ∀ a ∈ s.old, a.first = false

def switching (prior : Option Saved) (s : Saved) : Prop :=
  match prior with
  | none => s.status = .create ∧ s.old = []
  | some r =>
    if s.current = r.current then s.old = r.old
    else (s.status = .replace ∨ s.status = .create) ∧ r.protect = false ∧
      ∃ first : Bool, s.old = r.old.filter (·.name != s.current) ++ [⟨r.current, first, r.confirmed⟩]

private theorem carried {r s} (move : switching r s) (x : Target) (h : x ∈ names r) :
    x ∈ names (some s) := by
  cases r with
  | none => contradiction
  | some r =>
    simp only [switching] at move
    split at move
    · rename_i eq; simpa only [names,eq,move] using h
    · obtain ⟨_,_,first,e⟩ := move
      simp only [names,List.mem_cons] at h ⊢
      by_cases eq : x = s.current
      · exact .inl eq
      · right
        rw [e, List.map_append,List.mem_append]
        rcases h with cur | old
        · exact .inr (by simp [cur])
        · obtain ⟨a,m,rfl⟩ := List.mem_map.mp old
          exact .inl (List.mem_map.mpr ⟨a,List.mem_filter.mpr ⟨m,bne_iff_ne.mpr eq⟩,rfl⟩)

def fresh (w : World) (next : Option Saved) : Prop :=
  ∀ x ∈ names next, x ∉ names w.row → ∀ o ∈ w.cloud, o.name.owner ≠ x.owner

def unconfirms (w : World) (next : Option Saved) (p : Adoption) : Prop :=
  ∀ x ∈ names next, confirmedAt w.row x = true → confirmedAt next x = false →
    ∀ o ∈ w.cloud, o.name.address = x.address → own w x o = false →
      mayTake p (fun i => o.kind == .held || (names w.row).any (·.owner == i)) (holder w x o) = true

def allows (w : World) : Event → Prop
  | .save next p =>
    ((∃ s, next = some s ∧ reserve w.cloud s ∧
        switching w.row s ∧
        (∀ prev ∈ w.row, prev.protect = true → s.current = prev.current ∧ s.status ≠ .delete ∧
          (s.protect = true ∨ s.status = .live)) ∧
        fresh w next ∧ unconfirms w next p) ∨
     (∃ x, w.deleted = some x ∧ remove w.row x next))
  | .apply x p => writing w.row x ∧ authorized w x p
  | .abandon x r => cleanup w.row x false ∧ remove w.row x r ∧ replaced w x
  | .delete x => cleanup w.row x false ∧ ∀ o ∈ w.cloud, o.name.address = x.address → own w x o
  | .release x r => cleanup w.row x true ∧ remove w.row x r

inductive Path : World → List Event → World → Prop
  | nil (w) : Path w [] w
  | more {w v es e} : allows w e → Path (perform w e) es v → Path w (e :: es) v
  | crash {w es v} : Path { w with deleted := none } es v → Path w es v

structure Sound (w : World) : Prop where
  named : ∀ x, holds w x → x ∈ names w.row
  clear : ∀ x ∈ names w.row, ∀ y, kept w y → x ≠ y
  slots : layout w.row
  receipt : ∀ x, w.deleted = some x → ¬holds w x

private theorem removed {r x n} (h : remove r x n) (y) :
    y ∈ names n ↔ y ∈ names r ∧ y ≠ x := by
  obtain ⟨s, rfl, h⟩ := h
  rcases h with ⟨_, ne, rfl⟩ | ⟨rfl, _, no, rfl⟩
  · have eq : ((s.old.filter (·.name != x)).map Old.name) =
        (s.old.map Old.name).filter (· != x) := by rw [List.filter_map]; rfl
    simp only [names, dropOld, eq, List.mem_cons, List.mem_filter, bne_iff_ne]
    exact ⟨fun h => h.elim (fun e => ⟨.inl e, e ▸ Ne.symm ne⟩)
        (fun a => ⟨.inr a.1, a.2⟩),
      fun ⟨a,b⟩ => a.elim Or.inl (fun c => .inr ⟨c,b⟩)⟩
  · simp [names, no]

private theorem left {k x y c} :
    ⟨y,k⟩ ∈ leave c x ↔
      (⟨y,k⟩ ∈ c ∧ (y = x → k ≠ .managed)) ∨
      (y = x ∧ k = .released ∧ ⟨x,Kind.managed⟩ ∈ c) := by
  simp only [leave, List.mem_map]
  constructor
  · rintro ⟨⟨a, b⟩, h, e⟩
    split at e
    · rename_i eq
      obtain ⟨rfl, rfl⟩ := eq
      cases e
      exact .inr ⟨rfl, rfl, h⟩
    · rename_i bad; cases e
      exact .inl ⟨h, fun a b => bad ⟨a,b⟩⟩
  · rintro (⟨h, ne⟩ | ⟨rfl,rfl,h⟩)
    · exact ⟨_,h, ite_eq_right (fun e => ne e.1 e.2)⟩
    · exact ⟨_,h, ite_eq_left ⟨rfl,rfl⟩⟩

private theorem afterRemove {r n x} (l : layout r) (rm : remove r x n) :
    layout n := by
  have sub (y) (h : y ∈ names n) := ((removed rm y).mp h).1
  obtain ⟨s, rfl, h⟩ := rm
  rcases h with ⟨_, _, rfl⟩ | ⟨_, _, _, rfl⟩
  · intro t eq
    cases eq
    exact ⟨fun keep a ha b hb => (l s rfl).1 keep a (sub a ha) b (sub b hb),
      fun a ha => (l s rfl).2 a (List.mem_filter.mp ha).1⟩
  · intro t eq; contradiction

private theorem preserved {w e} (h : Sound w) (a : allows w e) : Sound (perform w e) := by
  cases e with
  | save n _ =>
    rcases a with ⟨s, rfl, ⟨clear, slots⟩, sub, _⟩ | ⟨x, d, rm⟩
    · exact ⟨fun y p => carried sub y (h.named y p), fun x hx y hy => clear x hx _ hy rfl,
        slots, by simp [perform]⟩
    · exact ⟨fun y p => (removed rm y).mpr ⟨h.named y p, fun eq => h.receipt y (eq.symm ▸ d) p⟩,
        fun y hy => h.clear y ((removed rm y).mp hy).1, afterRemove h.slots rm, by simp [perform]⟩
  | abandon x n =>
    obtain ⟨_,rm,absent,_⟩ := a
    exact ⟨fun y p => (removed rm y).mpr ⟨h.named y p, fun eq => absent _ p (eq ▸ rfl)⟩,
      fun y hy => h.clear y ((removed rm y).mp hy).1, afterRemove h.slots rm, by simp [perform]⟩
  | apply x _ =>
    obtain ⟨s, eq, rfl, _⟩ := a.1
    refine ⟨?_, ?_, h.slots, by simp [perform]⟩
    · intro y p
      rcases List.mem_cons.mp p with e | old
      · cases e; simp [perform, eq, names]
      · exact h.named y (List.mem_filter.mp old).1
    · intro y hy z p
      rcases List.mem_cons.mp p with e | old
      · cases e
      · exact h.clear y hy z (List.mem_filter.mp old).1
  | delete x =>
    refine ⟨fun y p => h.named y (List.mem_filter.mp p).1,
      fun y hy z p => h.clear y hy z (List.mem_filter.mp p).1, h.slots, ?_⟩
    intro y eq p
    cases eq
    exact (bne_iff_ne.mp (List.mem_filter.mp p).2) rfl
  | release x n =>
    obtain ⟨_, rm⟩ := a
    refine ⟨?_, ?_, afterRemove h.slots rm, by simp [perform]⟩
    · intro y p
      rcases left.mp p with ⟨m,ne⟩ | ⟨_,f,_⟩
      · exact (removed rm y).mpr ⟨h.named y m, fun e => ne e rfl⟩
      · contradiction
    · intro y hy z p
      obtain ⟨mem,ne⟩ := (removed rm y).mp hy
      rcases left.mp p with ⟨m,_⟩ | ⟨rfl,_,_⟩
      · exact h.clear y mem z m
      · exact ne

private theorem soundPath {w v es} (ok : Path w es v) (h : Sound w) : Sound v := by
  induction ok with
  | nil => exact h
  | more a _ ih => exact ih (preserved h a)
  | crash _ ih => exact ih ⟨h.named, h.clear, h.slots, by simp⟩

theorem noOrphan {w v es x} (ok : Path w es v) (h : Sound w) (obj : holds v x) :
    x ∈ names v.row := (soundPath ok h).named x obj

private theorem releaseStep {w e x} (ok : allows w e)
    (new : kept (perform w e) x) (old : ¬kept w x) :
    retaining w.row ∧ holds w x ∧ ∃ n, e = .release x n := by
  cases e with
  | save | abandon => exact False.elim (old new)
  | apply =>
    rcases List.mem_cons.mp new with f | p
    · cases f
    · exact False.elim (old (List.mem_filter.mp p).1)
  | delete => exact False.elim (old (List.mem_filter.mp new).1)
  | release =>
    obtain ⟨⟨s, eq, k, _⟩,_⟩ := ok
    rcases left.mp new with ⟨p,_⟩ | ⟨rfl,_,h⟩
    · exact False.elim (old p)
    · exact ⟨⟨s,eq,k⟩, h, _, rfl⟩

theorem releaseOnly {w v es x} (ok : Path w es v) (old : ¬kept w x) (new : kept v x) :
    ∃ before after n u, es = before ++ .release x n :: after ∧ Path w before u ∧
        retaining u.row ∧ holds u x := by
  induction ok with
  | nil => contradiction
  | @more w v es e a _ ih =>
    by_cases h : ⟨x,Kind.released⟩ ∈ (perform w e).cloud
    · obtain ⟨k,m,n,rfl⟩ := releaseStep a h old
      exact ⟨[],es,n,w,rfl,.nil _,k,m⟩
    · obtain ⟨b,c,n,u,rfl,p,q⟩ := ih h new
      exact ⟨e::b,c,n,u,rfl,.more a p,q⟩
  | crash _ ih =>
    obtain ⟨b,c,n,u,eq,p,q⟩ := ih old new
    exact ⟨b,c,n,u,eq,.crash p,q⟩

def takesBack (x : Target) : Event → Prop
  | .apply y p => y.address = x.address ∧ p.takeBack = true
  | _ => False

private theorem stays {w e x} (a : allows w e) (k : kept w x) (no : ¬takesBack x e) :
    kept (perform w e) x := by
  have far (y : Target) (ne : y.address ≠ x.address) : ⟨x,Kind.released⟩ ∈ erase w.cloud y :=
    List.mem_filter.mpr ⟨k,bne_iff_ne.mpr (Ne.symm ne)⟩
  cases e with
  | save | abandon => exact k
  | release => exact left.mpr (.inl ⟨k,by simp⟩)
  | delete => exact far _ (fun eq => Bool.false_ne_true (a.2 _ k eq.symm))
  | apply y p =>
    refine List.mem_cons.mpr (.inr (far _ (fun eq => no ⟨eq,?_⟩)))
    exact (Bool.and_eq_true_iff.mp (a.2 _ k eq.symm)).2

theorem releasedSurvives {w v es x} (ok : Path w es v) (k : kept w x)
    (no : ∀ e ∈ es, ¬takesBack x e) : kept v x := by
  induction ok with
  | nil => exact k
  | more a _ ih => exact ih (stays a k (no _ (.head _))) (fun e he => no e (.tail _ he))
  | crash _ ih => exact ih k no

def liftsRetention : Event → Prop
  | .save (some s) _ => s.removal.retains = false
  | _ => False

private theorem survives {w e x} (a : allows w e) (h : Sound w)
    (k : retaining w.row) (m : holds w x) : holds (perform w e) x ∨ kept (perform w e) x := by
  obtain ⟨s,eq,t⟩ := k
  cases e with
  | save | abandon => exact .inl m
  | delete =>
    obtain ⟨⟨b,p,f,_⟩,_⟩ := a
    rw [eq] at p; cases p; simp [t] at f
  | release y =>
    by_cases hy : x = y
    · subst y; exact .inr (left.mpr (.inr ⟨rfl,rfl,m⟩))
    · exact .inl (left.mpr (.inl ⟨m,fun e => False.elim (hy e)⟩))
  | apply y _ =>
    obtain ⟨b,p,rfl,_⟩ := a.1
    have mem : b.current ∈ names w.row := by simp [p,names]
    left
    by_cases near : x.address = b.current.address
    · have e := (h.slots s eq).1 t _ (h.named x m) _ mem near
      subst x; exact List.mem_cons.mpr (.inl rfl)
    · exact List.mem_cons.mpr (.inr (List.mem_filter.mpr ⟨m,bne_iff_ne.mpr near⟩))

private theorem removePolicy {r x n} (rm : remove r x n) (k : retaining r) (y)
    (mem : y ∈ names n) : retaining n := by
  obtain ⟨s,rfl,t⟩ := k
  obtain ⟨b,eq,rest⟩ := rm
  cases eq
  rcases rest with ⟨_,_,rfl⟩ | ⟨_,_,_,rfl⟩
  · exact ⟨_, rfl, t⟩
  · contradiction

private theorem stillRetained {w e x} (a : allows w e) (k : retaining w.row)
    (nl : ¬liftsRetention e) (mem : x ∈ names (perform w e).row) :
    retaining (perform w e).row := by
  cases e with
  | apply | delete => exact k
  | save row _ =>
    cases row with
    | none => contradiction
    | some s =>
      refine ⟨s,rfl,?_⟩
      cases z : s.removal.retains
      · exact False.elim (nl z)
      · rfl
  | release => exact removePolicy a.2 k x mem
  | abandon => exact removePolicy a.2.1 k x mem

theorem retainedSurvives {w v es x} (ok : Path w es v) (h : Sound w)
    (k : retaining w.row) (m : holds w x) (no : ∀ e ∈ es, ¬liftsRetention e)
    (back : ∀ e ∈ es, ¬takesBack x e) :
    holds v x ∨ kept v x := by
  induction ok with
  | nil => exact .inl m
  | @more w v es e a p ih =>
    have next := preserved h a
    rcases survives a h k m with live | released
    · apply ih next _ live (fun f mem => no f (.tail _ mem)) (fun f mem => back f (.tail _ mem))
      exact stillRetained a k (no _ (.head _)) (next.named x live)
    · exact .inr (releasedSurvives p released (fun f mem => back f (.tail _ mem)))
  | crash _ ih => exact ih ⟨h.named,h.clear,h.slots,by simp⟩ k m no back

private theorem ownManaged {w x y} (h : own w y ⟨x,.managed⟩ = true) : x.owner = y.owner := by
  by_cases e : x.owner = y.owner
  · exact e
  · simp [own, holder, e] at h

private theorem sameTarget {x y : Target} (a : x.address = y.address) (o : x.owner = y.owner) : x = y := by
  cases x; cases y; cases a; cases o; rfl

theorem managedExit {w v es x} (ok : Path w es v) (h : Sound w)
    (live : holds w x) (gone : ¬holds v x) :
    .delete x ∈ es ∨ ∃ n, .release x n ∈ es := by
  induction ok with
  | nil => contradiction
  | crash _ ih => exact ih ⟨h.named,h.clear,h.slots,by simp⟩ live gone
  | @more w v es e a _ ih =>
    by_cases next : ⟨x,Kind.managed⟩ ∈ (perform w e).cloud
    · rcases ih (preserved h a) next gone with d | ⟨n,r⟩
      · exact .inl (.tail _ d)
      · exact .inr ⟨n,.tail _ r⟩
    cases e with
    | save | abandon => exact False.elim (next live)
    | release y n =>
      by_cases eq : x = y
      · subst y; exact .inr ⟨n,.head _⟩
      · exact False.elim (next (left.mpr (.inl ⟨live,fun e => False.elim (eq e)⟩)))
    | delete y =>
      by_cases same : x.address = y.address
      · have eq : x = y := sameTarget same (ownManaged (a.2 _ live same))
        exact .inl (by rw [eq]; exact .head _)
      · exact False.elim (next (List.mem_filter.mpr ⟨live,bne_iff_ne.mpr same⟩))
    | apply y p =>
      apply False.elim
      apply next
      apply List.mem_cons.mpr
      by_cases same : x.address = y.address
      · have take := a.2 _ live same
        have owned : (names w.row).any (·.owner == x.owner) = true :=
          List.any_eq_true.mpr ⟨x,h.named x live,Nat.beq_refl _⟩
        by_cases eq : x.owner = y.owner
        · left; cases x; cases y; congr 2
        · simp only [holder, ite_eq_right (show ¬(x.owner == y.owner) = true from fun e => eq (eq_of_beq e)),
            mayTake, owned, Bool.or_true, Bool.not_true, Bool.false_and, Bool.false_eq_true] at take
      · exact .inr (List.mem_filter.mpr ⟨live,bne_iff_ne.mpr same⟩)

def discharge (x : Target) (e : Event) : Prop :=
  e = .delete x ∨ ∃ n, e = .release x n ∨ e = .abandon x n

theorem retiredExit {w v es x} (ok : Path w es v) (old : x ∈ names w.row)
    (gone : x ∉ names v.row) :
    w.deleted = some x ∨ ∃ e ∈ es, discharge x e := by
  induction ok with
  | nil => contradiction
  | @more w v es e a _ ih =>
    by_cases mem : x ∈ names (perform w e).row
    · rcases ih mem gone with d | ⟨f,inEs,done⟩
      · cases e <;> simp [perform] at d
        subst_vars; exact .inr ⟨_, .head _, .inl rfl⟩
      · exact .inr ⟨f,by simp [inEs],done⟩
    · cases e with
      | apply | delete => exact False.elim (mem old)
      | save =>
        rcases a with ⟨_,rfl,_,sub,_⟩ | ⟨y,d,rm⟩
        · exact False.elim (mem (carried sub x old))
        · by_cases eq : x = y
          · exact .inl (eq.symm ▸ d)
          · exact False.elim (mem ((removed rm x).mpr ⟨old,eq⟩))
      | release y n =>
        by_cases eq : x = y
        · subst y; exact .inr ⟨.release x n,by simp,.inr ⟨n,.inl rfl⟩⟩
        · exact False.elim (mem ((removed a.2 x).mpr ⟨old,eq⟩))
      | abandon y n =>
        by_cases eq : x = y
        · subst y; exact .inr ⟨.abandon x n,by simp,.inr ⟨n,.inr rfl⟩⟩
        · exact False.elim (mem ((removed a.2.1 x).mpr ⟨old,eq⟩))
  | crash _ ih =>
    rcases ih old gone with f | h
    · contradiction
    · exact .inr h

def liftsProtection : Event → Prop
  | .save (some s) _ => s.status = .live ∧ s.protect = false
  | _ => False

private theorem protectedDrop {r x n y} (p : protects r x) (rm : remove r y n) :
    protects n x ∧ y ≠ x := by
  obtain ⟨s,rfl,t,rfl⟩ := p
  obtain ⟨b,eq,h⟩ := rm
  cases eq
  rcases h with ⟨_,ne,rfl⟩ | ⟨_,f,_⟩
  · exact ⟨⟨_,rfl,t,rfl⟩,ne⟩
  · simp [t] at f

private theorem protectedStep {w e x} (ok : allows w e) (p : protects w.row x)
    (no : ¬liftsProtection e) : protects (perform w e).row x ∧ ¬discharge x e := by
  cases e with
  | apply => exact ⟨p, by simp [discharge]⟩
  | delete =>
    obtain ⟨s,eq,t,rfl⟩ := p
    obtain ⟨⟨b,h,_,q⟩,_⟩ := ok
    rw [eq] at h; cases h
    rcases q with ⟨_,ne⟩ | ⟨_,f,_⟩
    · exact ⟨⟨s,eq,t,rfl⟩,by simp [discharge,ne]⟩
    · simp [t] at f
  | save =>
    refine ⟨?_, by simp [discharge]⟩
    rcases ok with ⟨s,rfl,_,_,guard,_⟩ | ⟨_,_,rm⟩
    · obtain ⟨b,eq,t,rfl⟩ := p
      obtain ⟨m,_,keep⟩ := guard b eq t
      refine ⟨s,rfl,?_,m⟩
      rcases keep with keep | live
      · exact keep
      · cases z : s.protect
        · exact False.elim (no ⟨live,z⟩)
        · rfl
    · exact (protectedDrop p rm).1
  | release =>
    obtain ⟨q,ne⟩ := protectedDrop p ok.2
    exact ⟨q,by simp [discharge,ne]⟩
  | abandon =>
    obtain ⟨q,ne⟩ := protectedDrop p ok.2.1
    exact ⟨q,by simp [discharge,ne]⟩

theorem protectedCurrent {w v es x} (ok : Path w es v) (p : protects w.row x)
    (no : ∀ e ∈ es, ¬liftsProtection e) : protects v.row x ∧ ∀ e ∈ es, ¬discharge x e := by
  induction ok with
  | nil => exact ⟨p,by simp⟩
  | more a _ ih =>
    obtain ⟨q,ne⟩ := protectedStep a p (no _ (.head _))
    obtain ⟨last,all⟩ := ih q (fun e h => no e (.tail _ h))
    exact ⟨last,by simp [ne]; exact all⟩
  | crash _ ih => exact ih p no

instance (r x n) : Decidable (remove r x n) := by unfold remove; infer_instance
instance (r x b) : Decidable (cleanup r x b) := by unfold cleanup; infer_instance
instance (r) : Decidable (exclusive r) := by unfold exclusive; infer_instance
instance (r) : Decidable (layout r) := by unfold layout; infer_instance
instance (c s) : Decidable (reserve c s) := by unfold reserve; infer_instance
instance (w x) : Decidable (replaced w x) := by unfold replaced; infer_instance
instance (r x) : Decidable (writing r x) := by unfold writing; infer_instance
instance (r s) : Decidable (switching r s) := by
  cases r <;> unfold switching <;> first | infer_instance | split <;> infer_instance
instance (w n) : Decidable (fresh w n) := by unfold fresh; infer_instance
instance (w n p) : Decidable (unconfirms w n p) := by unfold unconfirms; infer_instance
instance (w e) : Decidable (allows w e) := by cases e <;> simp only [allows] <;> infer_instance

def accepted (w : World) : List Event → Bool
  | [] => true
  | e :: es => decide (allows w e) && accepted (perform w e) es

theorem acceptedPath {w es} (ok : accepted w es = true) : Path w es (run w es) := by
  induction es generalizing w with
  | nil => exact .nil _
  | cons e es ih =>
    simp only [accepted, Bool.and_eq_true, decide_eq_true_eq] at ok
    exact .more ok.1 (ih ok.2)

def ordered (r : Option Saved) (applied : Option Target) : List Event → Bool
  | [] => true
  | .apply x _ :: es => ordered r (some x) es
  | .delete x :: es =>
    r.any (fun s => s.status == .delete || s.status == .live ||
      s.old.any (fun a => a.name == x && a.first)) && ordered r none es
  | .release _ n :: es | .abandon _ n :: es => ordered n none es
  | .save n _ :: es =>
    (!n.any (fun s => s.status == .live && !r.any (·.status == .live) &&
        applied != some s.current)) && ordered n none es

def admissible (w : World) (es : List Event) : Bool :=
  accepted w es && ordered w.row none es

def destroys (x : Target) : Event → Prop
  | .delete y => y.address = x.address
  | .apply y _ => y.address = x.address ∧ y.owner ≠ x.owner
  | _ => False

def guarded (w : World) (x : Target) := kept w x ∨ (retaining w.row ∧ holds w x)

private theorem guardStep {w e x} (ok : allows w e) (h : Sound w)
    (g : guarded w x) (no : ¬takesBack x e) : ¬destroys x e := by
  cases e with
  | apply =>
    obtain ⟨s,eq,rfl,_⟩ := ok.1
    have mem : s.current ∈ names w.row := by simp [eq,names]
    rintro ⟨same,diff⟩
    rcases g with free | ⟨⟨b,hb,t⟩,m⟩
    · exact no ⟨same,(Bool.and_eq_true_iff.mp (ok.2 _ free same.symm)).2⟩
    · exact diff (congrArg Target.owner ((h.slots b hb).1 t _ mem _ (h.named x m) same))
  | delete =>
    rcases g with free | ⟨⟨b,hb,t⟩,_⟩
    · exact fun eq => Bool.false_ne_true (ok.2 _ free eq.symm)
    · obtain ⟨⟨a,ha,f,_⟩,_⟩ := ok
      rw [hb] at ha; cases ha; simp [t] at f
  | save | release | abandon => exact id

theorem noDestruction {w v es x} (p : Path w es v) (h : Sound w) (g : guarded w x)
    (policy : kept w x ∨ ∀ e ∈ es, ¬liftsRetention e)
    (back : ∀ e ∈ es, ¬takesBack x e) :
    ∀ e ∈ es, ¬destroys x e := by
  induction p with
  | nil => simp
  | @more w v es e a p ih =>
    have now := back e (.head _)
    have rest := fun f hf => back f (List.Mem.tail e hf)
    intro f hf
    rcases List.mem_cons.mp hf with rfl | later
    · exact guardStep a h g now
    have next := preserved h a
    rcases g with k | ⟨t,m⟩
    · exact ih next (.inl (stays a k now)) (.inl (stays a k now)) rest f later
    rcases policy with k | no
    · exact ih next (.inl (stays a k now)) (.inl (stays a k now)) rest f later
    apply ih next _ (.inr (fun y hy => no y (.tail _ hy))) rest f later
    rcases survives a h t m with live | released
    · exact .inr ⟨stillRetained a t (no _ (.head _)) (next.named x live),live⟩
    · exact .inl released
  | crash _ ih => exact ih ⟨h.named,h.clear,h.slots,by simp⟩ g policy back

private theorem untouched {o c x} (m : o ∈ c) (k : o.kind ≠ .managed) : o ∈ leave c x :=
  List.mem_map.mpr ⟨o, m, ite_eq_right (fun h => k h.2)⟩

private theorem cleanupNamed {r y b} (h : cleanup r y b) : y ∈ names r := by
  obtain ⟨s, rfl, _, h⟩ := h
  rcases h with ⟨mem, _⟩ | ⟨rfl, _⟩
  · exact List.mem_cons_of_mem _ mem
  · exact List.mem_cons_self

private theorem writingNamed {r y} (h : writing r y) : y ∈ names r := by
  obtain ⟨s, rfl, rfl, _⟩ := h
  exact List.mem_cons_self

private theorem occupant {w e o} (ok : allows w e) (m : o ∈ w.cloud) (k : o.kind ≠ .managed)
    (theirs : ∀ y ∈ names w.row, y.address = o.name.address → own w y o = false) :
    o ∈ (perform w e).cloud ∨ ∃ y p, e = .apply y p ∧ y ∈ names w.row ∧
      y.address = o.name.address ∧ ∃ owned, mayTake p owned (holder w y o) = true := by
  cases e with
  | save | abandon => exact .inl m
  | release => exact .inl (untouched m k)
  | delete y =>
    refine .inl (List.mem_filter.mpr ⟨m, bne_iff_ne.mpr fun same => ?_⟩)
    have mine := theirs y (cleanupNamed ok.1) same.symm
    exact Bool.false_ne_true (mine.symm.trans (ok.2 o m same))
  | apply y p =>
    by_cases same : o.name.address = y.address
    · exact .inr ⟨y, p, rfl, writingNamed ok.1, same.symm, _, ok.2 o m same⟩
    · exact .inl (List.mem_cons.mpr (.inr (List.mem_filter.mpr ⟨m, bne_iff_ne.mpr same⟩)))

theorem claimedSurvives {w v es o} (ok : Path w es v) (k : o.kind = .claimed) (m : o ∈ w.cloud) :
    o ∈ v.cloud := by
  have theirs (w : World) (y) : holder w y o = .claimed := by simp [holder, k]
  induction ok with
  | nil => exact m
  | more a _ ih =>
    rcases occupant a m (by simp [k]) (fun y _ _ => by simp [own, theirs]) with
      here | ⟨y,_,_,_,_,_,take⟩
    · exact ih here
    · rw [theirs] at take; exact absurd take Bool.false_ne_true
  | crash _ ih => exact ih m

def outsider (w : World) (o : Object) : Prop :=
  o.kind = .foreign ∨ (∃ p, o.kind = .child p ∧ p ∉ w.parents) ∨
    (o.kind = .copy ∧ (o.name ∈ names w.row → confirmedAt w.row o.name = true))

def admits (o : Object) : Event → Prop
  | .apply y p => y.address = o.name.address ∧ p.resource.getD p.global = true
  | .save n p => o.kind = .copy ∧ o.name ∈ names n ∧ confirmedAt n o.name = false ∧
      p.resource.getD p.global = true
  | _ => False

instance (o e) : Decidable (admits o e) := by cases e <;> simp only [admits] <;> infer_instance

private theorem foreignTo {w o y} (k : outsider w o) (named : y ∈ names w.row)
    (near : y.address = o.name.address) : holder w y o = .foreign := by
  rcases k with k | ⟨p,k,out⟩ | ⟨k,confirmed⟩
  · simp [holder, k]
  · simp [holder, k, out]
  · have off : (o.name.owner == y.owner && !confirmedAt w.row y) = false := by
      by_cases same : o.name.owner = y.owner
      · have eq : y = o.name := sameTarget near same.symm
        subst eq
        rw [confirmed named, Bool.not_true, Bool.and_false]
      · rw [beq_eq_false_iff_ne.mpr same, Bool.false_and]
    simp only [holder, k, off, Bool.false_eq_true, ↓reduceIte]

private theorem anyKept {x y : Target} (ne : y ≠ x) (l : List Old) :
    (l.filter (·.name != x)).any (fun a => a.name == y && a.confirmed) =
      l.any (fun a => a.name == y && a.confirmed) := by
  induction l with
  | nil => rfl
  | cons a l ih =>
    by_cases eq : a.name = x
    · simp only [List.filter_cons, eq, bne_self_eq_false, Bool.false_eq_true, ite_false, ih,
        List.any_cons]
      have other : (x == y) = false := beq_eq_false_iff_ne.mpr (Ne.symm ne)
      simp [other]
    · simp [eq, ih]

private theorem removeConfirmed {r x n y} (rm : remove r x n) (mem : y ∈ names n) :
    confirmedAt n y = confirmedAt r y := by
  have ne := ((removed rm y).mp mem).2
  obtain ⟨s, rfl, h⟩ := rm
  rcases h with ⟨_, _, rfl⟩ | ⟨_, _, _, rfl⟩
  · simp only [confirmedAt, dropOld, Option.any_some, anyKept ne]
  · simp [names] at mem

private theorem outsiderStep {w e o} (ok : allows w e) (k : outsider w o) (m : o ∈ w.cloud)
    (keep : ¬admits o e) : outsider (perform w e) o := by
  have kept (v : World) (hp : v.parents = w.parents)
      (h : o.kind = .copy → o.name ∈ names v.row → confirmedAt v.row o.name = true) :
      outsider v o := by
    rcases k with k | ⟨p, k, out⟩ | ⟨c, _⟩
    · exact .inl k
    · exact .inr (.inl ⟨p, k, by rw [hp]; exact out⟩)
    · exact .inr (.inr ⟨c, h c⟩)
  have copied (c : o.kind = .copy) (mem : o.name ∈ names w.row) :
      confirmedAt w.row o.name = true := by
    rcases k with k | ⟨_, k, _⟩ | ⟨_, confirmed⟩
    · rw [k] at c; cases c
    · rw [k] at c; cases c
    · exact confirmed mem
  have removes {x n} (rm : remove w.row x n) (c : o.kind = .copy) (mem : o.name ∈ names n) :
      confirmedAt n o.name = true :=
    (removeConfirmed rm mem).trans (copied c ((removed rm o.name).mp mem).1)
  cases e with
  | apply => exact kept _ rfl copied
  | delete => exact kept _ rfl copied
  | release x n => exact kept _ rfl (removes ok.2)
  | abandon x n => exact kept _ rfl (removes ok.2.1)
  | save n p =>
    rcases ok with ⟨s, rfl, _, _, _, young, clear⟩ | ⟨x, _, rm⟩
    · refine kept _ rfl fun c mem => ?_
      by_cases before : o.name ∈ names w.row
      · have was := copied c before
        cases now : confirmedAt (some s) o.name
        · have foreign := foreignTo k before rfl
          have taken := clear o.name mem was now o m rfl (by simp [own, foreign])
          rw [foreign] at taken
          exact absurd ⟨c, mem, now, taken⟩ keep
        · exact now
      · exact ((young o.name mem before o m) rfl).elim
    · exact kept _ rfl (removes rm)

theorem occupantNeedsAdoption {w v es o} (ok : Path w es v) (k : outsider w o) (m : o ∈ w.cloud)
    (gone : o ∉ v.cloud) : ∃ e ∈ es, admits o e := by
  induction ok with
  | nil => exact absurd m gone
  | @more w u es e a _ ih =>
    by_cases now : admits o e
    · exact ⟨e, .head _, now⟩
    have kind : o.kind ≠ .managed := by
      rcases k with k | ⟨_, k, _⟩ | ⟨k, _⟩ <;> simp [k]
    rcases occupant a m kind (fun y named near => by simp [own, foreignTo k named near]) with
      here | ⟨y, p, rfl, named, near, _, take⟩
    · obtain ⟨f, mem, ad⟩ := ih (outsiderStep a k m now) here gone
      exact ⟨f, .tail _ mem, ad⟩
    · rw [foreignTo k named near] at take
      exact absurd ⟨near, take⟩ now
  | crash _ ih => exact ih k m gone

theorem replacedNeverDeleted {w x} (r : replaced w x) (n : Option Saved) :
    ¬allows w (.delete x) ∧ (allows w (.abandon x n) ↔ cleanup w.row x false ∧ remove w.row x n) := by
  have ⟨_,o,m,near,theirs⟩ := r
  exact ⟨fun a => Bool.false_ne_true (theirs.symm.trans (a.2 o m near)),
    fun a => ⟨a.1,a.2.1⟩, fun ⟨c,rm⟩ => ⟨c,rm,r⟩⟩

def ready (w : World) : Prop :=
  w.deleted = none ∧ layout w.row ∧
  (∀ o ∈ w.cloud, o.kind = .managed → o.name ∈ names w.row) ∧
  (∀ o ∈ w.cloud, o.kind = .released → ∀ x ∈ names w.row, x ≠ o.name)

instance (w) : Decidable (ready w) := by unfold ready; infer_instance

def checkTrace (w : World) (es : List Event) : Bool := decide (ready w) && admissible w es

theorem traceSound {w es} (ok : checkTrace w es = true) : Sound w ∧ Path w es (run w es) := by
  simp only [checkTrace, admissible, Bool.and_eq_true, decide_eq_true_eq] at ok
  obtain ⟨⟨d,l,m,r⟩,a,_⟩ := ok
  exact ⟨⟨fun _ h => m _ h rfl, fun x hx _ hy => r _ hy rfl x hx, l, by simp [d]⟩, acceptedPath a⟩

theorem splitPath {w v es} (ok : Path w es v) (n : Nat) :
    ∃ u, Path w (es.take n) u ∧ Path u (es.drop n) v := by
  induction ok generalizing n with
  | nil => exact ⟨_, by rw [List.take_nil]; exact .nil _, by rw [List.drop_nil]; exact .nil _⟩
  | more a p ih =>
    cases n with
    | zero => exact ⟨_,.nil _,.more a p⟩
    | succ n =>
      obtain ⟨u,b,c⟩ := ih n
      exact ⟨u,.more a b,c⟩
  | crash _ ih =>
    obtain ⟨u,b,c⟩ := ih n
    exact ⟨u,.crash b,c⟩

end Spelter
