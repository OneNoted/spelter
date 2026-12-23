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
  -- https://docs.aws.amazon.com/service-authorization/latest/reference/list_amazonbedrock.html
  ("bedrock:InvokeModel", .converse), ("bedrock:InvokeModelWithResponseStream", .converse),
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

private def reference (j : Json) (attr : String) : Read String := do
  fields j ["$ref"]
  let [id, named] ← strings j "$ref" | throw s!"unsupported ARN reference {j.compress}"
  requireShape (named == attr) s!"unsupported ARN reference {j.compress}"
  requireShape (!id.isEmpty) "empty ARN reference"
  return id

private def arnRef (j : Json) : Read String := reference j "arn"

private def model : String := "AWS.Bedrock.Model"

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
    -- A model's name may hold a `:`, and a profile's is the model's after a prefix.
    -- https://docs.aws.amazon.com/service-authorization/latest/reference/list_amazonbedrock.html
    | "arn" :: _ :: "bedrock" :: _ :: _ :: path => match (":".intercalate path).splitOn "/" with
      | ["foundation-model", name] => pure (model, name, false)
      | ["inference-profile", name] => pure (model, ".".intercalate ((name.splitOn ".").drop 1), false)
      | _ => throw invalid
    | _ => throw invalid
  let allowed := ['-', '_', '.'] ++ if kind == model then [':'] else []
  requireShape (!name.isEmpty && name.toList.all fun c => c.isAlphanum || allowed.contains c) invalid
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
  let targets ← match ← j.getObjVal? "resources" with
    | .arr listed => listed.toList.mapM (resource s)
    | every => pure [.exact (.resource (← reference every "arns"))]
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

private def named (j : Json) (key name : String) : Read String := do
  let value ← j.getObjVal? key
  fields value ["$ref"]
  match ← strings value "$ref" with
  | [id, attr] =>
    requireShape (!id.isEmpty && attr == name) s!"unsupported {key} {value.compress}"
    return id
  | _ => throw s!"unsupported {key} {value.compress}"

private def lent (s : Subject) (role : String) (j : Json) : Read Statement := do
  match ← statement s j with
  | .allow actions resources => return .lends role actions resources
  | _ => throw s!"unsupported statement {j.compress}"

def worker (s : Subject) (j : Json) : Read (List Statement) := do
  if s.kind == "AWS.Worker.Role" then
    fields j ["issuer", "subject"]
    discard <| named j "issuer" "arn"
    return [.trusts (← named j "subject" "subject")]
  fields j ["role", "statements"]
  let role ← named j "role" "name"
  let read : Read (List Statement) := do
    let statements ← j.getObjValAs? (List Json) "statements"
    requireShape (!statements.isEmpty) "empty policy"
    statements.mapM (lent s role)
  match read with
  | .ok statements => return statements
  | .error why => return [.obscure role why]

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

/-- For each binding type of a Worker that names a resource, the field that names
it and the attribute a reference in that field must name. -/
def named : List (String × String × String) := [
  ("d1", "database_id", "id"), ("kv_namespace", "namespace_id", "id"),
  ("r2_bucket", "bucket_name", "name"), ("queue", "queue_name", "name"),
  ("service", "service", "name"), ("hyperdrive", "id", "id"),
  ("vectorize", "index_name", "name"), ("ai_search", "instance_name", "name"),
  ("vpc_service", "service_id", "service_id"), ("flagship", "app_id", "id")]

private def reference (j : Json) : Option (String × String) := do
  let r ← (j.getObjVal? "$ref").toOption
  let [id, attr] ← (Lean.fromJson? (α := List String) r).toOption | none
  guard (!id.isEmpty && (j.getObj?.toOption.map (·.size)) == some 1)
  return (id, attr)

-- A literal is not known to name a declared resource, so it might name any of its kind.
private def anyOf (kind : String) : Statement :=
  .allow [.bind] [.ofKind kind]

private def exact (kind : String) (ids : List String) : Statement :=
  .allow [.bind] [.exact (.bound kind ids)]

/-- Bindings that name no resource. -/
private def sourceless : List String := ["ai", "browser", "images", "worker_loader", "media"]

