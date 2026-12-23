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
  | invokeFunction | invokeFunctionUrl | converse | getParameter
  | createLogGroup | createLogStream | putLogEvents
  | deliver | mountSecret | mountConfig | verb (name : String) | bind | watchedBy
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
  | bound (kind : String) (ids : List String)
  deriving DecidableEq, Repr, Lean.ToExpr

inductive Pattern where
  | any
  | exact (target : Target)
  | ofKind (kind : String)
  deriving Lean.ToExpr

inductive Statement where
  | allow (actions : List Action) (resources : List Pattern)
  | publicUrl
  | rule (verbs groups resources names : List String)
  | mount (action : Action) (source : String) (key : Option String)
  | scheduled
  | route (worker : String)
  | publishes (host : String)
  | routesAny
  /-- The subject is an object of `family`, looked up or declared, with the name it
  discloses when that is literal. -/
  | object (family : String) (lookup : Bool) (name : Option String)
  /-- The subject, a Worker, exports the class, workflow or entrypoint `name`. -/
  | exports (kind name : String)
  /-- Messages the subject fails to handle from `queue` go on to `target`. -/
  | forwards (queue target : String)
  /-- A Cloudflare service outside the stack may read the subject's secret. -/
  | shares (service : String)
  /-- A container runs beside each object of the class `name` of `worker`, and may reach
  the internet or not, or the subject does not say. -/
  | container (worker name : String) (internet : Option Bool)
  /-- The subject, a policy, allows whoever takes `role` these actions. -/
  | lends (role : String) (actions : List Action) (resources : List Pattern)
  /-- The subject, a policy, allows whoever takes `role` something that is not understood. -/
  | obscure (role reason : String)
  /-- The subject, a role, may be taken only by the Worker `identity` identifies. -/
  | trusts (identity : String)
  | identifies (worker : String)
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

def Pattern.matches : Pattern → Target → Bool
  | .any, _ => true
  | .exact target, t => target == t
  | .ofKind kind, .bound k _ => k == kind
  | .ofKind _, _ => false

def Statement.allows (st : Statement) (a : Action) (t : Target) : Bool :=
  match st with
  | .unknown .. => true
  | .allow actions resources => actions.contains a && resources.any (·.matches t)
  | .rule verbs groups resources names => match a, t with
    | .verb v, .api group resource name =>
      selects verbs v && selects groups group && selects resources resource &&
        (names.isEmpty || names.contains name)
    | _, _ => false
  | .mount action source key => match t with
    | .key name k => action == a && source == name && (key.isNone || key == some k)
    | _ => false
  | .publicUrl | .scheduled | .route _ | .publishes _ | .routesAny | .object .. | .exports .. | .forwards .. | .shares _
  | .container .. | .lends .. | .obscure .. | .trusts _ | .identifies _ =>
    false -- checked separately

-- A public Lambda function URL allows callers outside the stack to invoke the function.
-- https://docs.aws.amazon.com/lambda/latest/dg/urls-auth.html#urls-auth-none
def Grant.allows (g : Grant) (who : String) (a : Action) (t : Target) : Bool :=
  (decide (g.id = who) && g.statement.allows a t) ||
  (g.statement.exposes && t == .resource g.id && (a == .invokeFunctionUrl || a == .invokeFunction))

-- A log group's name holds no `:`.
-- https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_CreateLogGroup.html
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
      | .exact _ | .ofKind _ => true
    | .unknown .. => false
    | .publicUrl | .rule .. | .mount .. | .scheduled | .route _ | .publishes _ | .routesAny
    | .object .. | .exports .. | .forwards .. | .shares _ | .container .. | .lends .. | .obscure .. | .trusts _ | .identifies _ => true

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
        | .exact _ | .ofKind _ => true
      | .unknown .. => false
      | .publicUrl | .rule .. | .mount .. | .scheduled | .route _ | .publishes _ | .routesAny
      | .object .. | .exports .. | .forwards .. | .shares _ | .container .. | .lends .. | .obscure .. | .trusts _ | .identifies _ => true) = true)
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
    | ofKind kind =>
      rcases shape with ⟨_, rfl⟩ | ⟨_, _, rfl⟩ <;> simp [Pattern.matches] at hit
    | exact target =>
      simp only [Pattern.matches, beq_iff_eq] at hit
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
  | publicUrl | scheduled | route _ | publishes _ | routesAny | object _ _ _ | exports _ _ | forwards _ _ | shares _
  | container _ _ _ | lends _ _ _ | obscure _ _ | trusts _ | identifies _ =>
    exact absurd allowed Bool.false_ne_true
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

private def workers : List String := ["Cloudflare.Worker", "Cloudflare.WorkerScript"]

/-- For each kind of `.bound` target that names a resource, the kinds that resource may have. -/
def boundKinds : List (String × List String) := [
  ("d1", ["Cloudflare.D1.Database"]), ("kv_namespace", ["Cloudflare.KV.Namespace"]),
  ("r2_bucket", ["Cloudflare.R2.Bucket"]), ("queue", ["Cloudflare.Queue"]),
  ("hyperdrive", ["Cloudflare.Hyperdrive.Config"]), ("vectorize", ["Cloudflare.Vectorize.Index"]),
  ("ai_search", ["Cloudflare.AiSearch.Instance"]),
  ("secrets_store_secret", ["Cloudflare.SecretsStore.Secret", "Cloudflare.SecretsStore.ManagedSecret"]),
  ("mtls_certificate", ["Cloudflare.MtlsCertificate"]),
  ("service", workers), ("calls", workers), ("durable_object_namespace", workers), ("workflow", workers),
  ("tail_consumer", workers), ("vpc_service", ["Cloudflare.Private.Service"]),
  ("flagship", ["Cloudflare.Flagship.App"]), ("federated_credential", ["AWS.Worker.Role"])]

private def Target.claims : Target → List (List String × String)
  | .bound kind (id :: _) => ((boundKinds.find? (·.1 == kind)).map fun (_, kinds) => (kinds, id)).toList
  | .delivery queue w =>
    [(["Cloudflare.Queue", "AWS.SQS.Queue"], queue), ("AWS.Lambda.Function" :: workers, w)]
  | _ => []

/-- Each resource a statement names, with the kinds it may have. -/
private def Statement.claims : Statement → List (List String × String)
  | .allow _ resources => resources.flatMap fun
    | .exact t => t.claims
    | _ => []
  | .route w | .container w _ _ => [(workers, w)]
  | .forwards queue target => [(["Cloudflare.Queue"], queue), (["Cloudflare.Queue"], target)]
  | _ => []

private def Policy.misnames (p : Policy) (claim : List String × String) : Bool :=
  p.resources.any fun r => r.subject.id == claim.2 && !claim.1.contains r.subject.kind

private def Policy.wrong (p : Policy) (g : Grant) : List (List String × String) :=
  g.statement.claims.filter p.misnames

private def Policy.unknownFor (p : Policy) (g : Grant) : Grant :=
  ⟨g.id, .unknown none s!"names {", ".intercalate ((p.wrong g).map (·.2))} as a kind it is not"⟩

/-- A grant whose reference names a resource of another kind is unknown, and might route
the public to any Worker. -/
private def Policy.check (p : Policy) (g : Grant) : List Grant :=
  if (p.wrong g).isEmpty then [g] else [p.unknownFor g, ⟨g.id, .routesAny⟩]

private def differ : Option String → Option String → Bool
  | some a, some b => a != b
  | _, _ => false

/-- Two disclosures of `family` that may be one object: one is looked up, and their
names are not both literal and different. -/
private def Statement.sameAs (family : String) : Statement → Statement → Bool
  | .object f lookup name, .object f' lookup' name' =>
    f == family && f' == family && (lookup || lookup') && !differ name name'
  | _, _ => false

/-- Other subjects of `family` that may be the object `id` is. -/
def mayBe (gs : List Grant) (family id : String) : List String :=
  gs.filterMap fun j =>
    if j.id != id && gs.any (fun i => i.id == id && i.statement.sameAs family j.statement)
    then some j.id else none

private def family (kind : String) : String :=
  if ["durable_object_namespace", "workflow", "calls", "tail_consumer"].contains kind then "service" else kind

/-- Every other subject that may be the object `id` is, of whatever family it is. -/
def alike (gs : List Grant) (id : String) : List String :=
  gs.flatMap fun g => match g.statement with
    | .object family _ _ => if g.id = id then mayBe gs family id else []
    | _ => []

private def pairs (gs : List Grant) (a b : String) : List (String × String) :=
  (alike gs b).map (a, ·) ++ (alike gs a).flatMap fun x => (b :: alike gs b).map (x, ·)

private def aliases (gs : List Grant) : Target → List Target
  | .resource id => (alike gs id).map .resource
  | .objects id => (alike gs id).map .objects
  | .logGroup id => (alike gs id).map .logGroup
  | .bound kind (id :: rest) => (mayBe gs (family kind) id).map fun j => .bound kind (j :: rest)
  | .delivery queue w => (pairs gs queue w).map fun (q, w) => .delivery q w
  | _ => []

private def Grant.aliased (gs : List Grant) (g : Grant) : List Grant :=
  match g.statement with
  | .allow actions resources =>
    (resources.flatMap fun | .exact t => aliases gs t | _ => []).map fun t =>
      ⟨g.id, .allow actions [.exact t]⟩
  | .route w => (mayBe gs "service" w).map fun w => ⟨g.id, .route w⟩
  | .forwards q d => (pairs gs q d).map fun (q, d) => ⟨g.id, .forwards q d⟩
  | _ => []

