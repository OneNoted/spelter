set_option warningAsError true
namespace Spelter.Fence

structure Write where
  owner : Nat
  base : Nat
  data : Nat
  deriving DecidableEq

inductive Request where
  | write (x : Write)
  | claim (id tag : Nat)
  | release (id : Nat)
  deriving DecidableEq

structure Store where
  owner : Option Nat
  data : Nat

inductive View where
  | unread
  | known (data : Nat)
  | either (before sent : Nat)

structure World where
  store : Store
  flight : List Request
  held : Option Nat
  view : View
  claimed : List Nat
  next : Nat

def land (s : Store) (x : Write) : Store :=
  if s.owner = some x.owner then { s with data := x.data } else s

def arrive (s : Store) : Request → Store
  | .write x => land s x
  | .claim id _ => if s.owner = none then { s with owner := some id } else s
  | .release id => if s.owner = some id then { s with owner := none } else s

def without (rs : List Request) (r : Request) : List Request := rs.filter (· ≠ r)

def View.accepts : View → Nat → Prop
  | .unread, _ => True
  | .known d, x => x = d
  | .either b s, x => x = b ∨ x = s

inductive Step : World → World → Prop
  | claim {w} (tag : Nat) : w.held = none →
      Step w { w with flight := .claim w.next tag :: w.flight,
                      claimed := w.next :: w.claimed, next := w.next + 1 }
  | confirm {w p} : w.held = none → p ∈ w.claimed → w.store.owner = some p →
      w.view.accepts w.store.data →
      Step w { w with held := some p, view := .known w.store.data }
  | read {w o} : w.held = some o → w.view = .unread → w.store.owner = some o →
      Step w { w with view := .known w.store.data }
  | send {w o d} (e : Nat) : w.held = some o → w.view = .known d →
      Step w { w with flight := .write ⟨o, d, e⟩ :: w.flight, view := .either d e }
  | answer {w x b} : .write x ∈ w.flight → w.held = some x.owner →
      w.store.owner = some x.owner → w.view = .either b x.data →
      Step w { w with store := { w.store with data := x.data },
                      flight := without w.flight (.write x), view := .known x.data }
  | release {w o} : o ∈ w.claimed →
      Step w { w with flight := .release o :: w.flight }
  | released {w o b s} : w.held = some o → w.store.owner = some o → w.view = .either b s →
      Step w { w with store := { w.store with owner := none }, held := none }
  | abandon {w o} : w.held = some o → w.store.owner ≠ some o →
      Step w { w with held := none }
  | forget {w o d} : w.held = some o → w.view = .known d →
      Step w { w with view := .unread }
  | arrive {w r} : r ∈ w.flight →
      Step w { w with store := arrive w.store r, flight := without w.flight r }
  | lose {w r} : r ∈ w.flight →
      Step w { w with flight := without w.flight r }
  | enter {w} : w.store.owner = none →
      Step w { w with store := { w.store with owner := some w.next }, next := w.next + 1 }
  | other {w k} (e : Nat) : w.store.owner = some k → k ∉ w.claimed →
      Step w { w with store := { w.store with data := e } }
  | unlock {w} : Step w { w with store := { w.store with owner := none } }

def Accounted (w : World) (o : Nat) : View → Prop
  | .unread => ∀ x, .write x ∈ w.flight → x.owner ≠ o
  | .known d => (∀ x, .write x ∈ w.flight → x.owner ≠ o) ∧
      (w.store.owner = some o → w.store.data = d)
  | .either b s => (∀ x, .write x ∈ w.flight → x.owner = o → x.base = b ∧ x.data = s) ∧
      (w.store.owner = some o → w.store.data = b ∨ w.store.data = s)

