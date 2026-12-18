import Grants

set_option warningAsError true

namespace Spelter

open Lean (Json)

private abbrev Read := Except String

private def requireShape (ok : Bool) (what : String) : Read Unit :=
  unless ok do throw what

private def fields (j : Json) (allowed : List String) : Read Unit := do
  for (name, _) in (← j.getObj?).toList do
    requireShape (allowed.contains name) s!"unsupported field {repr name}"

private def optional (j : Json) (key : String) : Option Json :=
  (j.getObjVal? key).toOption

private def strings (j : Json) (key : String) : Read (List String) :=
  j.getObjValAs? (List String) key

private def string (j : Json) (key : String) : Read String :=
  j.getObjValAs? String key

namespace AWS

-- Service Authorization Reference. Keep this table in step with the capabilities.
def actions : List (String × Action) := [
  -- https://docs.aws.amazon.com/service-authorization/latest/reference/list_s3.html
  ("s3:GetObject", .getObject), ("s3:GetObjectVersion", .getObjectVersion),
  ("s3:PutObject", .putObject), ("s3:DeleteObject", .deleteObject), ("s3:ListBucket", .listBucket),
  -- https://docs.aws.amazon.com/service-authorization/latest/reference/list_sqs.html
  ("sqs:SendMessage", .sendMessage), ("sqs:ReceiveMessage", .receiveMessage),
  ("sqs:DeleteMessage", .deleteMessage), ("sqs:GetQueueAttributes", .getQueueAttributes),
  -- https://docs.aws.amazon.com/service-authorization/latest/reference/list_lambda.html
  ("lambda:InvokeFunction", .invokeFunction), ("lambda:InvokeFunctionUrl", .invokeFunctionUrl),
  -- https://docs.aws.amazon.com/service-authorization/latest/reference/list_ssm.html
  ("ssm:GetParameter", .getParameter),
  -- https://docs.aws.amazon.com/service-authorization/latest/reference/list_logs.html
  ("logs:CreateLogGroup", .createLogGroup), ("logs:CreateLogStream", .createLogStream),
  ("logs:PutLogEvents", .putLogEvents)]

private def suffixes : List Char → List (List Char)
  | [] => [[]]
  | x :: xs => (x :: xs) :: suffixes xs

-- All possible remaining suffixes, longest first. A star can consume any
-- prefix of the longest remainder. No exponential search for repeated stars.
def matchesAction (pattern action : String) : Bool :=
  let step := fun (pending : List (List Char)) c =>
    if c == '*' then (pending.head?.map suffixes).getD []
    else pending.filterMap fun
      | x :: xs => if x == c then some xs else none
      | [] => none
  (pattern.toLower.toList.foldl step [action.toLower.toList]).contains []

private def expand (pattern : String) : Read (List Action) := do
  let selected := actions.filter (matchesAction pattern ·.1)
  requireShape (!selected.isEmpty) s!"unsupported action {repr pattern}"
  return selected.map Prod.snd

private def arnRef (j : Json) : Read String := do
  fields j ["$ref"]
  let [id, "arn"] ← strings j "$ref" | throw s!"unsupported ARN reference {j.compress}"
  requireShape (!id.isEmpty) "empty ARN reference"
  return id

-- Only the concrete ARN forms emitted by the providers. Discarding the
-- account and region can add matches but cannot exclude one.
private def literal (arn : String) : Read Target := do
  let invalid := s!"unsupported ARN {repr arn}"
  let (kind, name, objects) ← match arn.splitOn ":" with
    | ["arn", _, "s3", "", "", path] =>
      if path.endsWith "/*" then pure ("AWS.S3.Bucket", (path.dropEnd 2).toString, true)
      else pure ("AWS.S3.Bucket", path, false)
    | ["arn", _, "sqs", _, _, name] => pure ("AWS.SQS.Queue", name, false)
    | ["arn", _, "lambda", _, _, "function", name] => pure ("AWS.Lambda.Function", name, false)
    -- A version or an alias, such as the `live` alias callers use, is part
    -- of the function: dropping the qualifier can only add matches.
    | ["arn", _, "lambda", _, _, "function", name, _] => pure ("AWS.Lambda.Function", name, false)
    | _ => throw invalid
  requireShape (!name.isEmpty && name.toList.all fun c => c.isAlphanum || ['-', '_', '.'].contains c) invalid
  return .physical kind name objects

