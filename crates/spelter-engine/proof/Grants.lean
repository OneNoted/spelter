import Approval
import Lean.Elab.Deriving.ToExpr
import Lean.Elab.Term

set_option warningAsError true

namespace Spelter

deriving instance Lean.ToExpr for Route
deriving instance Lean.ToExpr for Binding
deriving instance Lean.ToExpr for Subject
deriving instance Lean.ToExpr for Access
deriving instance Lean.ToExpr for Policy

inductive Action where
  | getObject | getObjectVersion | putObject | deleteObject | listBucket
  | sendMessage | receiveMessage | deleteMessage | getQueueAttributes
  | invokeFunction | invokeFunctionUrl | getParameter
  | createLogGroup | createLogStream | putLogEvents
  | deliver | mountSecret | mountConfig | verb (name : String) | bind
  deriving BEq, Lean.ToExpr

inductive Target where
  | resource (id : String)
  | objects (bucket : String)
  | physical (kind name : String) (objects : Bool)
  | parameter (function : String)
  | logGroup (name : String)
  | delivery (queue function : String)
  | key (source key : String)
  | api (group resource name : String)
  | worker (binding kind : String) (target : List String)
  deriving DecidableEq, Lean.ToExpr

inductive Pattern where
  | any
  | exact (target : Target)
  deriving Lean.ToExpr

inductive Statement where
  | allow (actions : List Action) (resources : List Pattern)
  | publicUrl
  | rule (verbs groups resources names : List String)
  | mount (action : Action) (source : String) (key : Option String)
  | unknown (field : Option String) (reason : String)
  deriving Lean.ToExpr

structure Grant where
  id : String
  statement : Statement
  deriving Lean.ToExpr

structure Stack where
  report : Policy
  grants : List Grant
  deriving Lean.ToExpr

private def selects (choices : List String) (value : String) : Bool :=
  choices.contains "*" || choices.contains value

private def Statement.exposes : Statement → Bool
  | .publicUrl | .unknown none _ => true
  | _ => false

def Statement.allows (st : Statement) (a : Action) (t : Target) : Bool :=
  match st with
  | .unknown .. => true
  | .allow actions resources => actions.contains a && resources.any fun
    | .any => true
    | .exact target => target == t
  | .rule verbs groups resources names => match a, t with
    | .verb v, .api group resource name =>
      selects verbs v && selects groups group && selects resources resource &&
        (names.isEmpty || names.contains name)
    | _, _ => false
  | .mount action source key => match t with
    | .key name k => action == a && source == name && (key.isNone || key == some k)
    | _ => false
  | .publicUrl => false -- caller access is checked separately

-- A public Lambda function URL allows callers outside the stack to invoke the function.
-- https://docs.aws.amazon.com/lambda/latest/dg/urls-auth.html#urls-auth-none
def Grant.allows (g : Grant) (who : String) (a : Action) (t : Target) : Bool :=
  (decide (g.id = who) && g.statement.allows a t) ||
  (g.statement.exposes && t == .resource g.id && (a == .invokeFunctionUrl || a == .invokeFunction))

/-- A log group is known by its destination, which names its partition,
account and region, and its name together, as its ARN is. A log group's
name holds no `:`. -/
private def Subject.physical (s : Subject) (t : Target) : Option Target := do
  let name ← s.target
  match t with
  | .resource id => if id == s.id then some (.physical s.kind name false) else none
  | .objects id => if id == s.id then some (.physical s.kind name true) else none
  | .logGroup id =>
    if id == s.id then (s.destination).map fun place => .physical s.kind (place ++ ":" ++ name) false
    else none
  | _ => none

def Stack.mayDo (s : Stack) (who : String) (a : Action) (t : Target) : Bool :=
  s.grants.any fun g => g.allows who a t ||
    (s.report.resolved && s.report.resources.any fun r =>
      (r.subject.physical t).any (g.allows who a))

def Stack.principals (s : Stack) : List String :=
  s.report.resources.map (·.subject.id)

def Stack.secretRoutes (s : Stack) : List (String × String × String) :=
  s.report.resources.flatMap fun r =>
    r.secrets.map fun secret => (secret.name, r.subject.id, secret.pointer)

def Stack.readersOfSecret (s : Stack) (name : String) : List String :=
  s.report.resources.filterMap fun r =>
    if r.secrets.any (·.name == name) then some r.subject.id else none

def Stack.public (s : Stack) : List String :=
  s.grants.filterMap fun g => if g.statement.exposes then some g.id else none

/-- Whether every grant of `who` for action `a` reaches no log group but
`own`: by its ID, or, in a resolved report, by the place and name of a
group the report declares, which must be `own`. `none` allows no log
group at all. -/
def Stack.confined (s : Stack) (who : String) (a : Action) (own : Option String) : Bool :=
  s.grants.all fun g => !(decide (g.id = who)) || match g.statement with
    | .allow actions resources => !(actions.contains a) || resources.all fun
      | .any => false
      | .exact (.logGroup name) => own == some name
      | .exact (.physical kind name objects) =>
        (s.report.resources.any fun r =>
          r.subject.physical (.logGroup r.subject.id) == some (.physical kind name objects)) &&
        s.report.resources.all fun r =>
          r.subject.physical (.logGroup r.subject.id) != some (.physical kind name objects) ||
            own == some r.subject.id
      | .exact _ => true
    | .unknown .. => false
    | .publicUrl | .rule .. | .mount .. => true

