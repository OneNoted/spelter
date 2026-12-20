set_option warningAsError true
namespace Spelter.Fence

structure Write where
  owner : Nat
  base : Nat
  data : Nat
  deriving DecidableEq

structure Store where
  owner : Option Nat
  data : Nat

inductive View where
  | unread
  | known (data : Nat)
  | either (before sent : Nat)
  | released (before sent next : Nat)

structure World where
  store : Store
  flight : List Write
  id : Nat
  view : View
  next : Nat

def land (s : Store) (x : Write) : Store :=
  if s.owner = some x.owner then { s with data := x.data } else s

def without (xs : List Write) (x : Write) : List Write := xs.filter (· ≠ x)

def View.claim : View → Option Nat
  | .released _ _ n => some n
  | _ => none

inductive Step : World → World → Prop
  | read {w} : w.view = .unread → w.store.owner = some w.id →
      Step w { w with view := .known w.store.data }
  | send {w d} (e : Nat) : w.view = .known d →
      Step w { w with flight := ⟨w.id, d, e⟩ :: w.flight, view := .either d e }
  | arrive {w x} : x ∈ w.flight →
      Step w { w with store := land w.store x, flight := without w.flight x }
  | lose {w x} : x ∈ w.flight →
      Step w { w with flight := without w.flight x }
  | answer {w x b} : x ∈ w.flight → x.owner = w.id → w.store.owner = some w.id →
      w.view = .either b x.data →
      Step w { w with store := { w.store with data := x.data },
                      flight := without w.flight x, view := .known x.data }
  | release {w b s} : w.view = .either b s → w.store.owner = some w.id →
      Step w { w with store := { w.store with owner := none },
                      view := .released b s w.next, next := w.next + 1 }
  | claim {w b s n} : w.view = .released b s n → w.store.owner = none →
      Step w { w with store := { w.store with owner := some n } }
  | settle {w b s n} : w.view = .released b s n → w.store.owner = some n →
      (w.store.data = b ∨ w.store.data = s) →
      Step w { w with id := n, view := .known w.store.data }
  | unlock {w} : Step w { w with store := { w.store with owner := none } }
  | enter {w} : w.store.owner = none →
      Step w { w with store := { w.store with owner := some w.next }, next := w.next + 1 }
  | other {w} (e : Nat) : w.store.owner ≠ some w.id →
      (∀ n, w.view.claim = some n → w.store.owner ≠ some n) →
      Step w { w with store := { w.store with data := e } }

def Accounted (w : World) : View → Prop
  | .unread => ∀ x ∈ w.flight, x.owner ≠ w.id
  | .known d => (∀ x ∈ w.flight, x.owner ≠ w.id) ∧
      (w.store.owner = some w.id → w.store.data = d)
  | .either b s => (∀ x ∈ w.flight, x.owner = w.id → x.base = b ∧ x.data = s) ∧
      (w.store.owner = some w.id → w.store.data = b ∨ w.store.data = s)
  | .released _ _ n => w.id < n ∧ n < w.next ∧ w.store.owner ≠ some w.id ∧
      ∀ x ∈ w.flight, x.owner ≠ n

def Sound (w : World) : Prop :=
  w.id < w.next ∧
  (∀ x ∈ w.flight, x.owner < w.next ∧ (x.owner ≠ w.id → w.store.owner ≠ some x.owner)) ∧
  Accounted w w.view

private theorem inWithout {xs : List Write} {x y : Write} (h : y ∈ without xs x) :
    y ∈ xs ∧ y ≠ x := by
  simpa [without] using h

private theorem landOwner (s : Store) (x : Write) : (land s x).owner = s.owner := by
  unfold land; split <;> rfl

private theorem landSkip {s : Store} {x : Write} (h : s.owner ≠ some x.owner) : land s x = s := by
  simp [land, h]

private theorem landHit {s : Store} {x : Write} (h : s.owner = some x.owner) :
    (land s x).data = x.data := by
  simp [land, h]