-- Object access means access to *some* key. Collapse even a restricted
-- prefix to the object's bucket, never to the bucket ARN itself.
def resource (resolved : Bool) (j : Json) : Read Pattern := do
  if j == .str "*" then return .any
  if let .str arn := j then
    if resolved then return .exact (← literal arn)
  if (optional j "$ref").isSome then return .exact (.resource (← arnRef j))
  if let some concat := optional j "$concat" then
    fields j ["$concat"]
    let head :: rest := (← concat.getArr?).toList | throw "empty ARN concatenation"
    let id ← arnRef head
    let tail := String.join (← rest.mapM Json.getStr?)
    if tail == "" then return .exact (.resource id)
    if tail.startsWith "/" && tail != "/" && !tail.contains '?' && !tail.contains '$' then
      return .exact (.objects id)
  throw s!"unsupported resource {j.compress}"

def statement (resolved : Bool) (j : Json) : Read Statement := do
  fields j ["effect", "actions", "resources"]
  requireShape ((← string j "effect") == "Allow") "only Allow is supported"
  let allowed := (← (← strings j "actions").mapM expand).flatten
  let targets ← (← j.getObjValAs? (List Json) "resources").mapM (resource resolved)
  requireShape (!allowed.isEmpty && !targets.isEmpty) "empty IAM statement"
  return .allow allowed targets

/-- What one field of a Lambda function asks for: an IAM statement, or an
    environment variable, which is public text and lets it do nothing. -/
def binding (resolved : Bool) (j : Json) : Read (List Statement) := do
  if (optional j "variable").isSome then
    fields j ["variable", "value"]
    discard <| string j "variable"
    discard <| string j "value"
    return []
  return [← statement resolved j]

private def endpoint (s : Subject) (kind : String) (j : Json) : Read String := do
  if s.target.isSome then
    let arn ← j.getStr?
    let .physical ty _ false ← literal arn | throw "invalid event source"
    requireShape (ty == kind) "wrong event source kind"
    return arn
  arnRef j

private def parameterArn (s : Subject) : Read String := do
  let some name := s.target
    | return "arn:{partition}:ssm:{region}:{account}:parameter/spelter/{function}/secrets"
  let partition :: account :: region :: _ := (s.destination.getD "").splitOn ":"
    | throw "missing parameter destination"
  return s!"arn:{partition}:ssm:{region}:{account}:parameter/spelter/{name}/secrets"

-- The function's own log group, which the provider creates.
private def logGroupArn (s : Subject) : Read String := do
  let some name := s.target
    | return "arn:{partition}:logs:{region}:{account}:log-group:/aws/lambda/{function}:*"
  let partition :: account :: region :: _ := (s.destination.getD "").splitOn ":"
    | throw "missing log group destination"
  return s!"arn:{partition}:logs:{region}:{account}:log-group:/aws/lambda/{name}:*"

def additional (s : Subject) (j : Json) : Read (List Statement) := do
  if s.kind == "AWS.Lambda.EventSourceMapping" then
    fields j ["source", "function"]
    let queue ← endpoint s "AWS.SQS.Queue" (← j.getObjVal? "source")
    let fn ← endpoint s "AWS.Lambda.Function" (← j.getObjVal? "function")
    return [.allow [.deliver] [.exact (.delivery queue fn)]]
  requireShape (s.kind == "AWS.Lambda.Function") "unsupported AWS resource"
  fields j ["logs", "parameter", "publicUrl"]
  let logs ← j.getObjVal? "logs"
  fields logs ["effect", "actions", "resources"]
  requireShape ((← string logs "effect") == "Allow" &&
    (← strings logs "actions") == ["logs:CreateLogStream", "logs:PutLogEvents"] &&
    (← strings logs "resources") == [← logGroupArn s])
    s!"unsupported logging grant {logs.compress}"
  let mut result := [Statement.allow [.createLogStream, .putLogEvents] [.exact (.logGroup s.id)]]
  if let some p := optional j "parameter" then
    fields p ["effect", "actions", "resources"]
    requireShape ((← string p "effect") == "Allow" && (← strings p "actions") == ["ssm:GetParameter"] &&
      (← strings p "resources") == [← parameterArn s])
      s!"unsupported parameter grant {p.compress}"
    result := .allow [.getParameter] [.exact (.parameter s.id)] :: result
  if let some u := optional j "publicUrl" then
    fields u ["principal", "actions", "viaFunctionUrl"]
    requireShape ((← string u "principal") == "*" && (← u.getObjValAs? Bool "viaFunctionUrl") &&
      (← strings u "actions") == ["lambda:InvokeFunctionUrl", "lambda:InvokeFunction"])
      s!"unsupported public URL grant {u.compress}"
    result := .publicUrl :: result
  return result