private def remote (name : String) (j : Json) : Read (List Statement) := do
  let kind ← string j "type"
  let keys := if sourceless.contains kind then some [] else match kind with
    | "ai_search" => some ["instance_name"]
    | "vectorize" => some ["index_name"]
    | "d1" => some [if (j.getObjVal? "database_id").toOption.isSome then "database_id" else "id"]
    | "kv_namespace" => some ["namespace_id"]
    | "r2_bucket" => some ["bucket_name"]
    | "queue" => some ["queue_name"]
    | "service" => some ("service" :: if (optional j "entrypoint").isSome then ["entrypoint"] else [])
    | "secrets_store_secret" => some ["store_id", "secret_name"]
    | "mtls_certificate" => some ["certificate_id"]
    | "vpc_service" => some ["service_id"]
    | "flagship" => some ["app_id"]
    | _ => none
  -- A typed Worker's binding names its resource by `.bound`, and this literal might be any of them.
  let typed := if sourceless.contains kind then [exact kind []]
    else if ["plain_text", "secret_text"].contains kind then []
    else if kind == "service" && ((optional j "entrypoint").map (· != Json.str "default")).getD false then
      [anyOf "calls"]
    else [anyOf kind]
  if let some keys := keys then
    fields j ("type" :: keys)
    return binding name kind (← keys.mapM (string j)) :: typed
  if kind == "ratelimit" then
    fields j ["type", "namespace_id", "simple"]
    let simple ← j.getObjVal? "simple"
    fields simple ["limit", "period"]
    discard <| simple.getObjValAs? Nat "limit"
    discard <| simple.getObjValAs? Nat "period"
    return binding name kind [← string j "namespace_id"] :: typed
  let named := (← j.getObj?).toList.filter (·.1 != "type")
  return binding name kind (← named.mapM fun (key, value) => do return [key, ← value.getStr?]).flatten :: typed

/-- A binding of a typed Worker `self`. -/
private def bound (self : String) (j : Json) : Read (List Statement) := do
  if (optional j "after").isSome then
    fields j ["after"]
    return []
  let kind ← string j "type"
  if !["queue_consumer", "tail_consumer"].contains kind then discard <| string j "name"
  if kind == "service" && (optional j "entrypoint").isSome then
    fields j ["type", "name", "service", "entrypoint"]
    let entrypoint ← string j "entrypoint"
    let handler := entrypoint == "default"
    let value ← j.getObjVal? "service"
    if let some (id, named) := reference value then
      requireShape (named == "name") s!"a call names {repr named}, not \"name\""
      return [if handler then exact "service" [id] else exact "calls" [id, entrypoint]]
    discard value.getStr?
    return [if handler then anyOf "service" else anyOf "calls"]
  if kind == "mtls_certificate" then
    fields j ["type", "name", "certificate_id", "certificate_name"]
    let id ← j.getObjVal? "certificate_id"
    let name := optional j "certificate_name"
    for value in id :: name.toList do
      if (reference value).isNone then discard value.getStr?
    let some (certificate, "id") := reference id | return [anyOf kind]
    return [match name.map reference with
      | none => exact kind [certificate]
      | some (some (other, "name")) => if other == certificate then exact kind [certificate] else anyOf kind
      | some _ => anyOf kind]
  if let some (_, field, attr) := named.find? (·.1 == kind) then
    fields j ["type", "name", field]
    let value ← j.getObjVal? field
    if let some (id, named) := reference value then
      requireShape (named == attr) s!"a {kind} binding names {repr named}, not {repr attr}"
      return [exact kind [id]]
    discard value.getStr?
    return [anyOf kind]
  if sourceless.contains kind then
    fields j ["type", "name"]
    return [exact kind []]
  match kind with
  | "durable_object_namespace" | "workflow" =>
    let own := if kind == "workflow" then ["workflow_name", "class_name"] else ["class_name"]
    fields j (["type", "name", "script_name"] ++ own)
    let named ← string j (if kind == "workflow" then "workflow_name" else "class_name")
    if kind == "workflow" then discard <| string j "class_name"
    let host ← match optional j "script_name" with
      | none => pure (some self)
      | some value => match reference value with
        | some (id, "name") => pure (some id)
        | some (_, other) => throw s!"a {kind} binding's script names {repr other}"
        | none => do discard value.getStr?; pure none
    return [match host with
      | some host => exact kind [host, named]
      | none => anyOf kind]
  | "secrets_store_secret" =>
    fields j ["type", "name", "store_id", "secret_name"]
    match reference (← j.getObjVal? "store_id"), reference (← j.getObjVal? "secret_name") with
    | some (store, "store_id"), some (secret, "name") =>
      if store == secret then return [exact kind [secret]]
      return [anyOf kind]
    | _, _ =>
      for field in ["store_id", "secret_name"] do
        let value ← j.getObjVal? field
        if (reference value).isNone then discard value.getStr?
      return [anyOf kind]
  | "federated_credential" =>
    fields j ["type", "name", "provider", "role_arn", "region"]
    requireShape ((← string j "provider") == "aws") "unsupported federated provider"
    match reference (← j.getObjVal? "role_arn") with
    | some (role, "arn") => return [exact kind [role]]
    | _ => throw "names a role outside the program"
  | "version_metadata" | "assets" =>
    fields j ["type", "name"]
    return [exact kind []]
  | "analytics_engine" =>
    fields j ["type", "name", "dataset"]
    return [exact kind [← string j "dataset"]]
  | "ratelimit" =>
    fields j ["type", "name", "namespace_id", "simple"]
    let simple ← j.getObjVal? "simple"
    fields simple ["limit", "period"]
    discard <| simple.getObjValAs? Nat "limit"
    discard <| simple.getObjValAs? Nat "period"
    return [exact kind [← string j "namespace_id"]]
  | "plain_text" =>
    fields j ["type", "name", "text"]
    let text ← j.getObjVal? "text"
    if (reference text).isNone then discard text.getStr?
    return []
  | "secret_text" =>
    fields j ["type", "name", "text"]
    let text ← j.getObjVal? "text"
    fields text ["$secret"]
    discard <| string text "$secret"
    return []
  | "queue_consumer" =>
    fields j ["type", "handler", "queue_name"]
    discard <| string j "handler"
    match reference (← j.getObjVal? "queue_name") with
    | some (queue, "name") => return [.allow [.deliver] [.exact (.delivery queue self)]]
    | some (_, other) => throw s!"a queue delivery names {repr other}"
    | none => do discard <| string j "queue_name"; return [.allow [.deliver] [.any]]
  | "tail_consumer" =>
    fields j ["type", "service"]
    let service ← j.getObjVal? "service"
    match reference service with
    | some (watcher, "name") => return [.allow [.watchedBy] [.exact (.watcher watcher)]]
    | some (_, other) => throw s!"a consumer of events names {repr other}"
    | none => do discard service.getStr?; return [.allow [.watchedBy] [.ofKind kind]]
  | _ => throw s!"unsupported Worker binding {repr kind}"

