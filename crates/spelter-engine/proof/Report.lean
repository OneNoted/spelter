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

-- The service determines the resource part of an ARN.
-- https://docs.aws.amazon.com/IAM/latest/UserGuide/reference-arns.html#arns-syntax
private def literal (destination : Option String) (arn : String) : Read Target := do
  let invalid := s!"unsupported ARN {repr arn}"
  -- A log group's ARN for IAM ends in `:*`, and its name may hold `/` and `#`. Only a
  -- group in the function's own partition, account and region can be its group.
  -- https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_LogGroup.html
  -- https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_CreateLogGroup.html
  if let ["arn", partition, "logs", region, account, "log-group", name, "*"] := arn.splitOn ":" then
    requireShape (!name.isEmpty && name.toList.all fun c =>
      c.isAlphanum || ['-', '_', '.', '/', '#'].contains c) invalid
    let some destination := destination | throw s!"log group without the function's destination {repr arn}"
    let ours := match destination.splitOn ":" with
      | p :: a :: r :: _ => p == partition && a == account && r == region
      | _ => false
    requireShape ours s!"log group outside the function's account and region {repr arn}"
    return .physical "AWS.Logs.LogGroup" (destination ++ ":" ++ name) false
  let (kind, name, objects) ← match arn.splitOn ":" with
    | ["arn", _, "s3", "", "", path] =>
      if path.endsWith "/*" then pure ("AWS.S3.Bucket", (path.dropEnd 2).toString, true)
      else pure ("AWS.S3.Bucket", path, false)
    | ["arn", _, "sqs", _, _, name] => pure ("AWS.SQS.Queue", name, false)
    | ["arn", _, "lambda", _, _, "function", name] => pure ("AWS.Lambda.Function", name, false)
    -- A qualifier selects a version or alias of the same function.
    -- https://docs.aws.amazon.com/lambda/latest/dg/lambda-api-permissions-ref.html#function-resources
    | ["arn", _, "lambda", _, _, "function", name, _] => pure ("AWS.Lambda.Function", name, false)
    | _ => throw invalid
  requireShape (!name.isEmpty && name.toList.all fun c => c.isAlphanum || ['-', '_', '.'].contains c) invalid
  return .physical kind name objects

-- S3 object actions target object ARNs, even when a prefix restricts the keys.
-- https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-with-s3-policy-actions.html#using-with-s3-policy-actions-related-to-objects
def resource (s : Subject) (j : Json) : Read Pattern := do
  if j == .str "*" then return .any
  if let .str arn := j then
    if s.target.isSome then return .exact (← literal s.destination arn)
  if (optional j "$ref").isSome then return .exact (.resource (← arnRef j))
  if let some concat := optional j "$concat" then
    fields j ["$concat"]
    let head :: rest := (← concat.getArr?).toList | throw "empty ARN concatenation"
    let id ← arnRef head
    let tail := String.join (← rest.mapM Json.getStr?)
    if tail == "" then return .exact (.resource id)
    if tail == ":*" then return .exact (.logGroup id)
    if tail.startsWith "/" && tail != "/" && !tail.contains '?' && !tail.contains '$' then
      return .exact (.objects id)
  throw s!"unsupported resource {j.compress}"

-- CreateLogStream and PutLogEvents act on a group's streams, and a `*` that ends an ARN
-- segment reaches past its colon, so `log-group:NAME/*` reaches every group whose name
-- starts with `NAME/`. A log action therefore counts only on a group's own streams,
-- `log-group:NAME:*`, and only log actions count there.
-- https://docs.aws.amazon.com/service-authorization/latest/reference/list_amazoncloudwatchlogs.html
-- https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_policies_elements_resource.html#reference_policies_elements_resource_wildcards
def statement (s : Subject) (j : Json) : Read Statement := do
  fields j ["effect", "actions", "resources"]
  requireShape ((← string j "effect") == "Allow") "only Allow is supported"
  let allowed := (← (← strings j "actions").mapM expand).flatten
  let targets ← (← j.getObjValAs? (List Json) "resources").mapM (resource s)
  requireShape (!allowed.isEmpty && !targets.isEmpty) "empty IAM statement"
  let logs := [Action.createLogGroup, .createLogStream, .putLogEvents]
  let group : Pattern → Bool
    | .exact (.logGroup _) | .exact (.physical "AWS.Logs.LogGroup" _ _) => true
    | _ => false
  requireShape (!(allowed.any logs.contains || targets.any group) ||
      (allowed.all logs.contains && targets.all group))
    "log actions count only on a log group's own streams"
  return .allow allowed targets

def binding (s : Subject) (j : Json) : Read (List Statement) := do
  if (optional j "variable").isSome then
    fields j ["variable", "value"]
    discard <| string j "variable"
    discard <| string j "value"
    return []
  return [← statement s j]

private def endpoint (s : Subject) (kind : String) (j : Json) : Read String := do
  if s.target.isSome then
    let arn ← j.getStr?
    let .physical ty _ false ← literal none arn | throw "invalid event source"
    requireShape (ty == kind) "wrong event source kind"
    return arn
  arnRef j

private def parameterArn (s : Subject) : Read String := do
  let some name := s.target
    | return "arn:{partition}:ssm:{region}:{account}:parameter/spelter/{function}/secrets"
  let partition :: account :: region :: _ := (s.destination.getD "").splitOn ":"
    | throw "missing parameter destination"
  return s!"arn:{partition}:ssm:{region}:{account}:parameter/spelter/{name}/secrets"

def additional (s : Subject) (j : Json) : Read (List Statement) := do
  if s.kind == "AWS.Lambda.EventSourceMapping" then
    fields j ["source", "function"]
    let queue ← endpoint s "AWS.SQS.Queue" (← j.getObjVal? "source")
    let fn ← endpoint s "AWS.Lambda.Function" (← j.getObjVal? "function")
    return [.allow [.deliver] [.exact (.delivery queue fn)]]
  requireShape (s.kind == "AWS.Lambda.Function") "unsupported AWS resource"
  fields j ["parameter", "publicUrl"]
  let mut result := []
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
  let keys := match kind with
    | "ai" => some []
    | "ai_search" => some ["instance_name"]
    | "vectorize" => some ["index_name"]
    | "d1" => some ["id"]
    | "kv_namespace" => some ["namespace_id"]
    | "r2_bucket" => some ["bucket_name"]
    | "queue" => some ["queue_name"]
    | "service" => some ["service"]
    | "secrets_store_secret" => some ["store_id", "secret_name"]
    | _ => none
  if let some keys := keys then
    fields j ("type" :: keys)
    return binding name kind (← keys.mapM (string j))
  let named := (← j.getObj?).toList.filter (·.1 != "type")
  return binding name kind (← named.mapM fun (key, value) => do return [key, ← value.getStr?]).flatten

def additional (kind : String) (j : Json) : Read (List Statement) := do
  let mut result := []
  if kind == "Cloudflare.WorkerScript" then
    fields j ["resources", "logs", "workers_dev_subdomain"]
    if let some value := optional j "logs" then
      if value != .null then discard value.getBool?
    if let some value := optional j "workers_dev_subdomain" then
      if value != .null then
        discard value.getStr?
        result := .publicUrl :: result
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
    | "AWS.Lambda.Function" => return (← js.mapM (AWS.binding s)).flatten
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