end AWS

namespace Kubernetes

private def array (j : Json) (key : String) : Read (List Json) := do
  if let some v := optional j key then return (← v.getArr?).toList
  return []

def binding (j : Json) : Read (List Statement) := do
  let kind ← string j "kind"
  let name ← string j "name"
  match kind with
  | "service" =>
    fields j ["kind", "name", "port"]
    let _ ← j.getObjValAs? Nat "port"
    return [] -- service discovery grants no API or key access
  | "config_map" =>
    fields j ["kind", "name"]
    return [.mount .mountConfig name none]
  | "secret_key" | "config_key" =>
    fields j ["kind", "name", "key", "variable", "generated"]
    let action := if kind == "secret_key" then Action.mountSecret else .mountConfig
    return [.mount action name (some (← string j "key"))]
  | _ => throw s!"unsupported Kubernetes binding {repr kind}"

private def rule (j : Json) : Read Statement := do
  fields j ["verbs", "apiGroups", "resources", "resourceNames"]
  let names ← (← array j "resourceNames").mapM Json.getStr?
  let resources ← strings j "resources"
  requireShape (resources.all fun r => r == "*" || !r.contains '*') "unsupported RBAC resource wildcard"
  return .rule (← strings j "verbs") (← strings j "apiGroups") resources names

private def env (j : Json) (single : Bool) : Read Statement := do
  let src ← if single then j.getObjVal? "valueFrom" else pure j
  let secret := if single then "secretKeyRef" else "secretRef"
  let config := if single then "configMapKeyRef" else "configMapRef"
  fields src [secret, config, "prefix"]
  let action := if (optional src secret).isSome then Action.mountSecret else .mountConfig
  requireShape ((optional src secret).isSome != (optional src config).isSome) "unsupported env source"
  let value ← src.getObjVal? (if action == .mountSecret then secret else config)
  let key ← if single then some <$> string value "key" else pure none
  return .mount action (← string value "name") key

private def volume (j : Json) : Read (List Statement) := do
  fields j ["name", "secret", "configMap"]
  let secret := (optional j "secret").isSome
  requireShape (secret != (optional j "configMap").isSome) "unsupported volume"
  let src ← j.getObjVal? (if secret then "secret" else "configMap")
  let name ← string src (if secret then "secretName" else "name")
  let action := if secret then Action.mountSecret else .mountConfig
  let items ← array src "items"
  if items.isEmpty then return [.mount action name none]
  items.mapM fun item => do return .mount action name (some (← string item "key"))

-- The logical resource carrying a rule is the role itself. Object names and
-- namespaces needed to join RoleBindings to roles are absent on declarations.
def additional (j : Json) : Read (List Statement) := do
  if (optional j "rules").isSome then
    fields j ["rules", "objectMetadata"]
    return ← (← array j "rules").mapM rule
  if let some spec := optional j "spec" then
    fields j ["spec", "objectMetadata"]
    fields spec ["ports", "selector", "type", "clusterIP"]
    return [] -- service
  fields j ["containers", "initContainers", "ephemeralContainers", "volumes", "serviceAccountName",
            "automountServiceAccountToken", "securityContext", "metadata", "objectMetadata"]
  -- Count even an unmounted volume, conservatively.
  let mut result := (← (← array j "volumes").mapM volume).flatten
  for field in ["containers", "initContainers", "ephemeralContainers"] do
    for c in ← array j field do
      fields c ["name", "env", "envFrom", "volumeMounts", "ports", "securityContext", "resources"]
      for v in ← array c "env" do
        result := (← env v true) :: result
      for v in ← array c "envFrom" do
        result := (← env v false) :: result
  return result