def worker (s : Subject) (j : Json) : Read (List Statement) := do
  return (← (← j.getArr?).toList.mapM (bound s.id)).flatten

private def additions (s : Subject) (j : Json) : Read (List Statement) := do
  fields j ["public", "crons", "events", "classes", "containers", "online", "workflows", "entrypoints"]
  let mut result := []
  if let some value := optional j "public" then
    if ← value.getBool? then result := .publicUrl :: result
  if let some value := optional j "crons" then
    let crons ← Lean.fromJson? (α := List String) value
    unless crons.isEmpty do result := .scheduled :: result
  if let some value := optional j "events" then
    for event in ← Lean.fromJson? (α := List String) value do
      requireShape (["fetch", "queue", "scheduled", "tail"].contains event) s!"unsupported Worker event {repr event}"
  -- A module reaches the classes, workflows and entrypoints it exports through `ctx.exports`,
  -- without a binding.
  -- https://developers.cloudflare.com/workers/runtime-apis/context/#exports
  for (field, kind) in [("classes", "durable_object_namespace"), ("workflows", "workflow"),
      ("entrypoints", "calls")] do
    if let some value := optional j field then
      for name in ← Lean.fromJson? (α := List String) value do
        result := .exports kind name :: exact kind [s.id, name] :: result
  if let some value := optional j "containers" then
    for name in ← Lean.fromJson? (α := List String) value do
      result := .container s.id name none :: result
  if let some value := optional j "online" then
    for name in ← Lean.fromJson? (α := List String) value do
      result := .container s.id name (some true) :: result
  return result

