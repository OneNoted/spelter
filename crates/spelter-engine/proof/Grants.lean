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
  | basicExecutionRole
  | publicUrl
  | rule (verbs groups resources names : List String)
  | mount (action : Action) (source : String) (key : Option String)
  | unknown (field reason : String)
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

/-- A public URL lets even a caller outside the stack invoke the function via
    the URL. Other statements are grants to the declaring principal alone. -/
def Grant.allows (g : Grant) (who : String) (a : Action) (t : Target) : Bool :=
  match g.statement with
  | .publicUrl => t == .resource g.id && (a == .invokeFunctionUrl || a == .invokeFunction)
  | st => decide (g.id = who) && match st with
    | .unknown .. => true
    | .allow actions resources => actions.contains a && resources.any fun
      | .any => true
      | .exact target => target == t
    -- AWSLambdaBasicExecutionRole v1, Resource "*". The report supplies only its name.
    -- https://docs.aws.amazon.com/aws-managed-policy/latest/reference/AWSLambdaBasicExecutionRole.html
    | .basicExecutionRole => [.createLogGroup, .createLogStream, Action.putLogEvents].contains a
    | .rule verbs groups resources names => match a, t with
      | .verb v, .api group resource name =>
        selects verbs v && selects groups group && selects resources resource &&
          (names.isEmpty || names.contains name)
      | _, _ => false
    | .mount action source key => match t with
      | .key name k => action == a && source == name && (key.isNone || key == some k)
      | _ => false
    | .publicUrl => false

def Stack.mayDo (s : Stack) (who : String) (a : Action) (t : Target) : Bool :=
  s.grants.any (·.allows who a t)

def Stack.principals (s : Stack) : List String :=
  s.report.resources.map (·.subject.id)

def Stack.readersOfSecret (s : Stack) (name : String) : List String :=
  s.report.resources.filterMap fun r =>
    if r.secrets.any (·.name == name) then some r.subject.id else none

/-- Lambda function URLs. An unknown provider addition could also expose its owner. -/
def Stack.public (s : Stack) : List String :=
  s.grants.filterMap fun g => match g.statement with
    | .publicUrl | .unknown "additional" _ => some g.id
    | _ => none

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
  | .error why => [⟨s.id, .unknown (b.map (·.field) |>.getD "additional") why⟩]

def Access.grants (r : Access) (decode : Decoder) : List Grant :=
  decodeGrants decode r.subject none ++
    r.bindings.flatMap fun b => decodeGrants decode r.subject (some b)

def Policy.interpret (p : Policy) (decode : Decoder) : Stack :=
  ⟨p, p.resources.flatMap (·.grants decode)⟩

theorem addingGrant (s : Stack) (g : Grant) {p a t} (h : s.mayDo p a t) :
    ({s with grants := g :: s.grants} : Stack).mayDo p a t := by
  simp [Stack.mayDo] at h ⊢
  exact Or.inr h

theorem unknownAllows {d : Decoder} {s : Subject} {b : Option Binding} {why : String}
    (failure : d s b = .error why) (a : Action) (t : Target) :
    (decodeGrants d s b).any (·.allows s.id a t) := by
  simp only [decodeGrants, failure, List.any_cons, List.any_nil, Bool.or_false]
  change (decide (s.id = s.id) && true) = true
  rw [decide_eq_true rfl]
  rfl

theorem permitsMayDo {c : Comparison} (ok : permits c) (d : Decoder) {p a t}
    (h : (c.requested.interpret d).mayDo p a t) :
    (c.permitted.interpret d).mayDo p a t := by
  obtain ⟨g, hg, yes⟩ := List.any_eq_true.mp h
  obtain ⟨r, hr, used⟩ := List.mem_flatMap.mp hg
  obtain ⟨q, hq, cover⟩ := ((exactPolicy c).mp ok).2 r hr
  have ⟨⟨⟨⟨_, same⟩, bindings⟩, _⟩, _⟩ := (exactCoverage q r).mp cover
  refine List.any_eq_true.mpr ⟨g, List.mem_flatMap.mpr ⟨q, hq, ?_⟩, yes⟩
  simp only [Access.grants, same, List.mem_append, List.mem_flatMap] at used ⊢
  exact used.imp_right fun ⟨b, hb, granted⟩ => ⟨b, bindings b hb, granted⟩

end Spelter