def Sound (w : World) : Prop :=
  (∀ i ∈ w.claimed, i < w.next) ∧
  (∀ k, w.store.owner = some k → k < w.next) ∧
  (∀ x, .write x ∈ w.flight → x.owner ∈ w.claimed ∧
    (w.held ≠ some x.owner → w.store.owner ≠ some x.owner)) ∧
  (∀ i t, .claim i t ∈ w.flight → i ∈ w.claimed ∧ w.store.owner ≠ some i ∧
    w.held ≠ some i ∧ (∀ x, .write x ∈ w.flight → x.owner ≠ i) ∧
    (∀ t', .claim i t' ∈ w.flight → t' = t)) ∧
  (∀ o, w.held = some o → o ∈ w.claimed ∧ Accounted w o w.view)

private theorem inWithout {rs : List Request} {r q : Request} (h : q ∈ without rs r) :
    q ∈ rs ∧ q ≠ r := by
  simpa [without] using h

private theorem landOwner (s : Store) (x : Write) : (land s x).owner = s.owner := by
  unfold land; split <;> rfl

private theorem landSkip {s : Store} {x : Write} (h : s.owner ≠ some x.owner) : land s x = s := by
  simp [land, h]

private theorem landHit {s : Store} {x : Write} (h : s.owner = some x.owner) :
    (land s x).data = x.data := by
  simp [land, h]

private theorem writesIn {rs : List Request} {r : Request} {x : Write}
    (h : Request.write x ∈ without rs r) : Request.write x ∈ rs := (inWithout h).1

private theorem keepStore {w : World} {r : Request}
    (ids : ∀ i ∈ w.claimed, i < w.next)
    (owner : ∀ k, w.store.owner = some k → k < w.next)
    (writes : ∀ x, Request.write x ∈ w.flight → x.owner ∈ w.claimed ∧
      (w.held ≠ some x.owner → w.store.owner ≠ some x.owner))
    (claims : ∀ i t, Request.claim i t ∈ w.flight → i ∈ w.claimed ∧ w.store.owner ≠ some i ∧
      w.held ≠ some i ∧ (∀ x, Request.write x ∈ w.flight → x.owner ≠ i) ∧
      (∀ t', Request.claim i t' ∈ w.flight → t' = t))
    (held : ∀ o, w.held = some o → o ∈ w.claimed ∧ Accounted w o w.view) :
    Sound { w with flight := without w.flight r } := by
  refine ⟨ids, owner, fun x m => writes x (writesIn m), fun i t m => ?_, fun o e => ?_⟩
  · obtain ⟨mine', gone, notHeld, noWrites, once⟩ := claims i t (inWithout m).1
    exact ⟨mine', gone, notHeld, fun y m => noWrites y (writesIn m),
      fun t' m' => once t' (inWithout m').1⟩
  · obtain ⟨mine, acc⟩ := held o e
    refine ⟨mine, ?_⟩
    revert acc
    cases w.view with
    | unread => exact fun own x m => own x (writesIn m)
    | known d => exact fun ⟨own, at_⟩ => ⟨fun x m => own x (writesIn m), at_⟩
    | either b s => exact fun ⟨own, at_⟩ => ⟨fun x m => own x (writesIn m), at_⟩

theorem soundStep {w w' : World} (h : Sound w) (step : Step w w') : Sound w' := by
  obtain ⟨ids, owner, writes, claims, held⟩ := h
  cases step with
  | @claim tag none =>
    refine ⟨?_, ?_, ?_, ?_, ?_⟩
    · intro i m
      rcases List.mem_cons.mp m with rfl | m
      · exact Nat.lt_succ_self _
      · exact Nat.lt_succ_of_lt (ids i m)
    · exact fun k o => Nat.lt_succ_of_lt (owner k o)
    · intro x m
      rcases List.mem_cons.mp m with c | m
      · cases c
      · exact ⟨List.mem_cons_of_mem _ (writes x m).1, (writes x m).2⟩
    · intro i t m
      have fresh : ∀ x, Request.write x ∈ w.flight → x.owner ≠ w.next :=
        fun x m e => Nat.lt_irrefl _ (e ▸ ids _ (writes x m).1)
      rcases List.mem_cons.mp m with c | m
      · cases c
        refine ⟨List.mem_cons_self .., fun e => Nat.lt_irrefl _ (owner _ e), by simp [none],
          fun x m => ?_, fun t' m => ?_⟩
        · rcases List.mem_cons.mp m with c | m
          · cases c
          · exact fresh x m
        · rcases List.mem_cons.mp m with c | m
          · cases c; rfl
          · exact absurd (ids _ (claims _ _ m).1) (Nat.lt_irrefl _)
      · obtain ⟨mine, gone, notHeld, noWrites, once⟩ := claims i t m
        refine ⟨List.mem_cons_of_mem _ mine, gone, notHeld, fun x m => ?_, fun t' m' => ?_⟩
        · rcases List.mem_cons.mp m with c | m
          · cases c
          · exact noWrites x m
        · rcases List.mem_cons.mp m' with c | m'
          · cases c; exact absurd (ids _ mine) (Nat.lt_irrefl _)
          · exact once t' m'
    · intro o e
      simp [none] at e
  | @confirm p none mine at_ _ =>
    refine ⟨ids, owner, fun x m => ⟨(writes x m).1, fun _ => ?_⟩, fun i t m => ?_, ?_⟩
    · intro e
      have := (writes x m).2 (by simp [none])
      exact this (by rw [at_]; rw [at_] at e; exact e)
    · obtain ⟨mine', gone, _, noWrites, once⟩ := claims i t m
      refine ⟨mine', gone, fun e => gone ?_, noWrites, once⟩
      rw [at_]; simp at e; rw [e]
    · intro o e
      simp at e; subst e
      refine ⟨mine, fun x m e => ?_, fun _ => rfl⟩
      exact (writes x m).2 (by simp [none]) (by rw [at_, e])
  | @read o o' v at_ =>
    refine ⟨ids, owner, writes, claims, fun o e => ?_⟩
    have ⟨mine, acc⟩ := held o e
    rw [v] at acc
    exact ⟨mine, acc, fun _ => rfl⟩
  | @send o d e o' v =>
    obtain ⟨mine, acc⟩ := held o o'
    rw [v] at acc
    obtain ⟨own, at_⟩ := acc
    refine ⟨ids, owner, fun x m => ?_, fun i t m => ?_, fun o e => ?_⟩
    · rcases List.mem_cons.mp m with c | m
      · cases c; exact ⟨mine, fun c => absurd o' c⟩
      · exact writes x m
    · rcases List.mem_cons.mp m with c | m
      · cases c
      · obtain ⟨mine', gone, notHeld, noWrites, once⟩ := claims i t m
        refine ⟨mine', gone, notHeld, fun x m => ?_, fun t' m' => ?_⟩
        · rcases List.mem_cons.mp m with c | m
          · cases c; exact fun c => notHeld (by rw [o']; exact congrArg some c)
          · exact noWrites x m
        · rcases List.mem_cons.mp m' with c | m'
          · cases c
          · exact once t' m'
    · rw [o'] at e; cases e
      refine ⟨mine, fun x m same => ?_, fun c => Or.inl (at_ c)⟩
      rcases List.mem_cons.mp m with c | m
      · cases c; exact ⟨rfl, rfl⟩
      · exact absurd same (own x m)
  | @answer x b m o' at_ v =>
    obtain ⟨mine, acc⟩ := held _ o'
    rw [v] at acc
    obtain ⟨own, _⟩ := acc
    refine ⟨ids, owner, fun y m => writes y (writesIn m), fun i t m => ?_, fun o e => ?_⟩
    · obtain ⟨mine', gone, notHeld, noWrites, once⟩ := claims i t (inWithout m).1
      exact ⟨mine', gone, notHeld, fun y m => noWrites y (writesIn m),
        fun t' m' => once t' (inWithout m').1⟩
    · rw [o'] at e; cases e
      refine ⟨mine, fun y m same => ?_, fun _ => rfl⟩
      have ⟨m, ne⟩ := inWithout m
      have ⟨yb, yd⟩ := own y m same
      have ⟨xb, _⟩ := own x ‹_› rfl
      exact ne (by cases x; cases y; simp_all)
  | @release o o' =>
    refine ⟨ids, owner, fun x m => ?_, fun i t m => ?_, fun o e => ?_⟩
    · rcases List.mem_cons.mp m with c | m
      · cases c
      · exact writes x m
    · rcases List.mem_cons.mp m with c | m
      · cases c
      · obtain ⟨mine', gone, notHeld, noWrites, once⟩ := claims i t m
        refine ⟨mine', gone, notHeld, fun x m => ?_, fun t' m' => ?_⟩
        · rcases List.mem_cons.mp m with c | m
          · cases c
          · exact noWrites x m
        · rcases List.mem_cons.mp m' with c | m'
          · cases c
          · exact once t' m'
    · obtain ⟨mine, acc⟩ := held o e
      refine ⟨mine, ?_⟩
      revert acc
      cases w.view with
      | unread => exact fun own x m => own x ((List.mem_cons.mp m).resolve_left nofun)
      | known d => exact fun ⟨own, at_⟩ => ⟨fun x m => own x ((List.mem_cons.mp m).resolve_left nofun), at_⟩
      | either b s => exact fun ⟨own, at_⟩ => ⟨fun x m => own x ((List.mem_cons.mp m).resolve_left nofun), at_⟩
  | @released o b s o' at_ v =>
    refine ⟨ids, fun k e => by simp at e, fun x m => ⟨(writes x m).1, fun _ e => by simp at e⟩,
      fun i t m => ?_, fun o e => by simp at e⟩
    obtain ⟨mine', _, _, noWrites, once⟩ := claims i t m
    exact ⟨mine', fun e => by simp at e, fun e => by simp at e, noWrites, once⟩
  | @abandon o o' gone =>
    refine ⟨ids, owner, fun x m => ⟨(writes x m).1, fun _ => ?_⟩, fun i t m => ?_,
      fun o e => by simp at e⟩
    · by_cases same : x.owner = o
      · rw [same]; exact gone
      · exact (writes x m).2 (by rw [o']; exact fun c => same (Option.some.inj c).symm)
    · obtain ⟨mine', gone', _, noWrites, once⟩ := claims i t m
      exact ⟨mine', gone', fun e => by simp at e, noWrites, once⟩
  | @forget o d o' v =>
    refine ⟨ids, owner, writes, claims, fun o e => ?_⟩
    obtain ⟨mine, acc⟩ := held o e
    rw [v] at acc
    exact ⟨mine, acc.1⟩
  | @arrive r m =>
    cases r with
    | write x =>
      have keep : (land w.store x).owner = w.store.owner := landOwner _ _
      obtain ⟨xm, xfence⟩ := writes x m
      refine ⟨ids, fun k e => owner k (keep.symm.trans e), fun y my => ?_, fun i t mi => ?_,
        fun o h => ?_⟩
      · have my := writesIn my
        exact ⟨(writes y my).1, fun ne c => (writes y my).2 ne (keep.symm.trans c)⟩
      · obtain ⟨mine', gone, notHeld, noWrites, once⟩ := claims i t (inWithout mi).1
        exact ⟨mine', fun c => gone (keep.symm.trans c), notHeld,
          fun y my => noWrites y (writesIn my), fun t' m' => once t' (inWithout m').1⟩
      · obtain ⟨mine, acc⟩ := held o h
        refine ⟨mine, ?_⟩
        revert acc
        cases w.view with
        | unread => exact fun own y my => own y (writesIn my)
        | known d =>
          intro ⟨own, at_⟩
          refine ⟨fun y my => own y (writesIn my), fun c => ?_⟩
          have c : w.store.owner = some o := keep.symm.trans c
          show (land w.store x).data = d
          rw [landSkip (by rw [c]; exact fun e => own x m (Option.some.inj e).symm)]
          exact at_ c
        | either b s =>
          intro ⟨own, at_⟩
          refine ⟨fun y my => own y (writesIn my), fun c => ?_⟩
          have c : w.store.owner = some o := keep.symm.trans c
          show (land w.store x).data = b ∨ (land w.store x).data = s
          by_cases same : x.owner = o
          · rw [landHit (by rw [c, same])]
            exact Or.inr (own x m same).2
          · rw [landSkip (by rw [c]; exact fun e => same (Option.some.inj e).symm)]
            exact at_ c
    | claim i t =>
      obtain ⟨mine', gone, notHeld, noWrites, once⟩ := claims i t m
      by_cases free : w.store.owner = none
      · have hs : arrive w.store (.claim i t) = { w.store with owner := some i } := by
          simp [arrive, free]
        rw [hs]
        refine ⟨ids, fun k e => ?_, fun y my => ?_, fun j t' mj => ?_, fun o h => ?_⟩
        · simp at e; subst e; exact ids _ mine'
        · have my := writesIn my
          exact ⟨(writes y my).1, fun _ e => noWrites y my (by simp at e; exact e.symm)⟩
        · have ⟨mj, ne⟩ := inWithout mj
          obtain ⟨jm, _, jHeld, jWrites, jOnce⟩ := claims j t' mj
          refine ⟨jm, fun e => ne ?_, jHeld, fun y my => jWrites y (writesIn my),
            fun t'' m'' => jOnce t'' (inWithout m'').1⟩
          simp at e; subst e
          rw [once t' mj]
        · obtain ⟨mine, acc⟩ := held o h
          have ne : i ≠ o := fun c => notHeld (by rw [h, c])
          refine ⟨mine, ?_⟩
          revert acc
          cases w.view with
          | unread => exact fun own y my => own y (writesIn my)
          | known d =>
            exact fun ⟨own, _⟩ => ⟨fun y my => own y (writesIn my),
              fun c => absurd (Option.some.inj c) ne⟩
          | either b s =>
            exact fun ⟨own, _⟩ => ⟨fun y my => own y (writesIn my),
              fun c => absurd (Option.some.inj c) ne⟩
      · have hs : arrive w.store (.claim i t) = w.store := by simp [arrive, free]
        rw [hs]
        exact keepStore ids owner writes claims held
    | release i =>
      by_cases hit : w.store.owner = some i
      · have hs : arrive w.store (.release i) = { w.store with owner := none } := by
          simp [arrive, hit]
        rw [hs]
        refine ⟨ids, fun k e => by simp at e, fun y my => ⟨(writes y (writesIn my)).1,
          fun _ e => by simp at e⟩, fun j t mj => ?_, fun o h => ?_⟩
        · obtain ⟨jm, _, jHeld, jWrites, jOnce⟩ := claims j t (inWithout mj).1
          exact ⟨jm, fun e => by simp at e, jHeld, fun y my => jWrites y (writesIn my),
            fun t' m' => jOnce t' (inWithout m').1⟩
        · obtain ⟨mine, acc⟩ := held o h
          refine ⟨mine, ?_⟩
          revert acc
          cases w.view with
          | unread => exact fun own y my => own y (writesIn my)
          | known d => exact fun ⟨own, _⟩ => ⟨fun y my => own y (writesIn my), fun c => by simp at c⟩
          | either b s =>
            exact fun ⟨own, _⟩ => ⟨fun y my => own y (writesIn my), fun c => by simp at c⟩
      · have hs : arrive w.store (.release i) = w.store := by simp [arrive, hit]
        rw [hs]
        exact keepStore ids owner writes claims held
  | @lose r m => exact keepStore ids owner writes claims held
  | @enter none =>
    refine ⟨fun i m => Nat.lt_succ_of_lt (ids i m), fun k e => ?_,
      fun x m => ⟨(writes x m).1, fun _ e => ?_⟩, fun i t m => ?_, fun o h => ?_⟩
    · simp at e; subst e; exact Nat.lt_succ_self _
    · simp at e
      exact Nat.lt_irrefl _ (e ▸ ids _ (writes x m).1)
    · obtain ⟨mine', _, notHeld, noWrites, once⟩ := claims i t m
      exact ⟨mine', fun e => by simp at e; exact Nat.lt_irrefl _ (e ▸ ids _ mine'), notHeld,
        noWrites, once⟩
    · obtain ⟨mine, acc⟩ := held o h
      have ne : w.next ≠ o := fun c => Nat.lt_irrefl _ (c ▸ ids _ mine)
      refine ⟨mine, ?_⟩
      revert acc
      cases w.view with
      | unread => exact id
      | known d => exact fun ⟨own, _⟩ => ⟨own, fun c => absurd (Option.some.inj c) ne⟩
      | either b s => exact fun ⟨own, _⟩ => ⟨own, fun c => absurd (Option.some.inj c) ne⟩
  | @other k e at_ notMine =>
    refine ⟨ids, owner, writes, claims, fun o h => ?_⟩
    obtain ⟨mine, acc⟩ := held o h
    have ne : k ≠ o := fun c => notMine (c ▸ mine)
    refine ⟨mine, ?_⟩
    revert acc
    cases w.view with
    | unread => exact id
    | known d =>
      exact fun ⟨own, _⟩ => ⟨own, fun c => absurd (Option.some.inj (at_.symm.trans c)) ne⟩
    | either b s =>
      exact fun ⟨own, _⟩ => ⟨own, fun c => absurd (Option.some.inj (at_.symm.trans c)) ne⟩
  | unlock =>
    refine ⟨ids, fun k e => by simp at e, fun x m => ⟨(writes x m).1, fun _ e => by simp at e⟩,
      fun i t m => ?_, fun o h => ?_⟩
    · obtain ⟨mine', _, notHeld, noWrites, once⟩ := claims i t m
      exact ⟨mine', fun e => by simp at e, notHeld, noWrites, once⟩
    · obtain ⟨mine, acc⟩ := held o h
      refine ⟨mine, ?_⟩
      revert acc
      cases w.view with
      | unread => exact id
      | known d => exact fun ⟨own, _⟩ => ⟨own, fun c => by simp at c⟩
      | either b s => exact fun ⟨own, _⟩ => ⟨own, fun c => by simp at c⟩

theorem noLostUpdate {w : World} {x : Write} (h : Sound w) (m : .write x ∈ w.flight)
    (changed : (land w.store x).data ≠ w.store.data) : x.base = w.store.data := by
  obtain ⟨_, _, writes, _, held⟩ := h
  have hit : w.store.owner = some x.owner :=
    Decidable.byContradiction fun c => changed (by rw [landSkip c])
  have mine : w.held = some x.owner :=
    Decidable.byContradiction fun c => (writes x m).2 c hit
  obtain ⟨_, acc⟩ := held _ mine
  revert acc
  cases w.view with
  | unread => exact fun own => absurd rfl (own x m)
  | known _ => exact fun ⟨own, _⟩ => absurd rfl (own x m)
  | either b s =>
    intro ⟨own, at_⟩
    have ⟨base, data⟩ := own x m rfl
    rcases at_ hit with h | h
    · rw [base, h]
    · exact absurd (by rw [landHit hit, data, h]) changed

inductive Path (R : World → World → Prop) : World → World → Prop
  | done {w} : Path R w w
  | step {w v u} : R w v → Path R v u → Path R w u

def Lost (w : World) : Prop :=
  ∃ x, Request.write x ∈ w.flight ∧ (land w.store x).data ≠ w.store.data ∧
    x.base ≠ w.store.data

def start : World := ⟨⟨some 0, 0⟩, [], some 0, .known 0, [0], 1⟩

theorem startSound : Sound start :=
  ⟨by simp [start], by simp [start], by simp [start], by simp [start],
    by simp [start, Accounted]⟩

theorem pathSound {R : World → World → Prop} (keeps : ∀ w v, Sound w → R w v → Sound v) :
    ∀ {w u}, Path R w u → Sound w → Sound u
  | _, _, .done, h => h
  | _, _, .step r p, h => pathSound keeps p (keeps _ _ h r)

theorem notLost {w : World} (h : Sound w) : ¬ Lost w :=
  fun ⟨_, m, changed, base⟩ => base (noLostUpdate h m changed)

theorem keepsUpdates {w u : World} (h : Sound w) (p : Path Step w u) : ¬ Lost u :=
  notLost (pathSound (fun _ _ h s => soundStep h s) p h)

theorem freshSound (s : Store) (n : Nat) (h : ∀ k, s.owner = some k → k < n) :
    Sound ⟨s, [], none, .unread, [], n⟩ :=
  ⟨by simp, h, by simp, by simp, by simp⟩

inductive Twice : World → World → Prop
  | step {w v} : Step w v → Twice w v
  | reclaim {w p} (tag : Nat) : p ∈ w.claimed →
      Twice w { w with flight := .claim p tag :: w.flight }

theorem twiceLoses : ∃ w, Path Twice start w ∧ Lost w :=
  ⟨_, .step (.step (.send 1 rfl rfl)) <|
    .step (.step (.released rfl rfl rfl)) <|
    .step (.step (.claim 0 rfl)) <|
    .step (.reclaim (p := 1) 1 (by decide)) <|
    .step (.step (.arrive (r := .claim 1 1) (by decide))) <|
    .step (.step (.confirm (p := 1) rfl (by decide) rfl (Or.inl rfl))) <|
    .step (.step (.send 2 rfl rfl)) <|
    .step (.step (.released rfl rfl rfl)) <|
    .step (.step (.enter rfl)) <|
    .step (.step (.other (k := 2) 7 rfl (by decide))) <|
    .step (.step .unlock) <|
    .step (.step (.arrive (r := .claim 1 0) (by decide))) .done,
    ⟨⟨1, 0, 2⟩, by decide, by decide, by decide⟩⟩

inductive Today : World → World → Prop
  | step {w v} : Step w v → Today w v
  | reread {w o b s} : w.held = some o → w.view = .either b s → w.store.owner = some o →
      Today w { w with view := .known w.store.data }

theorem todayLoses : ∃ w, Path Today start w ∧ Lost w :=
  ⟨_, .step (.step (.send 1 rfl rfl)) <|
    .step (.reread rfl rfl rfl) <|
    .step (.step (.send 2 rfl rfl)) <|
    .step (.step (.answer (x := ⟨0, 0, 2⟩) (by decide) rfl rfl rfl)) .done,
    ⟨⟨0, 0, 1⟩, by decide, by decide, by decide⟩⟩

example : ¬ ∀ w v, Sound w → Twice w v → Sound v := fun keeps =>
  let ⟨_, p, lost⟩ := twiceLoses
  notLost (pathSound keeps p startSound) lost

example : ¬ ∀ w v, Sound w → Today w v → Sound v := fun keeps =>
  let ⟨_, p, lost⟩ := todayLoses
  notLost (pathSound keeps p startSound) lost

end Spelter.Fence