/-- Kinds that hold no permission and give none, with every field they may disclose. A
kind missing here, or a field missing from its row, is unknown. -/
def inert : List (String × List String) := [
  ("Cloudflare.KV.Namespace", ["title", "jurisdiction"]),
  ("Cloudflare.D1.Database", ["name", "location", "read_replication"]),
  ("Cloudflare.R2.Bucket", ["name", "location", "storage_class"]),
  ("Cloudflare.Queue", ["name", "delivery_delay", "message_retention_period"]),
  ("Cloudflare.Vectorize.Index", ["dimensions", "metric", "name", "description", "metadata_indexes"]),
  ("Cloudflare.AiSearch.Instance", ["name", "website", "include", "exclude", "sync_interval",
    "chunk_size", "chunk_overlap", "index_by", "metadata", "reranking", "embedding_model"]),
  ("Cloudflare.SecretsStore.Store", ["name"]),
  ("Cloudflare.SecretsStore.Secret", ["store_id", "name"]),
  ("Cloudflare.Turnstile.Widget", ["domains", "mode", "name", "clearance_level", "region"]),
  ("Cloudflare.MtlsCertificate", ["certificates", "private_key", "ca", "name"]),
  ("Cloudflare.Hyperdrive.Config", ["origin", "password", "name", "caching", "origin_connection_limit"]),
  ("Cloudflare.Tunnel", ["name"]),
  ("Cloudflare.Private.Service", ["scheme", "host", "tunnel_id", "port", "verify", "authority", "name"]),
  ("Cloudflare.Private.Postgres", ["host", "tunnel_id", "port", "verify", "authority", "name"]),
  ("Cloudflare.Workflow.Subscription", ["script", "workflow", "events", "destination", "name"]),
  ("Cloudflare.Flagship.App", ["name"]),
  ("Cloudflare.Flagship.Flag", ["app_id", "name", "kind", "default", "variations", "description"])]

/-- Kinds that deliver, route, publish or identify, with every field they may disclose. -/
def granting : List (String × List String) := [
  ("Cloudflare.Queue.Consumer", ["queue", "script", "batch_size", "batch_window", "max_retries",
    "retry_delay", "max_concurrency", "dead_letter_queue"]),
  ("Cloudflare.Worker.Domain", ["hostname", "worker", "owner"]),
  ("Cloudflare.Worker.Identity", ["worker", "name", "owner"]),
  ("Cloudflare.Tunnel.Ingress", ["tunnel_id", "rules", "otherwise"]),
  ("Cloudflare.SecretsStore.ManagedSecret", ["store_id", "value", "name", "scopes", "comment"]),
  ("Cloudflare.Container.Application", ["script", "class", "owner", "image", "files", "instance", "max_instances", "internet"])]

/-- The services a managed secret's scopes may name. `workers` reads it only through a binding. -/
def scopes : List String := ["workers", "ai_gateway", "dex", "access", "containers", "websearch", "agents"]

private def worker? (j : Json) : Read String := do
  match reference j with
  | some (id, "name") => return id
  | _ => throw s!"names a Worker outside the program {j.compress}"

private def manages (s : Subject) (props : Json) : Read (List Statement) := do
  if let some (_, allowed) := inert.find? (·.1 == s.kind) then
    fields props allowed
    return []
  if let some (_, allowed) := granting.find? (·.1 == s.kind) then
    fields props allowed
  match s.kind with
  | "Cloudflare.Queue.Consumer" =>
    let queue := (reference (← props.getObjVal? "queue")).filter (·.2 == "name")
    let script := (reference (← props.getObjVal? "script")).filter (·.2 == "name")
    let delivery : Statement := match queue, script with
      | some (queue, _), some (script, _) => .allow [.deliver] [.exact (.delivery queue script)]
      | _, _ => .allow [.deliver] [.any]
    let some failed := optional props "dead_letter_queue" | return [delivery]
    match queue, reference failed with
    | some (queue, _), some (failed, "name") => return [delivery, .forwards queue failed]
    | _, _ => throw s!"a dead-letter queue names {failed.compress}"
  | "Cloudflare.Worker.Identity" =>
    return [.identifies (← worker? (← props.getObjVal? "name"))]
  | "Cloudflare.Worker.Domain" =>
    return [.route (← worker? (← props.getObjVal? "worker"))]
  | "Cloudflare.Container.Application" =>
    let internet ← (optional props "internet").mapM (·.getBool?)
    return [.container (← worker? (← props.getObjVal? "script")) (← string props "class")
      (some (internet.getD false))]
  | "Cloudflare.Tunnel.Ingress" =>
    let rules ← props.getObjValAs? (List Json) "rules"
    let published ← rules.mapM fun rule => do
      fields rule ["hostname", "service", "path"]
      return .publishes (match (← rule.getObjVal? "hostname").getStr? with
        | .ok "" | .error _ => "*"
        | .ok host => host)
    let some otherwise := optional props "otherwise" | return published
    let service := (← otherwise.getStr?).toList
    if service.length == 15 && service.take 12 == "http_status:".toList && (service.drop 12).all Char.isDigit
    then return published
    return published ++ [.publishes "*"]
  | "Cloudflare.SecretsStore.ManagedSecret" =>
    let some listed := optional props "scopes" | return []
    let listed ← Lean.fromJson? (α := List String) listed
    for scope in listed do
      requireShape (scopes.contains scope) s!"unsupported secret scope {repr scope}"
    return (listed.filter (· != "workers")).map .shares
  | _ => throw s!"unsupported provider additions for {repr s.kind}"