/-- The grants, each checked against the kinds of what it names, then each again for
every other object its target may be. -/
def Policy.resolve (p : Policy) (gs : List Grant) : List Grant :=
  let checked := gs.flatMap p.check
  checked ++ checked.flatMap (·.aliased checked)

/-- The roles in another cloud a statement lets its subject, a Worker, take. -/
def Statement.roles : Statement → List String
  | .allow actions resources =>
    if actions.contains .bind then resources.filterMap fun
      | .exact (.bound kind (role :: _)) => if kind == "federated_credential" then some role else none
      | _ => none
    else []
  | _ => []

private def trusted (gs : List Grant) (role worker : String) : Bool :=
  gs.any fun r => r.id == role && match r.statement with
    | .trusts identity => gs.any fun i => i.id == identity && match i.statement with
      | .identifies w => w == worker
      | _ => false
    | _ => false

private def takers (gs : List Grant) (role : String) : List String :=
  (gs.filter fun g => g.statement.roles.contains role && trusted gs role g.id).map (·.id)

/-- Whether a policy that is not understood may belong to `role`. One whose role is not
understood either may belong to any. -/
private def Policy.obscures (p : Policy) (gs : List Grant) (role : String) : Bool :=
  gs.any fun g => match g.statement with
    | .obscure r _ => r == role
    | .unknown .. => p.resources.any fun r => r.subject.id == g.id && r.subject.kind == "AWS.Worker.Policy"
    | _ => false

/-- Everything about `role` is understood: the report is not resolved, the role trusts
`worker`, and every policy that may belong to it was read. -/
def Policy.understands (p : Policy) (gs : List Grant) (worker role : String) : Bool :=
  !p.resolved && trusted gs role worker && !p.obscures gs role

/-- The subject may take some role that the statement does not name. -/
private def Statement.vague : Statement → Bool
  | .allow actions resources => actions.contains .bind && resources.any fun
    | .any => true
    | .ofKind kind => kind == "federated_credential"
    | .exact _ => false
  | _ => false

private def doubt (g : Grant) : Grant :=
  ⟨g.id, .unknown (some "federated_credential") (if g.statement.vague
    then "it may take a role that is not named"
    else s!"{", ".intercalate g.statement.roles} or a policy of it is not understood, or does not trust it")⟩

private def Policy.joined (p : Policy) (gs : List Grant) (g : Grant) : List Grant :=
  match g.statement with
  | .lends role actions resources =>
    if p.resolved then [⟨g.id, .unknown none "a resolved report does not say who takes its role"⟩]
    else if (takers gs role).isEmpty then
      [⟨g.id, .unknown none s!"no Worker takes {role} and is trusted by it"⟩]
    else (takers gs role).map (⟨·, .allow actions resources⟩)
  | .obscure _ why => [⟨g.id, .unknown none why⟩]
  | st =>
    if st.vague || st.roles.any (fun role => !p.understands gs g.id role) then [doubt g] else []

def Policy.join (p : Policy) (gs : List Grant) : List Grant :=
  gs ++ gs.flatMap (p.joined gs)

def Policy.interpret (p : Policy) (decode : Decoder) : Stack :=
  ⟨p, p.resolve (p.join (p.resources.flatMap (·.grants decode)))⟩

private def Statement.isObject : Statement → Bool
  | .object .. => true
  | _ => false

private theorem sameAsObjects {f : String} {a b : Statement} (h : a.sameAs f b = true) :
    a.isObject = true ∧ b.isObject = true := by
  cases a <;> cases b <;> simp_all [Statement.sameAs, Statement.isObject]