theorem soundStep {w w' : World} (h : Sound w) (step : Step w w') : Sound w' := by
  obtain ⟨hid, hfl, hv⟩ := h
  cases step with
  | read v o =>
    rw [v] at hv
    exact ⟨hid, hfl, hv, fun _ => rfl⟩
  | send e v =>
    rw [v] at hv
    obtain ⟨own, at_⟩ := hv
    refine ⟨hid, ?_, ?_, ?_⟩
    · intro x m
      rcases List.mem_cons.mp m with rfl | m
      · exact ⟨hid, fun c => absurd rfl c⟩
      · exact hfl x m
    · intro x m o
      rcases List.mem_cons.mp m with rfl | m
      · exact ⟨rfl, rfl⟩
      · exact absurd o (own x m)
    · intro o
      exact Or.inl (at_ o)
  | @arrive x m =>
    refine ⟨hid, fun y my => ?_, ?_⟩
    · have ⟨my, _⟩ := inWithout my
      show _ ∧ (_ → (land w.store x).owner ≠ _)
      rw [landOwner]
      exact hfl y my
    · show Accounted { w with store := land w.store x, flight := without w.flight x } w.view
      revert hv
      cases w.view with
      | unread => exact fun hv y my => hv y (inWithout my).1
      | known d =>
        intro ⟨own, at_⟩
        refine ⟨fun y my => own y (inWithout my).1, fun o => ?_⟩
        rw [landOwner] at o
        rw [landSkip (by rw [o]; exact fun c => own x m (Option.some.inj c).symm)]
        exact at_ o
      | either b s =>
        intro ⟨own, at_⟩
        refine ⟨fun y my => own y (inWithout my).1, fun o => ?_⟩
        rw [landOwner] at o
        by_cases mine : x.owner = w.id
        · rw [landHit (by rw [o, mine])]
          exact Or.inr (own x m mine).2
        · rw [landSkip (by rw [o]; exact fun c => mine (Option.some.inj c).symm)]
          exact at_ o
      | released b s n =>
        intro ⟨lt, bound, gone, fresh⟩
        refine ⟨lt, bound, ?_, fun y my => fresh y (inWithout my).1⟩
        show (land w.store x).owner ≠ _
        rw [landOwner]
        exact gone
  | lose m =>
    refine ⟨hid, fun y my => hfl y (inWithout my).1, ?_⟩
    show Accounted { w with flight := without w.flight _ } w.view
    revert hv
    cases w.view with
    | unread => exact fun hv y my => hv y (inWithout my).1
    | known d => exact fun ⟨own, at_⟩ => ⟨fun y my => own y (inWithout my).1, at_⟩
    | either b s => exact fun ⟨own, at_⟩ => ⟨fun y my => own y (inWithout my).1, at_⟩
    | released b s n =>
      exact fun ⟨lt, bound, gone, fresh⟩ => ⟨lt, bound, gone, fun y my => fresh y (inWithout my).1⟩
  | @answer x b m mine o v =>
    rw [v] at hv
    obtain ⟨own, _⟩ := hv
    refine ⟨hid, fun y my => ?_, ?_, fun _ => rfl⟩
    · exact hfl y (inWithout my).1
    · intro y my same
      have ⟨my, ne⟩ := inWithout my
      have ⟨base, data⟩ := own y my same
      have ⟨xbase, _⟩ := own x m mine
      exact ne (by cases x; cases y; simp_all)
  | @release b s v o =>
    rw [v] at hv
    refine ⟨Nat.lt_succ_of_lt hid, fun y my => ?_, hid, Nat.lt_succ_self _, nofun, ?_⟩
    · exact ⟨Nat.lt_succ_of_lt (hfl y my).1, nofun⟩
    · exact fun y my c => Nat.lt_irrefl _ (c ▸ (hfl y my).1)
  | @claim b s n v o =>
    rw [v] at hv
    obtain ⟨lt, bound, _, fresh⟩ := hv
    refine ⟨hid, fun y my => ⟨(hfl y my).1, fun _ c => fresh y my (Option.some.inj c).symm⟩, ?_⟩
    show Accounted _ w.view
    rw [v]
    exact ⟨lt, bound, fun c => Nat.ne_of_gt lt (Option.some.inj c), fresh⟩
  | @settle b s n v o _ =>
    rw [v] at hv
    obtain ⟨_, bound, _, fresh⟩ := hv
    refine ⟨bound, fun y my => ⟨(hfl y my).1, fun _ => ?_⟩, fresh, fun _ => rfl⟩
    rw [o]
    exact fun c => fresh y my (Option.some.inj c).symm
  | unlock =>
    refine ⟨hid, fun y my => ⟨(hfl y my).1, fun _ => nofun⟩, ?_⟩
    show Accounted _ w.view
    revert hv
    cases w.view with
    | unread => exact id
    | known d => exact fun ⟨own, _⟩ => ⟨own, nofun⟩
    | either b s => exact fun ⟨own, _⟩ => ⟨own, nofun⟩
    | released b s n => exact fun ⟨lt, bound, _, fresh⟩ => ⟨lt, bound, nofun, fresh⟩
  | enter o =>
    have mine : w.next ≠ w.id := Nat.ne_of_gt hid
    refine ⟨Nat.lt_succ_of_lt hid, fun y my => ?_, ?_⟩
    · refine ⟨Nat.lt_succ_of_lt (hfl y my).1, fun _ c => ?_⟩
      exact Nat.lt_irrefl _ (Option.some.inj c ▸ (hfl y my).1)
    · show Accounted _ w.view
      revert hv
      cases w.view with
      | unread => exact id
      | known d =>
        exact fun ⟨own, _⟩ => ⟨own, fun c => absurd (Option.some.inj c) mine⟩
      | either b s =>
        exact fun ⟨own, _⟩ => ⟨own, fun c => absurd (Option.some.inj c) mine⟩
      | released b s n =>
        exact fun ⟨lt, bound, _, fresh⟩ =>
          ⟨lt, Nat.lt_succ_of_lt bound, fun c => absurd (Option.some.inj c) mine, fresh⟩
  | other e o c =>
    refine ⟨hid, hfl, ?_⟩
    show Accounted _ w.view
    revert hv
    cases w.view with
    | unread => exact id
    | known d => exact fun ⟨own, _⟩ => ⟨own, fun c => absurd c o⟩
    | either b s => exact fun ⟨own, _⟩ => ⟨own, fun c => absurd c o⟩
    | released b s n => exact id