def additional (s : Subject) (j : Json) : Read (List Statement) := do
  let kind := s.kind
  if kind == "Cloudflare.Worker" then return ← additions s j
  if kind == "Cloudflare.CustomDomain" then
    fields j ["publicHostname", "zone", "service"]
    let service ← j.getObjVal? "service"
    let some (script, "service") := reference service
      | throw s!"names a Worker outside the program {service.compress}"
    return [.route script]
  if kind != "Cloudflare.WorkerScript" then
    fields j ["manages"]
    return ← manages s (← j.getObjVal? "manages")
  let mut result := []
  fields j ["resources", "logs", "workers_dev_subdomain"]
  if let some value := optional j "logs" then
    if value != .null then discard value.getBool?
  if let some value := optional j "workers_dev_subdomain" then
    if value != .null then
      discard value.getStr?
      result := .publicUrl :: result
  if let some resources := optional j "resources" then
    for (name, value) in (← resources.getObj?).toList do
      result := (← remote name value) ++ result
  return result

/-- Kinds a binding may name, with the family of the binding and the field that holds the
object's name. An account has one Secrets Store, so a secret's store tells nothing apart. -/
def identities : List (String × String × String) := [
  ("Cloudflare.D1.Database", "d1", "name"),
  ("Cloudflare.KV.Namespace", "kv_namespace", "title"),
  ("Cloudflare.R2.Bucket", "r2_bucket", "name"),
  ("Cloudflare.Queue", "queue", "name"),
  ("Cloudflare.Vectorize.Index", "vectorize", "name"),
  ("Cloudflare.AiSearch.Instance", "ai_search", "name"),
  ("Cloudflare.Hyperdrive.Config", "hyperdrive", "name"),
  ("Cloudflare.SecretsStore.Secret", "secrets_store_secret", "name"),
  ("Cloudflare.SecretsStore.ManagedSecret", "secrets_store_secret", "name"),
  ("Cloudflare.MtlsCertificate", "mtls_certificate", "name"),
  ("Cloudflare.Private.Service", "vpc_service", "name"),
  ("Cloudflare.Flagship.App", "flagship", "name"),
  ("Cloudflare.Worker", "service", "name"),
  ("Cloudflare.WorkerScript", "service", "name")]

/-- Which object the subject may be, from what it discloses: a name that is not a literal
string shows nothing. -/
def object (s : Subject) (j : Option Json) : List Statement :=
  let props := j.map fun j => (j.getObjVal? "manages").toOption.getD j
  let literal (field : String) := props.bind fun p => ((p.getObjVal? field).toOption.bind (·.getStr?.toOption))
  match identities.find? (·.1 == s.kind) with
  | some (_, family, name) => [.object family s.lookup (literal name)]
  | none => []

end Cloudflare

def decode : Decoder := fun s b => do
  if let some b := b then
    let js := (← (← Json.parse b.statement).getArr?).toList
    match s.kind with
    | "AWS.Lambda.Function" => return (← js.mapM (AWS.binding s)).flatten
    | "Kubernetes.Object" => return (← js.mapM Kubernetes.binding).flatten
    | "Cloudflare.Worker" => Cloudflare.worker s (← Json.parse b.statement)
    | _ => throw s!"unsupported binding host {repr s.kind}"
  else
    -- Additions on Cloudflare that are not understood might route the public to any Worker.
    let cloudflare := s.kind.startsWith "Cloudflare."
    let unknown (why : String) : Read (List Statement) :=
      if cloudflare then pure ([.unknown none why, .routesAny] ++ Cloudflare.object s none) else throw why
    let some text := s.additional | unknown "provider did not disclose access"
    if cloudflare then
      return ← match Json.parse text >>= Cloudflare.additional s with
        | .ok statements => pure (statements ++ Cloudflare.object s (Json.parse text).toOption)
        | .error why => unknown why
    let j ← Json.parse text
    if let some key := optional j "lookup" then
      fields j ["lookup"]
      return [.object s.kind s.lookup key.getStr?.toOption]
    if ["AWS.Worker.Role", "AWS.Worker.Policy"].contains s.kind then return ← AWS.worker s j
    if (← j.getObj?).isEmpty then return []
    match s.kind with
    | "AWS.Lambda.Function" | "AWS.Lambda.EventSourceMapping" => AWS.additional s j
    | "Kubernetes.Object" => Kubernetes.additional j
    | "Kubernetes.RandomSecret" =>
      fields j ["generateKeys"]
      let _ ← strings j "generateKeys"
      return []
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
