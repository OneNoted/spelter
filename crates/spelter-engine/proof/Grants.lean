import Approval
import Lean.Elab.Deriving.ToExpr
import Lean.Elab.Term

set_option warningAsError true

namespace Spelter

/- Keep the entire allowlist projection. Interpret statements once at elaboration,
   then let the kernel decide propositions over concrete constructors. -/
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
  deriving BEq, Lean.ToExpr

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

/-- A public URL lets even a caller outside the stack invoke the function via
    the URL. An unknown addition could contain a public URL as well. -/
def Grant.allows (g : Grant) (who : String) (a : Action) (t : Target) : Bool :=
  (decide (g.id = who) && g.statement.allows a t) ||
  (g.statement.exposes && t == .resource g.id && (a == .invokeFunctionUrl || a == .invokeFunction))

-- A resolved policy uses physical names. Include every matching subject,
-- even when names coincide across accounts, regions or configurations.
private def Subject.physical (s : Subject) (t : Target) : Option Target := do
  let name ← s.target
  match t with
  | .resource id => if id == s.id then some (.physical s.kind name false) else none
  | .objects id => if id == s.id then some (.physical s.kind name true) else none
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

/-- Lambda function URLs. An unknown provider addition could also expose its owner. -/
def Stack.public (s : Stack) : List String :=
  s.grants.filterMap fun g => if g.statement.exposes then some g.id else none

/-- No grant `who` holds lets it do `a` to a log group other than its own.
    The claim it stands for ranges over every name; this check is decidable. -/
def Stack.confined (s : Stack) (who : String) (a : Action) : Bool :=
  s.grants.all fun g => !(decide (g.id = who)) || match g.statement with
    | .allow actions resources => !(actions.contains a) || resources.all fun
      | .any => false
      | .exact (.logGroup name) => name == who
      | .exact _ => true
    | .unknown .. => false
    | .publicUrl | .rule .. | .mount .. => true

private theorem physicalLogGroup (r : Subject) (g : String) : r.physical (.logGroup g) = none := by
  unfold Subject.physical
  cases r.target <;> rfl

private theorem anyFalse {α} (l : List α) : (l.any fun _ => false) = false := by
  induction l <;> simp_all [List.any]

/-- What `confined` checks is what it stands for: `who` may do `a` to its
    own log group at most. -/
theorem confinedLogs {s : Stack} {who : String} {a : Action} (h : s.confined who a = true)
    {group : String} (may : s.mayDo who a (.logGroup group)) : group = who := by
  obtain ⟨g, mem, yes⟩ := List.any_eq_true.mp may
  have checked := List.all_eq_true.mp h g mem
  have nope : (Target.logGroup group == Target.resource g.id) = false := rfl
  simp only [physicalLogGroup, Option.any_none, anyFalse, Grant.allows, nope, Bool.and_false,
    Bool.false_and, Bool.or_false, Bool.and_eq_true, decide_eq_true_eq] at yes
  obtain ⟨same, allowed⟩ := yes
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
    | exact t =>
      cases t with
      | logGroup name =>
        have e : (name == group) = true := hit
        have o : (name == who) = true := one
        rw [beq_iff_eq] at e o
        rw [← e, o]
      | _ => exact absurd hit Bool.false_ne_true
  | unknown field why => exact absurd checked Bool.false_ne_true
  | publicUrl => exact absurd allowed Bool.false_ne_true
  | rule verbs groups resources names =>
    cases a <;> exact absurd allowed Bool.false_ne_true
  | mount action source key => exact absurd allowed Bool.false_ne_true

def Stack.holders (s : Stack) (a : Action) (t : Target) : List String :=
  s.principals.filter fun p => s.mayDo p a t

private def Stack.kind (s : Stack) (id : String) : String :=
  ((s.report.resources.find? (·.subject.id == id)).map (·.subject.kind)).getD ""

-- Data operations. Writing a message and deleting it are separate capabilities.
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

/- A decoder can see only the exact subject and one binding at a time.
   This restriction matters: a decoder depending on other bindings might
   retract grants when the allowlist grows. None selects provider additions. -/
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