theorem noLostUpdate {w : World} {x : Write} (h : Sound w) (m : x ∈ w.flight)
    (changed : (land w.store x).data ≠ w.store.data) : x.base = w.store.data := by
  obtain ⟨_, hfl, hv⟩ := h
  have hit : w.store.owner = some x.owner := by
    refine Decidable.byContradiction fun c => changed ?_
    rw [landSkip c]
  have mine : x.owner = w.id := Decidable.byContradiction fun c => (hfl x m).2 c hit
  revert hv
  cases w.view with
  | unread => exact fun own => absurd mine (own x m)
  | known _ => exact fun ⟨own, _⟩ => absurd mine (own x m)
  | either b s =>
    intro ⟨own, at_⟩
    have ⟨base, data⟩ := own x m mine
    rcases at_ (mine ▸ hit) with held | held
    · rw [base, held]
    · exact absurd (by rw [landHit hit, data, held]) changed
  | released _ _ _ => exact fun ⟨_, _, gone, _⟩ => absurd (mine ▸ hit) gone

inductive Today : World → World → Prop
  | step {w w'} : Step w w' → Today w w'
  | reread {w b s} : w.view = .either b s → w.store.owner = some w.id →
      Today w { w with view := .known w.store.data }

example : ∃ w a b c d : World, Sound w ∧ Today w a ∧ Today a b ∧ Today b c ∧ Today c d ∧
    ∃ x ∈ d.flight, (land d.store x).data ≠ d.store.data ∧ x.base ≠ d.store.data :=
  ⟨⟨⟨some 0, 0⟩, [], 0, .known 0, 1⟩, _, _, _, _,
    ⟨by decide, nofun, nofun, fun _ => rfl⟩,
    .step (.send 1 rfl), .reread rfl rfl, .step (.send 2 rfl),
    .step (.answer (x := ⟨0, 0, 2⟩) (by decide) rfl rfl rfl),
    ⟨0, 0, 1⟩, by decide, by decide, by decide⟩

end Spelter.Fence