private theorem physicalLogGroup {r : Subject} {group : String} {t : Target}
    (h : r.physical (.logGroup group) = some t) :
    ∃ key, group = r.id ∧ t = .physical r.kind key false ∧
      r.physical (.logGroup r.id) = some t := by
  unfold Subject.physical at h ⊢
  cases target : r.target with
  | none => simp [target] at h
  | some name =>
    by_cases same : group = r.id
    · subst same
      cases place : r.destination with
      | none => simp [target, place] at h
      | some p =>
        simp [target, place] at h ⊢
        exact ⟨⟨_, h.symm⟩, h⟩
    · simp [target, same] at h

private theorem confinedGrant {s : Stack} {who : String} {a : Action} {own : Option String}
    {g : Grant} (checked : (!(decide (g.id = who)) || match g.statement with
      | .allow actions resources => !(actions.contains a) || resources.all fun
        | .any => false
        | .exact (.logGroup name) => own == some name
        | .exact (.physical kind name objects) =>
          (s.report.resources.any fun r =>
            r.subject.physical (.logGroup r.subject.id) == some (.physical kind name objects)) &&
          s.report.resources.all fun r =>
            r.subject.physical (.logGroup r.subject.id) != some (.physical kind name objects) ||
              own == some r.subject.id
        | .exact _ => true
      | .unknown .. => false
      | .publicUrl | .rule .. | .mount .. => true) = true)
    {t : Target} (allowed : g.allows who a t = true)
    (shape : (∃ group, t = .logGroup group) ∨ ∃ kind name, t = .physical kind name false) :
    (∀ group, t = .logGroup group → own = some group) ∧
    (∀ kind name, t = .physical kind name false → ∀ r ∈ s.report.resources,
      r.subject.physical (.logGroup r.subject.id) = some t → own = some r.subject.id) := by
  have notResource : (t == Target.resource g.id) = false := by
    rcases shape with ⟨_, rfl⟩ | ⟨_, _, rfl⟩ <;> simp
  simp only [Grant.allows, notResource, Bool.and_false, Bool.false_and, Bool.or_false,
    Bool.and_eq_true, decide_eq_true_eq] at allowed
  obtain ⟨same, allowed⟩ := allowed
  simp only [same, decide_true, Bool.not_true, Bool.false_or] at checked
  generalize g.statement = st at checked allowed
  cases st with
  | allow actions resources =>
    simp only [Statement.allows, Bool.and_eq_true, List.any_eq_true] at allowed
    obtain ⟨contains, p, pmem, hit⟩ := allowed
    simp only [contains, Bool.not_true, Bool.false_or, List.all_eq_true] at checked
    have one := checked p pmem
    cases p with
    | any => exact absurd one Bool.false_ne_true
    | exact target =>
      simp only [beq_iff_eq] at hit
      subst hit
      constructor
      · intro group e
        subst e
        simpa using one
      · intro kind name e r rmem phys
        subst e
        simp only [Bool.and_eq_true] at one
        have each := List.all_eq_true.mp one.2 r rmem
        simpa [phys] using each
  | unknown field why => exact absurd checked Bool.false_ne_true
  | publicUrl => exact absurd allowed Bool.false_ne_true
  | rule verbs groups resources names =>
    rcases shape with ⟨_, rfl⟩ | ⟨_, _, rfl⟩ <;> cases a <;> exact absurd allowed Bool.false_ne_true
  | mount action source key =>
    rcases shape with ⟨_, rfl⟩ | ⟨_, _, rfl⟩ <;> exact absurd allowed Bool.false_ne_true

theorem confinedLogs {s : Stack} {who : String} {a : Action} {own : Option String}
    (h : s.confined who a own = true) {group : String}
    (may : s.mayDo who a (.logGroup group)) : own = some group := by
  obtain ⟨g, mem, yes⟩ := List.any_eq_true.mp may
  have checked := List.all_eq_true.mp h g mem
  simp only [Bool.or_eq_true, Bool.and_eq_true, List.any_eq_true] at yes
  rcases yes with direct | ⟨_, r, rmem, phys⟩
  · exact (confinedGrant checked direct (.inl ⟨group, rfl⟩)).1 group rfl
  · cases hp : r.subject.physical (.logGroup group) with
    | none => simp [hp] at phys
    | some t =>
      simp only [hp, Option.any_some] at phys
      obtain ⟨name, e, shape, own⟩ := physicalLogGroup hp
      have := (confinedGrant checked phys (.inr ⟨_, _, shape⟩)).2 _ _ shape r rmem own
      rw [this, e]