end Kubernetes

namespace Cloudflare

private def binding (name kind : String) (values : List String) : Statement :=
  .allow [.bind] [.exact (.worker name kind values)]

private def remote (name : String) (j : Json) : Read Statement := do
  let kind ← string j "type"
  let keys ← match kind with
    | "ai" => pure []
    | "ai_search" => pure ["instance_name"]
    | "vectorize" => pure ["index_name"]
    | "d1" => pure ["id"]
    | "kv_namespace" => pure ["namespace_id"]
    | "r2_bucket" => pure ["bucket_name"]
    | "queue" => pure ["queue_name"]
    | "service" => pure ["service"]
    | "secrets_store_secret" => pure ["store_id", "secret_name"]
    | _ => throw s!"unsupported Worker binding {repr kind}"
  fields j ("type" :: keys)
  return binding name kind (← keys.mapM (string j))

def additional (kind : String) (j : Json) : Read (List Statement) := do
  let mut result := []
  if kind == "Cloudflare.WorkerScript" then
    fields j ["resources", "logs", "workers_dev_subdomain"]
    if let some value := optional j "logs" then
      if value != .null then discard value.getBool?
    if let some value := optional j "workers_dev_subdomain" then
      if value != .null then discard value.getStr?
    if let some resources := optional j "resources" then
      for (name, value) in (← resources.getObj?).toList do
        result := (← remote name value) :: result
  else
    fields j ["kv", "databases", "buckets", "producers", "queues", "services"]
    for (field, ty) in [("kv", "kv_namespace"), ("databases", "d1"), ("buckets", "r2_bucket"),
                        ("producers", "queue"), ("queues", "queue")] do
      if (optional j field).isSome then
        for name in ← strings j field do
          result := binding name ty [name] :: result
          if field == "queues" then result := binding name "consumer" [name] :: result
    if let some services := optional j "services" then
      for (name, target) in (← services.getObj?).toList do
        result := binding name "service" [← target.getStr?] :: result
  return result

end Cloudflare

def decode : Decoder := fun s b => do
  if let some b := b then
    let js := (← (← Json.parse b.statement).getArr?).toList
    match s.kind with
    | "AWS.Lambda.Function" => return (← js.mapM (AWS.binding s.target.isSome)).flatten
    | "Kubernetes.Object" => return (← js.mapM Kubernetes.binding).flatten
    | _ => throw s!"unsupported binding host {repr s.kind}"
  else
    let some text := s.additional | throw "provider did not disclose access"
    let j ← Json.parse text
    if (← j.getObj?).isEmpty then return []
    match s.kind with
    | "AWS.Lambda.Function" | "AWS.Lambda.EventSourceMapping" => AWS.additional s j
    | "Kubernetes.Object" => Kubernetes.additional j
    | "Kubernetes.RandomSecret" =>
      fields j ["generateKeys"]
      let _ ← strings j "generateKeys"
      return []
    | "Cloudflare.WorkerScript" | "Cloudflare.Worker" => Cloudflare.additional s.kind j
    | _ => throw s!"unsupported provider additions for {repr s.kind}"

/-- Only this string literal crosses from the report to Lean. No part of a
    provider statement is parsed as Lean syntax or resolved as an import. -/
elab "permissions% " input:str : term => do
  let .ok policy := Json.parse input.getString >>= Lean.fromJson? (α := Policy)
    | throwError "invalid permission report"
  let stack := policy.interpret decode
  for g in stack.grants do
    if let .unknown field why := g.statement then
      let source := field.map (fun f => s!"binding {repr f}") |>.getD "additional"
      Lean.logInfo m!"{repr g.id} {source} may do anything ({why})"
  return Lean.toExpr stack

end Spelter