private theorem mayBeMono {xs ys : List Grant} (sub : ∀ g ∈ xs, g.statement.isObject → g ∈ ys)
    {f id j : String} (h : j ∈ mayBe xs f id) : j ∈ mayBe ys f id := by
  obtain ⟨g, hg, e⟩ := List.mem_filterMap.mp h
  split at e
  · next c =>
    simp only [Bool.and_eq_true, List.any_eq_true] at c
    obtain ⟨ne, i, hi, same, hit⟩ := c
    have c' : (g.id != id && ys.any fun i => i.id == id && i.statement.sameAs f g.statement) = true := by
      simp only [Bool.and_eq_true, List.any_eq_true]
      exact ⟨ne, i, sub i hi (sameAsObjects hit).1, same, hit⟩
    refine List.mem_filterMap.mpr ⟨g, sub g hg (sameAsObjects hit).2, ?_⟩
    simp only [c', ↓reduceIte]
    exact e
  · exact absurd e (by simp)

private theorem alikeMono {xs ys : List Grant} (sub : ∀ g ∈ xs, g.statement.isObject → g ∈ ys)
    {id j : String} (h : j ∈ alike xs id) : j ∈ alike ys id := by
  obtain ⟨g, hg, hit⟩ := List.mem_flatMap.mp h
  cases hs : g.statement <;> simp only [hs, List.not_mem_nil] at hit
  split at hit
  · next same =>
    refine List.mem_flatMap.mpr ⟨g, sub g hg (by simp [hs, Statement.isObject]), ?_⟩
    simp only [hs, same, ↓reduceIte]
    exact mayBeMono sub hit
  · exact absurd hit List.not_mem_nil

private theorem pairsMono {xs ys : List Grant} (sub : ∀ g ∈ xs, g.statement.isObject → g ∈ ys)
    {a b : String} {x : String × String} (h : x ∈ pairs xs a b) : x ∈ pairs ys a b := by
  simp only [pairs, List.mem_append, List.mem_map, List.mem_flatMap] at h ⊢
  rcases h with ⟨y, hy, e⟩ | ⟨z, hz, y, hy, e⟩
  · exact .inl ⟨y, alikeMono sub hy, e⟩
  · refine .inr ⟨z, alikeMono sub hz, y, ?_, e⟩
    rcases List.mem_cons.mp hy with same | later
    · exact List.mem_cons.mpr (.inl same)
    · exact List.mem_cons_of_mem _ (alikeMono sub later)

private theorem aliasesMono {xs ys : List Grant} (sub : ∀ g ∈ xs, g.statement.isObject → g ∈ ys)
    {t u : Target} (h : u ∈ aliases xs t) : u ∈ aliases ys t := by
  match t with
  | .bound kind (id :: rest) =>
    obtain ⟨j, hj, e⟩ := List.mem_map.mp h
    exact List.mem_map.mpr ⟨j, mayBeMono sub hj, e⟩
  | .delivery queue w =>
    obtain ⟨x, hx, e⟩ := List.mem_map.mp h
    exact List.mem_map.mpr ⟨x, pairsMono sub hx, e⟩
  | .resource _ | .objects _ | .logGroup _ =>
    obtain ⟨j, hj, e⟩ := List.mem_map.mp h
    exact List.mem_map.mpr ⟨j, alikeMono sub hj, e⟩
  | .bound _ [] | .physical .. | .parameter _ | .key .. | .api .. | .worker .. =>
    simp [aliases] at h

private theorem aliasedMono {xs ys : List Grant} (sub : ∀ g ∈ xs, g.statement.isObject → g ∈ ys)
    {g h : Grant} (mem : h ∈ g.aliased xs) : h ∈ g.aliased ys := by
  unfold Grant.aliased at mem ⊢
  cases hs : g.statement <;> simp only [hs, List.not_mem_nil] at mem ⊢
  case allow actions resources =>
    obtain ⟨t, ht, e⟩ := List.mem_map.mp mem
    refine List.mem_map.mpr ⟨t, ?_, e⟩
    obtain ⟨p, hp, hit⟩ := List.mem_flatMap.mp ht
    refine List.mem_flatMap.mpr ⟨p, hp, ?_⟩
    cases p with
    | exact u => exact aliasesMono sub hit
    | any | ofKind _ => simp at hit
  case route w =>
    obtain ⟨w, hw, e⟩ := List.mem_map.mp mem
    exact List.mem_map.mpr ⟨w, mayBeMono sub hw, e⟩
  case forwards q d =>
    obtain ⟨x, hx, e⟩ := List.mem_map.mp mem
    exact List.mem_map.mpr ⟨x, pairsMono sub hx, e⟩

private theorem aliasedId {gs : List Grant} {g h : Grant} (mem : h ∈ g.aliased gs) :
    h.id = g.id := by
  unfold Grant.aliased at mem
  cases hs : g.statement <;> simp only [hs, List.not_mem_nil] at mem
  all_goals obtain ⟨_, _, rfl⟩ := List.mem_map.mp mem; rfl

private theorem checkClean {p : Policy} {g : Grant} (h : (p.wrong g).isEmpty = true) :
    p.check g = [g] := by
  simp only [Policy.check, h, ite_true]

private theorem checkDirty {p : Policy} {g : Grant} (h : (p.wrong g).isEmpty = false) :
    p.check g = [p.unknownFor g, ⟨g.id, .routesAny⟩] := by
  simp only [Policy.check, h, Bool.false_eq_true, ite_false]

private theorem checkId {p : Policy} {g h : Grant} (mem : h ∈ p.check g) : h.id = g.id := by
  cases hw : (p.wrong g).isEmpty
  · rw [checkDirty hw] at mem
    simp only [List.mem_cons, List.not_mem_nil, or_false] at mem
    rcases mem with rfl | rfl <;> rfl
  · rw [checkClean hw, List.mem_singleton] at mem
    rw [mem]

private theorem resolveId {p : Policy} {gs : List Grant} {g : Grant} (h : g ∈ p.resolve gs) :
    ∃ g₀ ∈ gs, g.id = g₀.id := by
  have checked : ∀ {h : Grant}, h ∈ gs.flatMap p.check → ∃ g₀ ∈ gs, h.id = g₀.id := fun mem => by
    obtain ⟨g₀, h₀, made⟩ := List.mem_flatMap.mp mem
    exact ⟨g₀, h₀, checkId made⟩
  rcases List.mem_append.mp h with direct | more
  · exact checked direct
  · obtain ⟨g₁, h₁, made⟩ := List.mem_flatMap.mp more
    obtain ⟨g₀, h₀, same⟩ := checked h₁
    exact ⟨g₀, h₀, (aliasedId made).trans same⟩

/-- `g'` allows everything `g` allows. -/
private def Grant.covers (g' g : Grant) : Prop :=
  ∀ who a t, g.allows who a t = true → g'.allows who a t = true

private theorem unknownCovers {p : Policy} {g₀ g : Grant} (same : g.id = g₀.id) :
    (p.unknownFor g₀).covers g := by
  intro who a t yes
  simp only [Grant.allows, Policy.unknownFor, Statement.allows, Statement.exposes, Bool.and_true,
    Bool.true_and, ← same] at yes ⊢
  rcases Bool.or_eq_true_iff.mp yes with direct | url
  · exact Bool.or_eq_true_iff.mpr (.inl (Bool.and_eq_true_iff.mp direct).1)
  · obtain ⟨exposed, invoked⟩ := Bool.and_eq_true_iff.mp url
    exact Bool.or_eq_true_iff.mpr (.inr (Bool.and_eq_true_iff.mpr
      ⟨(Bool.and_eq_true_iff.mp exposed).2, invoked⟩))

private theorem wrongMono {c : Comparison} (ok : permits c) {g : Grant}
    (h : (c.requested.wrong g).isEmpty = false) : (c.permitted.wrong g).isEmpty = false := by
  cases hr : c.requested.wrong g with
  | nil => rw [hr] at h; exact absurd h (by decide)
  | cons x _ =>
    have hx : x ∈ c.requested.wrong g := by rw [hr]; exact List.mem_cons_self
    obtain ⟨claimed, wrong⟩ := List.mem_filter.mp hx
    obtain ⟨r, hr, hit⟩ := List.any_eq_true.mp wrong
    obtain ⟨q, hq, cover⟩ := ((exactPolicy c).mp ok).2 r hr
    have same := ((exactCoverage q r).mp cover).1.1.1.2
    have there : x ∈ c.permitted.wrong g :=
      List.mem_filter.mpr ⟨claimed, List.any_eq_true.mpr ⟨q, hq, by rw [same]; exact hit⟩⟩
    cases hp : c.permitted.wrong g with
    | nil => rw [hp] at there; exact absurd there List.not_mem_nil
    | cons => rfl

private theorem cleanBefore {c : Comparison} (ok : permits c) {g : Grant}
    (h : (c.permitted.wrong g).isEmpty = true) : (c.requested.wrong g).isEmpty = true := by
  cases hr : (c.requested.wrong g).isEmpty
  · rw [wrongMono ok hr] at h; exact absurd h (by decide)
  · rfl

private theorem checkCovers {c : Comparison} (ok : permits c) {g₀ g : Grant}
    (h : g ∈ c.requested.check g₀) : ∃ g' ∈ c.permitted.check g₀, g'.covers g := by
  cases hp : (c.permitted.wrong g₀).isEmpty
  · rw [checkDirty hp]
    exact ⟨_, List.mem_cons_self, unknownCovers (checkId h)⟩
  · rw [checkClean (cleanBefore ok hp), List.mem_singleton] at h
    rw [checkClean hp, h]
    exact ⟨g₀, List.mem_singleton_self _, fun _ _ _ yes => yes⟩

private theorem objectClean {p : Policy} {g : Grant} (h : g.statement.isObject = true) :
    (p.wrong g).isEmpty = true := by
  have : g.statement.claims = [] := by
    cases hs : g.statement <;> simp_all [Statement.isObject, Statement.claims]
  simp [Policy.wrong, this]

private theorem resolveCovers {c : Comparison} (ok : permits c) {gs gs' : List Grant}
    (sub : ∀ g ∈ gs, g ∈ gs') {g : Grant} (h : g ∈ c.requested.resolve gs) :
    ∃ g' ∈ c.permitted.resolve gs', g'.covers g := by
  have objects : ∀ g ∈ gs.flatMap c.requested.check, g.statement.isObject →
      g ∈ gs'.flatMap c.permitted.check := fun g mem object => by
    obtain ⟨g₀, h₀, made⟩ := List.mem_flatMap.mp mem
    cases hr : (c.requested.wrong g₀).isEmpty
    · rw [checkDirty hr] at made
      simp only [List.mem_cons, List.not_mem_nil, or_false] at made
      rcases made with rfl | rfl <;> simp [Policy.unknownFor, Statement.isObject] at object
    · rw [checkClean hr, List.mem_singleton] at made
      subst made
      exact List.mem_flatMap.mpr ⟨g, sub g h₀, by
        rw [checkClean (objectClean object)]; exact List.mem_singleton_self _⟩
  rcases List.mem_append.mp h with direct | more
  · obtain ⟨g₀, h₀, made⟩ := List.mem_flatMap.mp direct
    obtain ⟨g', h', covers⟩ := checkCovers ok made
    exact ⟨g', List.mem_append_left _ (List.mem_flatMap.mpr ⟨g₀, sub g₀ h₀, h'⟩), covers⟩
  · obtain ⟨g₁, h₁, made⟩ := List.mem_flatMap.mp more
    obtain ⟨g₀, h₀, checked⟩ := List.mem_flatMap.mp h₁
    cases hp : (c.permitted.wrong g₀).isEmpty
    · refine ⟨c.permitted.unknownFor g₀, List.mem_append_left _
        (List.mem_flatMap.mpr ⟨g₀, sub g₀ h₀, by rw [checkDirty hp]; exact List.mem_cons_self⟩), ?_⟩
      exact unknownCovers ((aliasedId made).trans (checkId checked))
    · rw [checkClean (cleanBefore ok hp), List.mem_singleton] at checked
      subst checked
      have there : g₁ ∈ gs'.flatMap c.permitted.check :=
        List.mem_flatMap.mpr ⟨g₁, sub g₁ h₀, by rw [checkClean hp]; exact List.mem_singleton_self _⟩
      exact ⟨g, List.mem_append_right _ (List.mem_flatMap.mpr ⟨g₁, there, aliasedMono objects made⟩),
        fun _ _ _ yes => yes⟩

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
  have kept : g ∈ (p.join (p.resources.flatMap (·.grants d))).flatMap p.check :=
    List.mem_flatMap.mpr ⟨g, List.mem_append_left _
      (List.mem_flatMap.mpr ⟨r, member, List.mem_flatMap.mpr ⟨b, asked, hg⟩⟩),
      by rw [checkClean (by simp [Policy.wrong, Statement.claims])]; exact List.mem_singleton_self _⟩
  refine List.any_eq_true.mpr ⟨g, List.mem_append_left _ kept, ?_⟩
  simp only [g, Grant.allows, Statement.allows, Bool.and_true]
  rfl

private theorem elemOfMem {p : String} : ∀ {l : List String}, p ∈ l → l.elem p = true
  | b :: bs, h => by
    cases hb : (p == b) with
    | true => simp only [List.elem, hb]
    | false =>
      rcases List.mem_cons.mp h with same | later
      · subst same
        have : (p == p) = true := decide_eq_true rfl
        rw [this] at hb
        exact Bool.noConfusion hb
      · simp only [List.elem, hb]
        exact elemOfMem later

private theorem joinId {p : Policy} {gs : List Grant} {g : Grant} (h : g ∈ p.join gs) :
    ∃ g₀ ∈ gs, g.id = g₀.id := by
  rcases List.mem_append.mp h with direct | more
  · exact ⟨g, direct, rfl⟩
  · obtain ⟨g₀, h₀, made⟩ := List.mem_flatMap.mp more
    unfold Policy.joined at made
    split at made
    · split at made
      · rw [List.mem_singleton.mp made]; exact ⟨g₀, h₀, rfl⟩
      · split at made
        · rw [List.mem_singleton.mp made]; exact ⟨g₀, h₀, rfl⟩
        · obtain ⟨w, hw, rfl⟩ := List.mem_map.mp made
          obtain ⟨g₁, h₁, rfl⟩ := List.mem_map.mp hw
          exact ⟨g₁, (List.mem_filter.mp h₁).1, rfl⟩
    · rw [List.mem_singleton.mp made]; exact ⟨g₀, h₀, rfl⟩
    · split at made
      · rw [List.mem_singleton.mp made]; exact ⟨g₀, h₀, rfl⟩
      · exact absurd made List.not_mem_nil

private theorem joinedResolved {p p' : Policy} (h : p.resolved = true) (h' : p'.resolved = true)
    {gs gs' : List Grant} {g : Grant} : p.joined gs g = p'.joined gs' g := by
  unfold Policy.joined Policy.understands
  split <;> simp only [h, h', ↓reduceIte, Bool.not_true, Bool.false_and, Bool.not_false]

private theorem resolveKeeps {p : Policy} {gs : List Grant} {g : Grant} (h : g ∈ gs) :
    ∃ g' ∈ p.resolve gs, g'.covers g := by
  cases hw : (p.wrong g).isEmpty
  · exact ⟨p.unknownFor g, List.mem_append_left _ (List.mem_flatMap.mpr
      ⟨g, h, by rw [checkDirty hw]; exact List.mem_cons_self⟩), unknownCovers rfl⟩
  · exact ⟨g, List.mem_append_left _ (List.mem_flatMap.mpr
      ⟨g, h, by rw [checkClean hw]; exact List.mem_singleton_self _⟩), fun _ _ _ yes => yes⟩

private theorem mayDoOf {p : Policy} {d : Decoder} {g : Grant} {who : String} {a : Action}
    {t : Target} (h : g ∈ p.join (p.resources.flatMap (·.grants d)))
    (yes : g.allows who a t = true) : (p.interpret d).mayDo who a t := by
  obtain ⟨g', mem, covers⟩ := resolveKeeps (p := p) h
  exact List.any_eq_true.mpr ⟨g', mem, Bool.or_eq_true_iff.mpr (.inl (covers _ _ _ yes))⟩

/-- The grants of a policy, each checked against the kinds of what it names. -/
def Policy.checked (p : Policy) (d : Decoder) : List Grant :=
  (p.join (p.resources.flatMap (·.grants d))).flatMap p.check

/-- Whoever may do something to an object the program looks up may do it to the same object
under every other ID it is looked up as. -/
theorem lookupsAlike {p : Policy} {d : Decoder} {g one other : Grant} {family : String}
    {name name' : Option String} {actions : List Action} {resources : List Pattern} {a : Action}
    (grant : g ∈ p.checked d) (allows : g.statement = .allow actions resources)
    (does : actions.contains a = true) (names : .exact (.resource one.id) ∈ resources)
    (first : one ∈ p.checked d) (called : one.statement = .object family true name)
    (second : other ∈ p.checked d) (known : other.statement = .object family true name')
    (same : differ name name' = false) (apart : other.id ≠ one.id) :
    (p.interpret d).mayDo g.id a (.resource other.id) := by
  have self (text : String) : (text == text) = true := decide_eq_true rfl
  have hit : (other.id != one.id && (p.checked d).any fun i =>
      i.id == one.id && i.statement.sameAs family other.statement) = true :=
    Bool.and_eq_true_iff.mpr ⟨bne_iff_ne.mpr apart,
      List.any_eq_true.mpr ⟨one, first, by
        simp only [called, known, Statement.sameAs, same, self, Bool.true_or, Bool.not_false,
          Bool.true_and]⟩⟩
  have found : other.id ∈ alike (p.checked d) one.id := List.mem_flatMap.mpr ⟨one, first, by
    simp only [called, ↓reduceIte]
    exact List.mem_filterMap.mpr ⟨other, second, by simp only [hit, ↓reduceIte]⟩⟩
  refine List.any_eq_true.mpr ⟨⟨g.id, .allow actions [.exact (.resource other.id)]⟩,
    List.mem_append_right _ (List.mem_flatMap.mpr ⟨g, grant, ?_⟩), ?_⟩
  · simp only [Grant.aliased, allows]
    exact List.mem_map.mpr ⟨_, List.mem_flatMap.mpr
      ⟨_, names, List.mem_map.mpr ⟨_, found, rfl⟩⟩, rfl⟩
  · simp only [Grant.allows, Statement.allows, Pattern.matches, does, List.any_cons, BEq.rfl,
      decide_true, Bool.true_or, Bool.true_and]

private theorem doubtful {p : Policy} {d : Decoder} {w : Grant}
    (worker : w ∈ p.resources.flatMap (·.grants d))
    (cause : (w.statement.vague || w.statement.roles.any fun role =>
      !p.understands (p.resources.flatMap (·.grants d)) w.id role) = true)
    (a : Action) (t : Target) : (p.interpret d).mayDo w.id a t := by
  refine mayDoOf (g := doubt w) (List.mem_append_right _ (List.mem_flatMap.mpr ⟨w, worker, ?_⟩)) ?_
  · unfold Policy.joined
    split
    · next e => rw [e] at cause; exact absurd cause (by simp [Statement.vague, Statement.roles])
    · next e => rw [e] at cause; exact absurd cause (by simp [Statement.vague, Statement.roles])
    · rw [ite_eq_left cause]; exact List.mem_singleton_self _
  · simp only [doubt, Grant.allows, Statement.allows, decide_true, Bool.true_and, Bool.true_or]

/-- Whoever may take a role, by naming it or not, may do anything, or takes exactly that role
and everything about it is understood. -/
theorem roleUnderstood {p : Policy} {d : Decoder} {w : Grant}
    (worker : w ∈ p.resources.flatMap (·.grants d)) {role : String}
    (takes : w.statement.allows .bind (.bound "federated_credential" [role]) = true) :
    (∀ a t, (p.interpret d).mayDo w.id a t) ∨
    (role ∈ w.statement.roles ∧ p.understands (p.resources.flatMap (·.grants d)) w.id role) := by
  cases sure : (w.statement.vague || w.statement.roles.any fun role =>
      !p.understands (p.resources.flatMap (·.grants d)) w.id role)
  · obtain ⟨clear, roles⟩ := Bool.or_eq_false_iff.mp sure
    cases hs : w.statement with
    | unknown field why =>
      exact .inl fun a t => mayDoOf (List.mem_append_left _ worker) (by
        simp only [Grant.allows, hs, Statement.allows, decide_true, Bool.true_and, Bool.true_or])
    | allow actions resources =>
      rw [hs] at takes clear
      simp only [Statement.allows, Bool.and_eq_true, List.any_eq_true] at takes
      obtain ⟨binds, pattern, mem, hit⟩ := takes
      simp only [Statement.vague, binds, Bool.true_and] at clear
      have named := List.any_eq_false.mp clear
      cases pattern with
      | any => exact absurd rfl (named _ mem)
      | ofKind kind =>
        have same : "federated_credential" = kind := of_decide_eq_true hit
        subst same
        exact absurd (decide_eq_true rfl) (named _ mem)
      | exact target =>
        simp only [Pattern.matches, beq_iff_eq] at hit
        have taken : role ∈ w.statement.roles := by
          rw [hs]
          simp only [Statement.roles, binds, ↓reduceIte]
          exact List.mem_filterMap.mpr ⟨_, mem, by rw [hit]; rfl⟩
        refine .inr ⟨hs ▸ taken, ?_⟩
        cases known : p.understands (p.resources.flatMap (·.grants d)) w.id role with
        | true => rfl
        | false => exact absurd (by rw [known]; rfl) (List.any_eq_false.mp roles role taken)
    | rule => simp [hs, Statement.allows] at takes
    | mount => simp [hs, Statement.allows] at takes
    | publicUrl | scheduled | route _ | publishes _ | routesAny | object _ _ _ | exports _ _
    | forwards _ _ | shares _ | container _ _ _ | lends _ _ _ | obscure _ _ | trusts _
    | identifies _ => simp [hs, Statement.allows] at takes
  · exact .inl (doubtful worker sure)

/-- Whoever may take a role may do anything when some policy cannot be decoded: nothing says
whose it is. -/
theorem unreadPolicy {p : Policy} {d : Decoder} {r : Access} {b : Option Binding} {why : String}
    (member : r ∈ p.resources) (policy : r.subject.kind = "AWS.Worker.Policy")
    (asked : b ∈ r.requests) (failure : d r.subject b = .error why) {w : Grant}
    (worker : w ∈ p.resources.flatMap (·.grants d)) {role : String}
    (takes : w.statement.allows .bind (.bound "federated_credential" [role]) = true)
    (a : Action) (t : Target) : (p.interpret d).mayDo w.id a t := by
  rcases roleUnderstood worker takes with anything | ⟨_, sure⟩
  · exact anything a t
  · have unread : (⟨r.subject.id, .unknown (b.map (·.field)) why⟩ : Grant) ∈
        p.resources.flatMap (·.grants d) := by
      refine List.mem_flatMap.mpr ⟨r, member, List.mem_flatMap.mpr ⟨b, asked, ?_⟩⟩
      rw [decodeGrants, failure]
      exact List.mem_cons_self
    have obscured : p.obscures (p.resources.flatMap (·.grants d)) role = true :=
      List.any_eq_true.mpr ⟨_, unread, List.any_eq_true.mpr ⟨r, member,
        Bool.and_eq_true_iff.mpr ⟨decide_eq_true rfl, decide_eq_true policy⟩⟩⟩
    obtain ⟨_, clear⟩ := Bool.and_eq_true_iff.mp sure
    rw [obscured] at clear
    exact absurd clear Bool.false_ne_true

/-- Whoever may take a role may do anything when a policy of the role is not understood. -/
theorem obscurePolicy {p : Policy} {d : Decoder} {g w : Grant} {role why : String}
    (policy : g ∈ p.resources.flatMap (·.grants d)) (unclear : g.statement = .obscure role why)
    (worker : w ∈ p.resources.flatMap (·.grants d))
    (takes : w.statement.allows .bind (.bound "federated_credential" [role]) = true)
    (a : Action) (t : Target) : (p.interpret d).mayDo w.id a t := by
  rcases roleUnderstood worker takes with anything | ⟨_, sure⟩
  · exact anything a t
  · have obscured : p.obscures (p.resources.flatMap (·.grants d)) role = true :=
      List.any_eq_true.mpr ⟨_, policy, by rw [unclear]; exact decide_eq_true rfl⟩
    obtain ⟨_, clear⟩ := Bool.and_eq_true_iff.mp sure
    rw [obscured] at clear
    exact absurd clear Bool.false_ne_true

/-- Whoever may take a role may do all that a policy of the role allows. -/
theorem roleComplete {p : Policy} {d : Decoder} {g w : Grant}
    (policy : g ∈ p.resources.flatMap (·.grants d)) (worker : w ∈ p.resources.flatMap (·.grants d))
    {role : String} {actions : List Action} {resources : List Pattern}
    (lent : g.statement = .lends role actions resources)
    (takes : w.statement.allows .bind (.bound "federated_credential" [role]) = true)
    {a : Action} {t : Target} (allowed : (Statement.allow actions resources).allows a t = true) :
    (p.interpret d).mayDo w.id a t := by
  rcases roleUnderstood worker takes with anything | ⟨named, sure⟩
  · exact anything a t
  · simp only [Policy.understands, Bool.and_eq_true, Bool.not_eq_true'] at sure
    obtain ⟨⟨unresolved, trust⟩, _⟩ := sure
    have taker : w.id ∈ takers (p.resources.flatMap (·.grants d)) role :=
      List.mem_map.mpr ⟨w, List.mem_filter.mpr
        ⟨worker, Bool.and_eq_true_iff.mpr ⟨elemOfMem named, trust⟩⟩, rfl⟩
    refine mayDoOf (g := ⟨w.id, .allow actions resources⟩)
      (List.mem_append_right _ (List.mem_flatMap.mpr ⟨g, policy, ?_⟩)) ?_
    · unfold Policy.joined
      rw [lent]
      cases none : (takers (p.resources.flatMap (·.grants d)) role).isEmpty
      · simp only [unresolved, Bool.false_eq_true, ↓reduceIte, none]
        exact List.mem_map.mpr ⟨w.id, taker, rfl⟩
      · rw [List.isEmpty_iff.mp none] at taker; exact absurd taker List.not_mem_nil
    · simp only [Grant.allows, decide_true, Bool.true_and, allowed, Bool.true_or]

theorem permitsMayDo {c : Comparison} (ok : permits c) (d : Decoder) {p a t}
    (h : (c.requested.interpret d).mayDo p a t) :
    (c.permitted.interpret d).mayDo p a t := by
  have transfer : ∀ g ∈ c.requested.resources.flatMap (·.grants d),
      g ∈ c.permitted.resources.flatMap (·.grants d) := by
    intro g hg
    obtain ⟨r, hr, used⟩ := List.mem_flatMap.mp hg
    obtain ⟨q, hq, cover⟩ := ((exactPolicy c).mp ok).2 r hr
    have ⟨⟨⟨⟨_, same⟩, bindings⟩, _⟩, _⟩ := (exactCoverage q r).mp cover
    refine List.mem_flatMap.mpr ⟨q, hq, ?_⟩
    obtain ⟨b, asked, grant⟩ := List.mem_flatMap.mp used
    rw [Access.grants, same]
    refine List.mem_flatMap.mpr ⟨b, ?_, grant⟩
    simp only [Access.requests, List.mem_cons, List.mem_map] at asked ⊢
    exact asked.imp_right fun ⟨field, hf, e⟩ => ⟨field, bindings field hf, e⟩
  have resolved := ((exactPolicy c).mp ok).1.1.1.1.2
  have asked : c.requested.resolved = true := ((exactPolicy c).mp ok).1.1.1.2
  have transfer : ∀ g ∈ c.requested.join (c.requested.resources.flatMap (·.grants d)),
      g ∈ c.permitted.join (c.permitted.resources.flatMap (·.grants d)) := by
    intro g hg
    rcases List.mem_append.mp hg with direct | more
    · exact List.mem_append_left _ (transfer g direct)
    · obtain ⟨g₀, h₀, made⟩ := List.mem_flatMap.mp more
      rw [joinedResolved asked resolved (gs' := c.permitted.resources.flatMap (·.grants d))] at made
      exact List.mem_append_right _ (List.mem_flatMap.mpr ⟨g₀, transfer g₀ h₀, made⟩)
  obtain ⟨g, hg, yes⟩ := List.any_eq_true.mp h
  obtain ⟨g', hg', covers⟩ := resolveCovers ok transfer hg
  refine List.any_eq_true.mpr ⟨g', hg', ?_⟩
  simp only [Policy.interpret, Bool.or_eq_true, Bool.and_eq_true, List.any_eq_true] at yes ⊢
  obtain direct | ⟨_, target, ht, physical⟩ := yes
  · exact .inl (covers _ _ _ direct)
  obtain ⟨other, ho, cover⟩ := ((exactPolicy c).mp ok).2 target ht
  rw [← ((exactCoverage _ _).mp cover).1.1.1.2] at physical
  refine .inr ⟨((exactPolicy c).mp ok).1.1.1.1.2, other, ho, ?_⟩
  cases hp : other.subject.physical t with
  | none => simp [hp] at physical
  | some x =>
    simp only [hp, Option.any_some] at physical ⊢
    exact covers _ _ _ physical

namespace Target

def d1 (id : String) : Target := .bound "d1" [id]
def kv (id : String) : Target := .bound "kv_namespace" [id]
def r2 (id : String) : Target := .bound "r2_bucket" [id]
def queue (id : String) : Target := .bound "queue" [id]
def service (worker : String) : Target := .bound "service" [worker]
def durable (worker «class» : String) : Target := .bound "durable_object_namespace" [worker, «class»]
def workflow (worker name : String) : Target := .bound "workflow" [worker, name]
def secret (id : String) : Target := .bound "secrets_store_secret" [id]
def hyperdrive (id : String) : Target := .bound "hyperdrive" [id]
def vectorize (id : String) : Target := .bound "vectorize" [id]
def search (id : String) : Target := .bound "ai_search" [id]
def calls (worker entrypoint : String) : Target := .bound "calls" [worker, entrypoint]
def ai : Target := .bound "ai" []
def browser : Target := .bound "browser" []
def images : Target := .bound "images" []
def loader : Target := .bound "worker_loader" []
def media : Target := .bound "media" []
def flags (id : String) : Target := .bound "flagship" [id]
def privateService (id : String) : Target := .bound "vpc_service" [id]
def watcher (worker : String) : Target := .bound "tail_consumer" [worker]
def certificate (id : String) : Target := .bound "mtls_certificate" [id]
def awsRole (id : String) : Target := .bound "federated_credential" [id]

end Target

/-- `t` names a resource of a kind it may have, and a class, workflow or entrypoint its
Worker discloses that it exports. -/
def Stack.declares (s : Stack) (t : Target) : Bool :=
  match t with
  | .bound kind (id :: rest) => match boundKinds.find? (·.1 == kind) with
    | some (_, kinds) => kinds.contains (s.kind id) && match rest with
      | [] => true
      | name :: _ => s.grants.any fun g => g.id == id && match g.statement with
        | .exports k n => k == kind && n == name
        | _ => false
    | none => true
  | _ => true

/-- Every principal that may bind `t`, or every principal when `t` names nothing declared. -/
def Stack.binders (s : Stack) (t : Target) : List String :=
  if s.declares t then s.holders .bind t else s.principals

private def hosted : List String := ["service", "calls", "durable_object_namespace", "workflow"]

/-- The Worker a target reaches: by its HTTP handler, an entrypoint, a class or a workflow. -/
def Target.host : Target → Option String
  | .bound kind (w :: _) => if hosted.contains kind then some w else none
  | _ => none

private def Statement.reaches (w : String) : Statement → Bool
  | .unknown .. => true
  | .allow actions resources => actions.contains .bind && resources.any fun
    | .any => true
    | .ofKind kind => hosted.contains kind
    | .exact t => decide (t.host = some w)
  | _ => false

/-- Every principal that may bind the Worker `w` in any form: its HTTP handler, an
entrypoint, or a class or workflow it hosts. Every principal when `w` is not a Worker. -/
def Stack.callers (s : Stack) (w : String) : List String :=
  if !workers.contains (s.kind w) then s.principals else
  s.principals.filter fun p => s.grants.any fun g => decide (g.id = p) && g.statement.reaches w

private def Statement.boundExactly : Statement → Option (List Target)
  | .unknown .. => none
  | .allow actions resources =>
    if actions.contains .bind then
      resources.foldr (fun p rest => match p, rest with
        | .exact t, some ts => some (t :: ts)
        | _, _ => none) (some [])
    else some []
  | .mount action _ _ => if action == .bind then none else some []
  | .rule .. | .publicUrl | .scheduled | .route _ | .publishes _ | .routesAny | .object ..
  | .exports .. | .forwards .. | .shares _ | .container .. | .lends .. | .obscure .. | .trusts _ | .identifies _ =>
    some []

private def dedup {α : Type} [BEq α] : List α → List α
  | [] => []
  | t :: ts => if (dedup ts).contains t then dedup ts else t :: dedup ts

/-- What `w` may bind, without repeats and in no order to rely on, or `none` when
that is not a finite list: a grant of `w` is unknown or reaches every target of a
kind, or the report is resolved and names may alias. -/
def Stack.bound (s : Stack) (w : String) : Option (List Target) :=
  if s.report.resolved then none else
  if !s.principals.contains w then none else
  let each := (s.grants.filter (·.id == w)).map (·.statement.boundExactly)
  if each.any Option.isNone then none else
  some (dedup (each.flatMap (·.getD [])))

/-- `w` binds exactly the targets `ts`, in any order. -/
def Stack.bindsExactly (s : Stack) (w : String) (ts : List Target) : Bool :=
  match s.bound w with
  | some us => us.all ts.contains && ts.all us.contains
  | none => false

/-- Takes each edge that leaves a queue already reached, until none is left to take. -/
private def reach : Nat → List (String × String) → List String → List String
  | 0, _, seen => seen
  | n + 1, edges, seen =>
    let taken := edges.filter (seen.contains ·.1)
    if taken.isEmpty then seen
    else reach n (edges.filter (!seen.contains ·.1)) (seen ++ taken.map (·.2))

/-- Each queue a consumer's failed messages go on to, from the queue it consumes. -/
def Stack.edges (s : Stack) : List (String × String) :=
  s.grants.filterMap fun g => match g.statement with
    | .forwards q d => some (q, d)
    | _ => none

/-- `queue`, and every queue its failed messages may go on to. -/
def Stack.forwarded (s : Stack) (queue : String) : List String :=
  reach (s.edges.length + 1) s.edges [queue]

/-- Failed messages of `queue` may reach `q`, over any number of dead-letter queues. -/
inductive Stack.Leads (s : Stack) (queue : String) : String → Prop
  | here : s.Leads queue queue
  | next {q d : String} : s.Leads queue q → (q, d) ∈ s.edges → s.Leads queue d

/-- The principals a queue may deliver to, directly or after its failed messages go on. -/
def Stack.consumers (s : Stack) (queue : String) : List String :=
  if !["Cloudflare.Queue", "AWS.SQS.Queue"].contains (s.kind queue) then s.principals else
  s.principals.filter fun w => (s.forwarded queue).any fun q =>
    s.principals.any fun p => s.mayDo p .deliver (.delivery q w)

/-- The principals that may be handed the events of the Worker `w`. Every principal when
`w` is not a Worker. -/
def Stack.watchers (s : Stack) (w : String) : List String :=
  if !workers.contains (s.kind w) then s.principals else
  s.principals.filter fun p => s.mayDo w .watchedBy (.watcher p)

/-- Every principal that a Worker's events may go to is among its watchers. -/
theorem watchersComplete {s : Stack} {p w : String} (member : p ∈ s.principals)
    (may : s.mayDo w .watchedBy (.watcher p)) : p ∈ s.watchers w := by
  unfold Stack.watchers
  split
  · exact member
  · exact List.mem_filter.mpr ⟨member, may⟩

private theorem reachKeeps {x : String} :
    ∀ {n : Nat} {edges : List (String × String)} {seen : List String}, x ∈ seen → x ∈ reach n edges seen
  | 0, _, _, h => h
  | n + 1, edges, seen, h => by
    show x ∈ (if (edges.filter (seen.contains ·.1)).isEmpty then seen
      else reach n (edges.filter (!seen.contains ·.1)) (seen ++ (edges.filter (seen.contains ·.1)).map (·.2)))
    split
    · exact h
    · exact reachKeeps (List.mem_append_left _ h)

private theorem shorter {p : String × String → Bool} :
    ∀ {l : List (String × String)}, (∃ x ∈ l, p x = true) → (l.filter (fun x => !p x)).length < l.length
  | a :: rest, ⟨x, mem, hit⟩ => by
    cases hp : p a
    · have : ∃ x ∈ rest, p x = true := by
        rcases List.mem_cons.mp mem with rfl | later
        · rw [hp] at hit; exact absurd hit Bool.false_ne_true
        · exact ⟨x, later, hit⟩
      simp only [List.filter_cons, hp, Bool.not_false, ↓reduceIte, List.length_cons]
      exact Nat.succ_lt_succ (shorter this)
    · simp only [List.filter_cons, hp, Bool.not_true, Bool.false_eq_true, ↓reduceIte, List.length_cons]
      exact Nat.lt_succ_of_le (List.length_filter_le _ _)

private theorem reachClosed {all : List (String × String)} :
    ∀ (n : Nat) (edges : List (String × String)) (seen : List String), edges.length < n →
    (∀ e ∈ all, e ∈ edges ∨ e.2 ∈ seen) →
    ∀ e ∈ all, e.1 ∈ reach n edges seen → e.2 ∈ reach n edges seen
  | 0, _, _, small, _ => absurd small (Nat.not_lt_zero _)
  | n + 1, edges, seen, small, inv => by
    intro e he
    show e.1 ∈ (if (edges.filter (seen.contains ·.1)).isEmpty then seen
        else reach n (edges.filter (!seen.contains ·.1)) (seen ++ (edges.filter (seen.contains ·.1)).map (·.2))) →
      e.2 ∈ (if (edges.filter (seen.contains ·.1)).isEmpty then seen
        else reach n (edges.filter (!seen.contains ·.1)) (seen ++ (edges.filter (seen.contains ·.1)).map (·.2)))
    cases ht : (edges.filter (seen.contains ·.1)).isEmpty
    · simp only [Bool.false_eq_true, ↓reduceIte]
      obtain ⟨x, hx⟩ : ∃ x, x ∈ edges.filter (seen.contains ·.1) := by
        cases hl : edges.filter (seen.contains ·.1) with
        | nil => rw [hl] at ht; exact absurd ht (by decide)
        | cons x _ => exact ⟨x, List.mem_cons_self⟩
      have fewer := shorter (p := fun x => seen.contains x.1)
        ⟨x, (List.mem_filter.mp hx).1, (List.mem_filter.mp hx).2⟩
      refine reachClosed n _ _ (Nat.lt_of_lt_of_le fewer (Nat.le_of_lt_succ small)) ?_ e he
      intro f hf
      rcases inv f hf with inEdges | done
      · cases hc : seen.contains f.1
        · exact .inl (List.mem_filter.mpr ⟨inEdges, by simp only [hc, Bool.not_false]⟩)
        · exact .inr (List.mem_append_right _ (List.mem_map.mpr ⟨f, List.mem_filter.mpr ⟨inEdges, hc⟩, rfl⟩))
      · exact .inr (List.mem_append_left _ done)
    · simp only [↓reduceIte]
      intro first
      rcases inv e he with inEdges | done
      · have taken : e ∈ edges.filter (seen.contains ·.1) := List.mem_filter.mpr ⟨inEdges, elemOfMem first⟩
        cases hl : edges.filter (seen.contains ·.1) with
        | nil => rw [hl] at taken; exact absurd taken List.not_mem_nil
        | cons _ _ => rw [hl] at ht; exact Bool.noConfusion ht
      · exact done

private theorem leadsForwarded {s : Stack} {queue q : String} (chain : s.Leads queue q) :
    q ∈ s.forwarded queue := by
  induction chain with
  | here => exact reachKeeps (List.mem_singleton_self _)
  | next _ edge reached =>
    exact reachClosed (all := s.edges) _ _ _ (Nat.lt_succ_self _) (fun e he => .inl he) _ edge reached

private def Stack.worker (s : Stack) (id : String) : Bool :=
  ["Cloudflare.Worker", "Cloudflare.WorkerScript"].contains (s.kind id)

/-- Runs on a schedule, or may: its additions disclose one or are unknown. -/
def Stack.schedules (s : Stack) (p : String) : Bool :=
  s.grants.any fun g => g.id == p && match g.statement with
    | .scheduled | .unknown none _ => true
    | _ => false

def Stack.scheduled (s : Stack) : List String :=
  s.principals.filter s.schedules

/-- Some subject routes the public to `p`, or one whose additions are unknown on
Cloudflare might, when `p` is a Worker. -/
def Stack.routed (s : Stack) (p : String) : Bool :=
  s.grants.any fun g => match g.statement with
    | .route w => w == p
    | .routesAny => s.worker p
    | _ => false

def Stack.exposed (s : Stack) (p : String) : Bool :=
  (s.grants.any fun g => g.id == p && g.statement.exposes) || s.routed p

/-- What a grant makes public by itself, in the order of the grants, then
every other principal some route reaches. -/
def Stack.public (s : Stack) : List String :=
  let direct := s.grants.filterMap fun g => if g.statement.exposes then some g.id else none
  direct ++ s.principals.filter fun p => !direct.contains p && s.routed p

/-- Hostnames a tunnel's routes make public, or `none` when a Cloudflare
subject's additions are unknown. -/
def Stack.published (s : Stack) : Option (List (String × String)) :=
  if s.grants.any (fun g => match g.statement with
      | .routesAny => true
      | _ => false) then none
  else some (s.grants.filterMap fun g => match g.statement with
    | .publishes host => some (g.id, host)
    | _ => none)

/-- When `published` lists what the tunnels publish, it lists every hostname a grant publishes. -/
theorem publishedComplete {s : Stack} {ps : List (String × String)} (h : s.published = some ps)
    {g : Grant} (mem : g ∈ s.grants) {host : String} (publishes : g.statement = .publishes host) :
    (g.id, host) ∈ ps := by
  unfold Stack.published at h
  split at h
  · exact absurd h (by simp)
  · rw [← Option.some.inj h]
    exact List.mem_filterMap.mpr ⟨g, mem, by rw [publishes]⟩

theorem Grant.allowsWho {g : Grant} {who : String} {a : Action} {t : Target}
    (yes : g.allows who a t = true)
    (direct : (a == .invokeFunctionUrl || a == .invokeFunction) = false) : g.id = who := by
  simp only [Grant.allows, direct, Bool.and_false, Bool.or_false, Bool.and_eq_true,
    decide_eq_true_eq] at yes
  exact yes.1

theorem interpretedGrant {p : Policy} {d : Decoder} {g : Grant} (h : g ∈ (p.interpret d).grants) :
    g.id ∈ (p.interpret d).principals := by
  obtain ⟨g, h, same⟩ := resolveId h
  obtain ⟨g, h, before⟩ := joinId h
  rw [same, before]
  obtain ⟨r, hr, used⟩ := List.mem_flatMap.mp h
  obtain ⟨b, _, made⟩ := List.mem_flatMap.mp used
  simp only [decodeGrants] at made
  have : g.id = r.subject.id := by
    split at made
    · obtain ⟨_, _, rfl⟩ := List.mem_map.mp made; rfl
    · simp at made; rw [made]
  rw [this]
  exact List.mem_map.mpr ⟨r, hr, rfl⟩

theorem mayDoPrincipal {p : Policy} {d : Decoder} {who : String} {a : Action} {t : Target}
    (direct : (a == .invokeFunctionUrl || a == .invokeFunction) = false)
    (may : (p.interpret d).mayDo who a t) : who ∈ (p.interpret d).principals := by
  obtain ⟨g, hg, yes⟩ := List.any_eq_true.mp may
  simp only [Bool.or_eq_true, Bool.and_eq_true, List.any_eq_true] at yes
  rcases yes with here | ⟨_, r, _, alias⟩
  · exact Grant.allowsWho here direct ▸ interpretedGrant hg
  · cases h : r.subject.physical t with
    | none => simp [h] at alias
    | some x =>
      simp only [h, Option.any_some] at alias
      exact Grant.allowsWho alias direct ▸ interpretedGrant hg

/-- Every principal that may bind a target is among its binders. -/
theorem bindersComplete {p : Policy} {d : Decoder} {who : String} {t : Target}
    (may : (p.interpret d).mayDo who .bind t) : who ∈ (p.interpret d).binders t := by
  unfold Stack.binders
  split
  · exact List.mem_filter.mpr ⟨mayDoPrincipal rfl may, may⟩
  · exact mayDoPrincipal rfl may

/-- Every principal of the stack that a queue may deliver to, directly or over any number
of dead-letter queues, is among its consumers. -/
theorem consumersComplete {p : Policy} {d : Decoder} {who w queue q : String}
    (chain : (p.interpret d).Leads queue q) (worker : w ∈ (p.interpret d).principals)
    (may : (p.interpret d).mayDo who .deliver (.delivery q w)) :
    w ∈ (p.interpret d).consumers queue := by
  unfold Stack.consumers
  split
  · exact worker
  · exact List.mem_filter.mpr ⟨worker, List.any_eq_true.mpr ⟨q,
      leadsForwarded chain, List.any_eq_true.mpr ⟨who, mayDoPrincipal rfl may, may⟩⟩⟩

private theorem reachesOf {st : Statement} {k w : String} {ws : List String}
    (aims : (Target.bound k ws).host = some w) (allowed : st.allows .bind (.bound k ws) = true) :
    st.reaches w = true := by
  cases st with
  | unknown => rfl
  | allow actions resources =>
    simp only [Statement.allows, Bool.and_eq_true, List.any_eq_true] at allowed
    obtain ⟨binds, pat, hp, hit⟩ := allowed
    simp only [Statement.reaches, binds, Bool.true_and, List.any_eq_true]
    refine ⟨pat, hp, ?_⟩
    cases pat with
    | any => rfl
    | ofKind kind =>
      have same : k = kind := of_decide_eq_true hit
      subst same
      cases ws with
      | nil => simp [Target.host] at aims
      | cons _ _ =>
        show hosted.contains k = true
        cases hc : hosted.contains k with
        | true => rfl
        | false =>
          change (if hosted.contains k = true then some _ else none) = some w at aims
          rw [hc] at aims
          simp only [Bool.false_eq_true, ↓reduceIte, reduceCtorEq] at aims
    | exact t =>
      have same : t = .bound k ws := of_decide_eq_true hit
      subst same
      exact decide_eq_true aims
  | rule => simp [Statement.allows] at allowed
  | mount action source key => simp [Statement.allows] at allowed
  | publicUrl | scheduled | route _ | publishes _ | routesAny | object _ _ _ | exports _ _ | forwards _ _ | shares _
  | container _ _ _ | lends _ _ _ | obscure _ _ | trusts _ | identifies _ =>
    simp [Statement.allows] at allowed

private theorem physicalBound {r : Subject} {k : String} {ws : List String} :
    r.physical (.bound k ws) = none := by
  unfold Subject.physical
  cases r.target <;> rfl

/-- Every principal that may bind a target of the Worker `w` is among its callers. -/
theorem callersComplete {s : Stack} {p w : String} {t : Target} (member : p ∈ s.principals)
    (aims : t.host = some w) (may : s.mayDo p .bind t) : p ∈ s.callers w := by
  unfold Stack.callers
  split
  · exact member
  refine List.mem_filter.mpr ⟨member, ?_⟩
  obtain ⟨g, hg, yes⟩ := List.any_eq_true.mp may
  refine List.any_eq_true.mpr ⟨g, hg, ?_⟩
  obtain ⟨k, ws, rfl⟩ : ∃ k ws, t = .bound k ws := by
    cases t <;> simp_all [Target.host]
  simp only [Bool.or_eq_true, Bool.and_eq_true, List.any_eq_true, physicalBound,
    Option.any_none, Bool.false_eq_true, and_false, exists_false, or_false] at yes
  simp only [Grant.allows, Bool.or_eq_true, Bool.and_eq_true, decide_eq_true_eq] at yes
  rcases yes with ⟨same, allowed⟩ | ⟨⟨_, url⟩, _⟩
  · exact Bool.and_eq_true_iff.mpr ⟨decide_eq_true same, reachesOf aims allowed⟩
  · cases (of_decide_eq_true url : Target.bound k ws = .resource g.id)

/-- Every principal that runs or may run on a schedule is listed. -/
theorem scheduledComplete {s : Stack} {p : String} (member : p ∈ s.principals)
    (runs : s.schedules p) : p ∈ s.scheduled :=
  List.mem_filter.mpr ⟨member, runs⟩

theorem publicComplete {s : Stack} {p : String} (member : p ∈ s.principals)
    (exposed : s.exposed p) : p ∈ s.public := by
  let direct := s.grants.filterMap fun g => if g.statement.exposes then some g.id else none
  show p ∈ direct ++ s.principals.filter fun p => !direct.contains p && s.routed p
  cases there : direct.contains p with
  | true => exact List.mem_append_left _ (List.mem_of_elem_eq_true there)
  | false =>
    change ((s.grants.any fun g => g.id == p && g.statement.exposes) || s.routed p) = true at exposed
    simp only [Bool.or_eq_true, List.any_eq_true, Bool.and_eq_true, beq_iff_eq] at exposed
    rcases exposed with ⟨g, hg, same, shown⟩ | routed
    · have found : p ∈ direct := List.mem_filterMap.mpr ⟨g, hg, by rw [shown, same]; rfl⟩
      have absent : List.elem p direct = false := there
      exact absurd (elemOfMem found) (by rw [absent]; exact Bool.false_ne_true)
    · refine List.mem_append_right _ (List.mem_filter.mpr ⟨member, ?_⟩)
      rw [there, routed]
      rfl

private theorem foldExact {resources : List Pattern} {ts : List Target}
    (h : resources.foldr (fun p rest => match p, rest with
      | .exact t, some ts => some (t :: ts)
      | _, _ => none) (some []) = some ts)
    {p : Pattern} (mem : p ∈ resources) : ∃ t, p = .exact t ∧ t ∈ ts := by
  induction resources generalizing ts with
  | nil => simp at mem
  | cons q rest ih =>
    simp only [List.foldr_cons] at h
    cases q with
    | any => split at h <;> simp_all
    | ofKind _ => split at h <;> simp_all
    | exact t =>
      cases hr : rest.foldr (fun p rest => match p, rest with
        | .exact t, some ts => some (t :: ts)
        | _, _ => none) (some []) with
      | none => simp [hr] at h
      | some us =>
        simp only [hr, Option.some.injEq] at h
        subst h
        rcases List.mem_cons.mp mem with rfl | later
        · exact ⟨t, rfl, List.mem_cons_self⟩
        · obtain ⟨u, e, hu⟩ := ih hr later
          exact ⟨u, e, List.mem_cons_of_mem _ hu⟩

private theorem boundExactlyComplete {st : Statement} {ts : List Target} {t : Target}
    (h : st.boundExactly = some ts) (allowed : st.allows .bind t = true) : t ∈ ts := by
  cases st with
  | unknown => simp [Statement.boundExactly] at h
  | allow actions resources =>
    simp only [Statement.allows, Bool.and_eq_true, List.any_eq_true] at allowed
    obtain ⟨binds, p, pmem, hit⟩ := allowed
    simp only [Statement.boundExactly, binds, ite_true] at h
    obtain ⟨u, rfl, hu⟩ := foldExact h pmem
    simp only [Pattern.matches, beq_iff_eq] at hit
    exact hit ▸ hu
  | mount action source key =>
    simp only [Statement.allows] at allowed
    split at allowed
    · simp only [Bool.and_eq_true] at allowed
      simp [Statement.boundExactly, allowed.1.1] at h
    · exact absurd allowed Bool.false_ne_true
  | rule => simp [Statement.allows] at allowed
  | publicUrl | scheduled | route _ | publishes _ | routesAny | object _ _ _ | exports _ _ | forwards _ _ | shares _
  | container _ _ _ | lends _ _ _ | obscure _ _ | trusts _ | identifies _ =>
    simp [Statement.allows] at allowed

private theorem memDedup {α : Type} [BEq α] [LawfulBEq α] {t : α} :
    ∀ {ts : List α}, t ∈ ts → t ∈ dedup ts
  | _ :: rest, .head _ => by
    simp only [dedup]
    split
    · next found => exact List.mem_of_elem_eq_true found
    · exact List.mem_cons_self
  | _ :: rest, .tail _ later => by
    simp only [dedup]
    split
    · exact memDedup later
    · exact List.mem_cons_of_mem _ (memDedup later)

private def Statement.opens (worker name : String) : Statement → Bool
  | .container w n (some _) => w == worker && n == name
  | _ => false

/-- The classes, each after its Worker, whose containers may reach the internet, or
`none` when a Cloudflare subject's additions are unknown or no application says it. -/
def Stack.online (s : Stack) : Option (List (String × String)) :=
  if s.grants.any (fun g => match g.statement with
      | .routesAny => true
      | .container worker name none => !s.grants.any fun o => o.statement.opens worker name
      | _ => false) then none
  else some (dedup (s.grants.filterMap fun g => match g.statement with
    | .container worker name (some true) => some (worker, name)
    | _ => none))

/-- When `online` lists classes, every class whose containers may reach the internet is one. -/
theorem onlineComplete {s : Stack} {ps : List (String × String)} (h : s.online = some ps)
    {g : Grant} (mem : g ∈ s.grants) {worker name : String}
    (may : g.statement = .container worker name (some true)) : (worker, name) ∈ ps := by
  unfold Stack.online at h
  split at h
  · exact absurd h (by simp)
  · rw [← Option.some.inj h]
    exact memDedup (List.mem_filterMap.mpr ⟨g, mem, by rw [may]⟩)

/-- When `online` lists classes, each class with a container has an application that says it. -/
theorem onlineSaid {s : Stack} {ps : List (String × String)} (h : s.online = some ps)
    {g : Grant} (mem : g ∈ s.grants) {worker name : String}
    (has : g.statement = .container worker name none) :
    s.grants.any (fun o => o.statement.opens worker name) = true := by
  unfold Stack.online at h
  split at h
  · exact absurd h (by simp)
  · rename_i none
    cases said : s.grants.any (fun o => o.statement.opens worker name) with
    | true => rfl
    | false =>
      refine absurd (List.any_eq_true.mpr ⟨g, mem, ?_⟩) none
      rw [has]
      simp only [said, Bool.not_false]

/-- When `bound` lists what a principal binds, it may bind nothing else. -/
theorem boundComplete {s : Stack} {w : String} {ts : List Target} (h : s.bound w = some ts)
    {t : Target} (may : s.mayDo w .bind t) : t ∈ ts := by
  change (if s.report.resolved then none else
    if !s.principals.contains w then none else
    if ((s.grants.filter (·.id == w)).map (·.statement.boundExactly)).any Option.isNone then none else
    some (dedup (((s.grants.filter (·.id == w)).map (·.statement.boundExactly)).flatMap (·.getD [])))) = some ts at h
  cases unresolved : s.report.resolved with
  | true => simp only [unresolved, ↓reduceIte, reduceCtorEq] at h
  | false =>
  cases principal : s.principals.contains w with
  | false => simp only [unresolved, principal, Bool.not_false, Bool.false_eq_true, ↓reduceIte,
      reduceCtorEq] at h
  | true =>
  cases complete : ((s.grants.filter (·.id == w)).map (·.statement.boundExactly)).any Option.isNone with
  | true => simp only [unresolved, principal, complete, Bool.not_true, Bool.false_eq_true, ↓reduceIte,
      reduceCtorEq] at h
  | false =>
  simp only [unresolved, principal, complete, Bool.not_true, Bool.false_eq_true, ↓reduceIte,
    Option.some.injEq] at h
  subst h
  apply memDedup
  obtain ⟨g, hg, yes⟩ := List.any_eq_true.mp may
  simp only [unresolved, Bool.false_and, Bool.or_false] at yes
  simp only [Grant.allows, Bool.or_eq_true, Bool.and_eq_true, decide_eq_true_eq] at yes
  rcases yes with ⟨same, allowed⟩ | other
  · have mine : g ∈ s.grants.filter (·.id == w) :=
      List.mem_filter.mpr ⟨hg, by rw [same]; exact decide_eq_true rfl⟩
    have present := List.any_eq_false.mp complete _ (List.mem_map_of_mem mine)
    cases hus : g.statement.boundExactly with
    | none => simp [hus] at present
    | some us =>
      refine List.mem_flatMap.mpr ⟨_, List.mem_map_of_mem mine, ?_⟩
      simp only [hus, Option.getD_some]
      exact boundExactlyComplete hus allowed
  · exact absurd other.2 (by decide)

private def Statement.isUnknown : Statement → Bool
  | .unknown .. => true
  | _ => false

/-- The resources given the secret `name` that a binding reaches it through: a managed
secret that holds it, a Hyperdrive configuration, which acts on its database with it as the
password, or a client certificate, which acts with it as the private key. -/
def Stack.keepers (s : Stack) (name : String) : List (String × Target) :=
  s.report.resources.filterMap fun r =>
    if !r.secrets.any (·.name == name) then none
    else if r.subject.kind == "Cloudflare.SecretsStore.ManagedSecret" then some (r.subject.id, .secret r.subject.id)
    else if r.subject.kind == "Cloudflare.Hyperdrive.Config" then some (r.subject.id, .hyperdrive r.subject.id)
    else if r.subject.kind == "Cloudflare.MtlsCertificate" then some (r.subject.id, .certificate r.subject.id)
    else none

def Stack.keeping (s : Stack) (name : String) : List Target :=
  (s.keepers name).map (·.2)

/-- The Cloudflare services a scope of a managed secret holding `name` lets read it. -/
def Stack.services (s : Stack) (name : String) : List String :=
  s.grants.filterMap fun g => match g.statement with
    | .shares service => if (s.keepers name).any (·.1 == g.id) then some service else none
    | _ => none

/-- Resources given the secret `name`, every principal that may bind what keeps it, and the
Cloudflare services its scopes name, without repeats. `none` when no resource is given it or
what keeps it is not understood. What a principal does with the value is not followed. -/
def Stack.readersOfSecret (s : Stack) (name : String) : Option (List String) :=
  let direct := s.report.resources.filterMap fun r =>
    if r.secrets.any (·.name == name) then some r.subject.id else none
  if direct.isEmpty || s.grants.any (fun g => (s.keepers name).any (·.1 == g.id) && g.statement.isUnknown)
  then none
  else some (dedup (direct ++ s.principals.filter (fun p => (s.keeping name).any (s.mayDo p .bind ·)) ++
    s.services name))

/-- When `readersOfSecret` lists who reads the secret `name`, it lists every resource given
it, every principal that may bind what keeps it, and every service a scope names. -/
theorem readersComplete {s : Stack} {name : String} {rs : List String}
    (h : s.readersOfSecret name = some rs) :
    (∀ r ∈ s.report.resources, r.secrets.any (·.name == name) → r.subject.id ∈ rs) ∧
    (∀ p ∈ s.principals, ∀ t ∈ s.keeping name, s.mayDo p .bind t → p ∈ rs) ∧
    (∀ g ∈ s.grants, ∀ service, g.statement = .shares service → (s.keepers name).any (·.1 == g.id) →
      service ∈ rs) := by
  unfold Stack.readersOfSecret at h
  dsimp only at h
  split at h
  · exact absurd h (by simp)
  · rw [← Option.some.inj h]
    refine ⟨fun r hr given => ?_, fun p hp t ht may => ?_, fun g hg service shares kept => ?_⟩
    · refine memDedup (List.mem_append_left _ (List.mem_append_left _ ?_))
      exact List.mem_filterMap.mpr ⟨r, hr, by rw [given]; rfl⟩
    · refine memDedup (List.mem_append_left _ (List.mem_append_right _ ?_))
      exact List.mem_filter.mpr ⟨hp, List.any_eq_true.mpr ⟨t, ht, may⟩⟩
    · refine memDedup (List.mem_append_right _ ?_)
      exact List.mem_filterMap.mpr ⟨g, hg, by rw [shares]; simp only [kept, ↓reduceIte]⟩

/-- When `bindsExactly` holds, the principal may bind nothing else. -/
theorem bindsExactlyComplete {s : Stack} {w : String} {ts : List Target}
    (h : s.bindsExactly w ts) {t : Target} (may : s.mayDo w .bind t) : t ∈ ts := by
  cases listed : s.bound w with
  | none => simp only [Stack.bindsExactly, listed] at h; exact absurd h Bool.false_ne_true
  | some us =>
    simp only [Stack.bindsExactly, listed, Bool.and_eq_true, List.all_eq_true] at h
    exact List.mem_of_elem_eq_true (h.1 t (boundComplete listed may))

end Spelter