def Stack.holders (s : Stack) (a : Action) (t : Target) : List String :=
  s.principals.filter fun p => s.mayDo p a t

private def Stack.kind (s : Stack) (id : String) : String :=
  ((s.report.resources.find? (·.subject.id == id)).map (·.subject.kind)).getD ""

def Stack.mayRead (s : Stack) (p id : String) : Bool :=
  match s.kind id with
  | "AWS.S3.Bucket" => s.mayDo p .getObject (.objects id) || s.mayDo p .getObjectVersion (.objects id)
  | "AWS.SQS.Queue" => s.mayDo p .receiveMessage (.resource id) || s.mayDo p .getQueueAttributes (.resource id)
  | "AWS.Lambda.Function" => s.mayDo p .getParameter (.parameter id)
  | _ => true

def Stack.mayWrite (s : Stack) (p id : String) : Bool :=
  match s.kind id with
  | "AWS.S3.Bucket" => s.mayDo p .putObject (.objects id)
  | "AWS.SQS.Queue" => s.mayDo p .sendMessage (.resource id)
  | _ => true

def Stack.mayDelete (s : Stack) (p id : String) : Bool :=
  match s.kind id with
  | "AWS.S3.Bucket" => s.mayDo p .deleteObject (.objects id)
  | "AWS.SQS.Queue" => s.mayDo p .deleteMessage (.resource id)
  | _ => true

def Stack.mayList (s : Stack) (p id : String) : Bool :=
  s.mayDo p .listBucket (.resource id)

abbrev Decoder := Subject → Option Binding → Except String (List Statement)

def decodeGrants (decode : Decoder) (s : Subject) (b : Option Binding) : List Grant :=
  match decode s b with
  | .ok statements => statements.map (⟨s.id, ·⟩)
  | .error why => [⟨s.id, .unknown (b.map (·.field)) why⟩]

def Access.requests (r : Access) : List (Option Binding) :=
  none :: r.bindings.map some

def Access.grants (r : Access) (decode : Decoder) : List Grant :=
  r.requests.flatMap (decodeGrants decode r.subject)

def Policy.interpret (p : Policy) (decode : Decoder) : Stack :=
  ⟨p, p.resources.flatMap (·.grants decode)⟩

theorem addingGrant (s : Stack) (g : Grant) {p a t} (h : s.mayDo p a t) :
    ({s with grants := g :: s.grants} : Stack).mayDo p a t := by
  simp [Stack.mayDo] at h ⊢
  exact Or.inr h

theorem unknownAllows {d : Decoder} {p : Policy} {r : Access} {b : Option Binding} {why : String}
    (member : r ∈ p.resources) (asked : b ∈ r.requests) (failure : d r.subject b = .error why)
    (a : Action) (t : Target) : (p.interpret d).mayDo r.subject.id a t := by
  let g : Grant := ⟨r.subject.id, .unknown (b.map (·.field)) why⟩
  have hg : g ∈ decodeGrants d r.subject b := by
    rw [decodeGrants, failure]
    exact List.mem_cons_self
  refine List.any_eq_true.mpr ⟨g, List.mem_flatMap.mpr ⟨r, member,
    List.mem_flatMap.mpr ⟨b, asked, hg⟩⟩, ?_⟩
  simp only [g, Grant.allows, Statement.allows, Bool.and_true]
  rfl

theorem permitsMayDo {c : Comparison} (ok : permits c) (d : Decoder) {p a t}
    (h : (c.requested.interpret d).mayDo p a t) :
    (c.permitted.interpret d).mayDo p a t := by
  obtain ⟨g, hg, yes⟩ := List.any_eq_true.mp h
  obtain ⟨r, hr, used⟩ := List.mem_flatMap.mp hg
  obtain ⟨q, hq, cover⟩ := ((exactPolicy c).mp ok).2 r hr
  have ⟨⟨⟨⟨_, same⟩, bindings⟩, _⟩, _⟩ := (exactCoverage q r).mp cover
  refine List.any_eq_true.mpr ⟨g, List.mem_flatMap.mpr ⟨q, hq, ?_⟩, ?_⟩
  case refine_2 =>
    simp only [Policy.interpret, Bool.or_eq_true, Bool.and_eq_true, List.any_eq_true] at yes ⊢
    obtain direct | ⟨_, target, ht, physical⟩ := yes
    · exact .inl direct
    obtain ⟨other, ho, covers⟩ := ((exactPolicy c).mp ok).2 target ht
    rw [← ((exactCoverage _ _).mp covers).1.1.1.2] at physical
    exact .inr ⟨((exactPolicy c).mp ok).1.1.1.1.2, other, ho, physical⟩
  obtain ⟨b, asked, grant⟩ := List.mem_flatMap.mp used
  rw [Access.grants, same]
  refine List.mem_flatMap.mpr ⟨b, ?_, grant⟩
  simp only [Access.requests, List.mem_cons, List.mem_map] at asked ⊢
  exact asked.imp_right fun ⟨field, hf, e⟩ => ⟨field, bindings field hf, e⟩

end Spelter
