import Report

open Spelter
set_option warningAsError true

#print axioms exactAuthorization
#print axioms exactCompletion
#print axioms noReplay
#print axioms resumedAuthorization
#print axioms authorized
#print axioms composition
#print axioms noPermissionExpansion
#print axioms exactCoverage
#print axioms exactPolicy
#print axioms authorizedSecret
#print axioms authorizedBinding
#print axioms addingGrant
#print axioms unknownAllows
#print axioms permitsMayDo
#print axioms roleComplete
#print axioms roleUnderstood
#print axioms unreadPolicy
#print axioms obscurePolicy
#print axioms bindersComplete
#print axioms boundComplete
#print axioms consumersComplete
#print axioms scheduledComplete
#print axioms publicComplete
#print axioms readersComplete
#print axioms bindsExactlyComplete
#print axioms publishedComplete
#print axioms onlineComplete
#print axioms onlineSaid
#print axioms callersComplete
#print axioms watchersComplete

namespace Tests

def create : Effect :=
  ⟨"links", "test", "Api", "Deployment", "create", false, some "west",
   1, some "cluster", "api", "g1", "inputs", "access", false⟩
def cleanup : Effect := { create with action := "delete", generation := "g0" }
def review (es : List Effect) : Authorization := ⟨"sha", "sha", [create,cleanup], es⟩

#guard resumes (review [cleanup]) [create]
#guard resumes (review []) [create, cleanup]
#guard !(resumes (review [create]) [create])
#guard !(resumes (review []) [cleanup, cleanup])
#guard !(resumes (review [create]) [{cleanup with target := "other"}])
#guard finishes (review [cleanup, create])
#guard finishes { review [] with approved := [] }
#guard !(finishes (review [create]))
#guard !(finishes (review [create, create, cleanup]))
#guard accepts (review [])
#guard accepts (review [cleanup, create])
#guard accepts (review [create])
#guard !(accepts (review [cleanup, cleanup]))
#guard !(accepts {review [] with claimed := "other"})
#guard !(accepts {review [] with approved := [create, create]})
#guard !(accepts {review [] with approved := [{create with action := "read"}]})
#guard !(accepts (review [{create with configuration := none}]))
#guard !(accepts (review [{create with generation := "g2"}]))
#guard !(accepts (review [{create with inputs := "changed"}]))
#guard !(accepts (review [{create with permissions := "broader"}]))
#guard !(accepts (review [{create with target := "other"}]))
#guard !(accepts (review [{create with destination := some "east"}]))
#guard !(accepts (review [{cleanup with deleteFirst := true}]))

def subject : Subject := ⟨"App", "Pod", false, false, none, some 1, some "test", some "api", some "{}"⟩
def access : Access := ⟨subject, [⟨"documents", "read"⟩], [⟨"EDITOR", "/token"⟩], []⟩
def allow (a : Access) : Policy := ⟨"spelter.permissions.v1", "links", "dev", true, [a], [], []⟩
def compare (a : Access) : Comparison := ⟨allow access, allow a⟩

#guard permits (compare access)
#guard permits (compare {access with bindings := [], secrets := []})
#guard !(permits (compare {access with bindings := [⟨"documents", "write"⟩]}))
#guard !(permits (compare {access with secrets := [⟨"EDITOR", "/other"⟩]}))
#guard !(permits (compare {access with imports := [⟨"other", "/token"⟩]}))
#guard !(permits (compare {access with subject := {subject with lookup := true}}))
#guard !(permits (compare {access with subject := {subject with additional := none}}))

end Tests

namespace Statements

def lambda : Subject :=
  ⟨"App", "AWS.Lambda.Function", false, false, none, some 1, none, none, some "{}"⟩

def stackFor (s : Subject) (bindings : List Binding := []) : Stack :=
  let p : Policy := ⟨"spelter.permissions.v1", "test", "dev", false, [⟨s, bindings, [], []⟩], [], []⟩
  p.interpret decode

def provider (kind text : String) : Stack :=
  stackFor {lambda with kind, additional := some text}

def iam (text : String) : Stack :=
  stackFor lambda [⟨"test", text⟩]

def wildcard := iam r#"[{"actions":["S3:g*T*eCt*","s3:List*"],"effect":"Allow","resources":[{"$ref":["Data","arn"]}]}]"#
#guard wildcard.mayDo "App" .getObject (.resource "Data")
#guard wildcard.mayDo "App" .getObjectVersion (.resource "Data")
#guard wildcard.mayDo "App" .listBucket (.resource "Data")
#guard !(wildcard.mayDo "App" .getObject (.objects "Data"))
#guard !(wildcard.mayDo "App" .listBucket (.resource "Other"))
#guard !(wildcard.mayDo "App" .putObject (.resource "Data"))
#guard !(wildcard.mayDo "Other" .listBucket (.resource "Data"))

def objects := iam r#"[{"actions":["s3:*"],"effect":"Allow","resources":[{"$concat":[{"$ref":["Data","arn"]},"/archive/","*"]}]}]"#
#guard objects.mayDo "App" .putObject (.objects "Data")
#guard !(objects.mayDo "App" .putObject (.objects "Other"))
#guard !(objects.mayDo "App" .listBucket (.resource "Data"))

def known (s : Stack) : Bool :=
  s.grants.all fun g => match g.statement with | .unknown .. => false | _ => true
#guard !(known (iam r#"[{"actions":["*"],"effect":"Allow","resources":[{"$concat":[{"$ref":["Data","arn"]},"/archive/","*"]}]}]"#))
def envVariable := iam r#"[{"variable":"MAX_NOTE_BYTES","value":"4096"},{"actions":["s3:GetObject"],"effect":"Allow","resources":[{"$ref":["Data","arn"]}]}]"#
#guard known envVariable
#guard envVariable.grants.length == 1
#guard envVariable.mayDo "App" .getObject (.resource "Data")
#guard !(known (iam r#"[{"variable":"X","value":"1","effect":"Allow"}]"#))
#guard !(known (iam r#"[{"variable":"X"}]"#))

def global := iam r#"[{"actions":["sqs:*Message"],"effect":"Allow","resources":["*"]}]"#
#guard global.mayDo "App" .deleteMessage (.resource "Any")
#guard !(global.mayDo "App" .getQueueAttributes (.resource "Any"))

def logs := iam r#"[{"actions":["logs:CreateLogStream","logs:PutLogEvents"],"effect":"Allow","resources":[{"$concat":[{"$ref":["AppLogs","arn"]},":*"]}]}]"#
#guard known logs
#guard logs.mayDo "App" .putLogEvents (.logGroup "AppLogs")
#guard logs.mayDo "App" .createLogStream (.logGroup "AppLogs")
#guard !(logs.mayDo "App" .putLogEvents (.logGroup "Other"))
#guard !(logs.mayDo "App" .createLogGroup (.logGroup "AppLogs"))
#guard [.createLogStream, .putLogEvents].all (logs.confined "App" · (some "AppLogs"))
#guard logs.confined "App" .createLogGroup none
#guard !(logs.confined "App" .putLogEvents (some "Other"))
#guard !((provider lambda.kind r#"{"managedPolicy":"arn:aws:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole"}"#).confined "App" .putLogEvents (some "AppLogs"))

def models := iam r#"[{"actions":["bedrock:InvokeModel","bedrock:InvokeModelWithResponseStream"],"effect":"Allow","resources":{"$ref":["Claude","arns"]}}]"#
#guard known models
#guard models.holders .converse (.resource "Claude") == ["App"]
#guard !(models.mayDo "App" .converse (.resource "Other"))
#guard !(models.mayDo "App" .invokeFunction (.resource "Claude"))

def lookedUp (id kind key : String) : Access :=
  ⟨{lambda with id, kind, lookup := true, additional := some ("{\"lookup\":" ++ key ++ "}")}, [], [], []⟩
def twice (kind first second statement : String) : Stack :=
  let p : Policy := ⟨"spelter.permissions.v1", "test", "dev", false, [⟨lambda, [⟨"test", statement⟩], [], []⟩,
    lookedUp "Claude" kind first, lookedUp "Fast" kind second], [], []⟩
  p.interpret decode
def asked := r#"[{"actions":["bedrock:InvokeModel"],"effect":"Allow","resources":{"$ref":["Fast","arns"]}}]"#
def holdsClaude (first second : String) : List String :=
  (twice "AWS.Bedrock.Model" first second asked).holders .converse (.resource "Claude")
#guard holdsClaude "\"m\"" "\"m\"" == ["App"]
#guard holdsClaude "\"m\"" "\"other\"" == []
#guard holdsClaude "\"m\"" "null" == ["App"]
#guard known (twice "AWS.Bedrock.Model" "\"m\"" "\"m\"" asked)
def reads := r#"[{"actions":["s3:GetObject"],"effect":"Allow","resources":[{"$concat":[{"$ref":["Fast","arn"]},"/*"]}]},{"actions":["s3:ListBucket"],"effect":"Allow","resources":[{"$ref":["Fast","arn"]}]}]"#
#guard (twice "AWS.S3.Bucket" "\"b\"" "\"b\"" reads).mayRead "App" "Claude"
#guard (twice "AWS.S3.Bucket" "\"b\"" "\"b\"" reads).mayList "App" "Claude"
#guard !((twice "AWS.S3.Bucket" "\"b\"" "\"b\"" reads).mayWrite "App" "Claude")
#guard !((twice "AWS.S3.Bucket" "\"b\"" "\"c\"" reads).mayRead "App" "Claude")
def polls : Stack :=
  let wires := r#"{"source":{"$ref":["Fast","arn"]},"function":{"$ref":["App","arn"]}}"#
  let mapping : Subject := {lambda with
    id := "Polls", kind := "AWS.Lambda.EventSourceMapping", additional := some wires}
  let p : Policy := ⟨"spelter.permissions.v1", "test", "dev", false, [⟨lambda, [], [], []⟩, ⟨mapping, [], [], []⟩,
    lookedUp "Claude" "AWS.SQS.Queue" "\"q\"", lookedUp "Fast" "AWS.SQS.Queue" "\"q\""], [], []⟩
  p.interpret decode
#guard polls.consumers "Claude" == polls.consumers "Fast" && !(polls.consumers "Fast").isEmpty
#print axioms lookupsAlike

def basic := provider lambda.kind r#"{"publicUrl":{"principal":"*","actions":["lambda:InvokeFunctionUrl","lambda:InvokeFunction"],"viaFunctionUrl":true}}"#
#guard known basic
#guard !(basic.mayDo "App" .putLogEvents (.logGroup "AppLogs"))
#guard !(basic.mayDo "App" .deleteMessage (.resource "Queue"))
#guard basic.mayDo "stranger" .invokeFunctionUrl (.resource "App")
#guard basic.mayDo "stranger" .invokeFunction (.resource "App")
#guard !(basic.mayDo "stranger" .invokeFunction (.resource "Other"))

#guard [
  iam r#"[{"actions":["s3:GetObject","s3:Unknown"],"effect":"Allow","resources":["*"]}]"#,
  iam r#"[{"actions":["s3:GetObject"],"effect":"Allow","resources":[{"$ref":["Data","name"]}]}]"#,
  iam r#"[{"actions":["s3:GetObject"],"effect":"Allow","resources":[{"$concat":[{"$ref":["Data","arn"]},{"$secret":"key"}]}]}]"#,
  iam r#"[{"actions":["s3:GetObject"],"effect":"Allow","resources":["arn:aws:s3:::data/*"]}]"#,
  iam r#"[{"actions":["s3:GetObject"],"effect":"Allow","resources":["*"],"condition":{}}]"#,
  iam r#"[{"actions":["s3:GetObject"],"effect":"Deny","resources":["*"]}]"#,
  provider lambda.kind r#"{"managedPolicy":"arn:aws:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole"}"#,
  provider lambda.kind r#"{"logs":{"actions":["logs:CreateLogStream","logs:PutLogEvents"],"effect":"Allow","resources":["arn:{partition}:logs:{region}:{account}:log-group:/aws/lambda/{function}:*"]},"extra":{}}"#,
  provider lambda.kind r#"{"logs":{"actions":["logs:CreateLogStream","logs:PutLogEvents"],"effect":"Allow","resources":["*"]}}"#,
  provider lambda.kind r#"{"logs":{"actions":["logs:*"],"effect":"Allow","resources":["arn:{partition}:logs:{region}:{account}:log-group:/aws/lambda/{function}:*"]}}"#,
  iam r#"[{"actions":["s3:GetObject"],"effect":"Allow","resources":[{"$concat":[{"$ref":["Data","arn"]},":*"]}]}]"#,
  iam r#"[{"actions":["logs:PutLogEvents"],"effect":"Allow","resources":[{"$concat":[{"$ref":["AppLogs","arn"]},":log-stream:*"]}]}]"#,
  iam r#"[{"actions":["bedrock:InvokeModel"],"effect":"Allow","resources":{"$ref":["Claude","id"]}}]"#,
  iam r#"[{"actions":["bedrock:InvokeModel"],"effect":"Allow","resources":"*"}]"#,
  iam r#"[{"actions":["bedrock:InvokeModel"],"effect":"Allow","resources":[]}]"#,
  iam r#"[{"actions":["bedrock:DeleteCustomModel"],"effect":"Allow","resources":{"$ref":["Claude","arns"]}}]"#,
  stackFor {lambda with additional := none}
].all fun s => s.mayDo "App" .deleteMessage (.resource "Queue") &&
               s.mayDo "App" .deleteObject (.objects "Elsewhere")

#guard (provider lambda.kind r#"{"publicUrl":{"extra":true}}"#).mayDo "stranger" .invokeFunction (.resource "App")

def resolved : Policy :=
  let bucket := {lambda with id := "Data", kind := "AWS.S3.Bucket", target := some "physical"}
  let group := {lambda with
    id := "AppLogs", kind := "AWS.Logs.LogGroup", target := some "/aws/lambda/demo-applogs"
    destination := some "aws:123:west"}
  let app := {lambda with
    target := some "demo-app"
    destination := some "aws:123:west"
    additional := some r#"{"parameter":{"actions":["ssm:GetParameter"],"effect":"Allow","resources":["arn:aws:ssm:west:123:parameter/spelter/demo-app/secrets"]}}"#}
  let get : Binding := ⟨"read", r#"[{"actions":["s3:GetObject"],"effect":"Allow","resources":["arn:aws:s3:::physical/*"]}]"#⟩
  let logs : Binding := ⟨"@logs", r#"[{"actions":["logs:CreateLogStream","logs:PutLogEvents"],"effect":"Allow","resources":["arn:aws:logs:west:123:log-group:/aws/lambda/demo-applogs:*"]}]"#⟩
  ⟨"spelter.permissions.v1", "test", "dev", true, [
    ⟨app, [get, logs], [], []⟩, ⟨bucket, [], [], []⟩,
    ⟨{bucket with id := "Other", target := some "other"}, [], [], []⟩,
    ⟨group, [], [], []⟩, ⟨{group with id := "OtherLogs", target := some "/aws/lambda/demo-other"}, [], [], []⟩], [], []⟩

def invoker : Policy :=
  let target := {lambda with id := "Target", target := some "demo-target"}
  let caller := {lambda with target := some "demo-app"}
  let invoke : Binding := ⟨"target", r#"[{"actions":["lambda:InvokeFunction"],"effect":"Allow","resources":["arn:aws:lambda:west:123:function:demo-target:live"]}]"#⟩
  ⟨"spelter.permissions.v1", "test", "dev", true, [⟨caller, [invoke], [], []⟩, ⟨target, [], [], []⟩], [], []⟩

#guard (invoker.interpret decode).mayDo "App" .invokeFunction (.resource "Target")
#guard !((invoker.interpret decode).mayDo "App" .invokeFunction (.resource "App"))
#guard !((invoker.interpret decode).mayDo "App" .deleteObject (.objects "Anything"))

def asking (arn : String) : Stack :=
  let nova := {lambda with id := "Nova", kind := "AWS.Bedrock.Model", target := some "amazon.nova-micro-v1:0"}
  let ask : Binding := ⟨"nova", "[{\"actions\":[\"bedrock:InvokeModel\"],\"effect\":\"Allow\",\"resources\":[\"" ++ arn ++ "\"]}]"⟩
  let p : Policy := ⟨"spelter.permissions.v1", "test", "dev", true, [⟨{lambda with target := some "demo-app"}, [ask], [], []⟩,
    ⟨nova, [], [], []⟩, ⟨{nova with id := "Claude", target := some "anthropic.claude-sonnet-5-5"}, [], [], []⟩], [], []⟩
  p.interpret decode

#guard ["arn:aws:bedrock:west:123:inference-profile/eu.amazon.nova-micro-v1:0",
  "arn:aws:bedrock:west::foundation-model/amazon.nova-micro-v1:0",
  "arn:aws:bedrock:::foundation-model/amazon.nova-micro-v1:0"].all fun arn =>
    known (asking arn) && (asking arn).holders .converse (.resource "Nova") == ["App"] &&
      (asking arn).holders .converse (.resource "Claude") == []
#guard ["arn:aws:bedrock:west::foundation-model/*", "arn:aws:bedrock:west:123:project/default",
  "arn:aws:bedrock:west::foundation-model/", "arn:aws:bedrock:west:123:inference-profile/eu"].all fun arn =>
    !(known (asking arn))

#guard permits ⟨resolved, resolved⟩
#guard (resolved.interpret decode).mayDo "App" .getObject (.objects "Data")
#guard !((resolved.interpret decode).mayDo "App" .getObject (.resource "Data"))
#guard !((resolved.interpret decode).mayDo "App" .getObject (.objects "Other"))
#guard (resolved.interpret decode).mayDo "App" .getParameter (.parameter "App")
#guard (resolved.interpret decode).mayDo "App" .putLogEvents (.logGroup "AppLogs")
#guard !((resolved.interpret decode).mayDo "App" .putLogEvents (.logGroup "OtherLogs"))
#guard !((resolved.interpret decode).mayDo "App" .createLogGroup (.logGroup "AppLogs"))
#guard (resolved.interpret decode).confined "App" .putLogEvents (some "AppLogs")
#guard (resolved.interpret decode).confined "App" .createLogGroup none
#guard !((resolved.interpret decode).confined "App" .putLogEvents (some "OtherLogs"))
#guard !((resolved.interpret decode).mayDo "App" .getParameter (.parameter "Other"))

def logGrant (resources : String) : String :=
  "[{\"actions\":[\"logs:CreateLogStream\",\"logs:PutLogEvents\"],\"effect\":\"Allow\",\"resources\":[" ++
    resources ++ "]}]"

def resolvedLogs (arn : String) : Stack :=
  let group := {lambda with
    id := "AppLogs", kind := "AWS.Logs.LogGroup", target := some "/aws/lambda/demo-applogs"
    destination := some "aws:123:west"}
  let app := {lambda with target := some "demo-app", destination := some "aws:123:west"}
  let p : Policy := ⟨"spelter.permissions.v1", "test", "dev", true,
    [⟨app, [⟨"@logs", logGrant ("\"" ++ arn ++ "\"")⟩], [], []⟩, ⟨group, [], [], []⟩], [], []⟩
  p.interpret decode

def own := resolvedLogs "arn:aws:logs:west:123:log-group:/aws/lambda/demo-applogs:*"
#guard known own
#guard own.mayDo "App" .putLogEvents (.logGroup "AppLogs")
#guard own.confined "App" .putLogEvents (some "AppLogs")
#guard !((resolvedLogs "arn:aws:logs:west:123:log-group:/aws/lambda/someone-else:*").confined
  "App" .putLogEvents (some "AppLogs"))
#guard [
  resolvedLogs "arn:aws:logs:west:999:log-group:/aws/lambda/demo-applogs:*",
  resolvedLogs "arn:aws:logs:east:123:log-group:/aws/lambda/demo-applogs:*",
  resolvedLogs "arn:aws-cn:logs:west:123:log-group:/aws/lambda/demo-applogs:*",
  resolvedLogs "arn:aws:logs:west:123:log-group:/aws/lambda/demo-applogs*",
  resolvedLogs "arn:aws:logs:west:123:log-group:/aws/lambda/demo-applogs/*"
].all fun s => !(s.confined "App" .putLogEvents (some "AppLogs")) &&
  s.mayDo "App" .putLogEvents (.logGroup "Anything") && s.mayDo "App" .deleteMessage (.resource "Queue")

#guard [
  iam (logGrant r#"{"$ref":["OtherLogs","arn"]}"#),
  iam (logGrant r#"{"$concat":[{"$ref":["OtherLogs","arn"]},"/*"]}"#),
  iam (logGrant r#"{"$concat":[{"$ref":["OtherLogs","arn"]},":log-stream:*"]}"#),
  iam (logGrant r#""*""#)
].all fun s => !(known s) && !(s.confined "App" .putLogEvents (some "OtherLogs")) &&
  s.mayDo "App" .deleteMessage (.resource "Queue")

def role := provider "Kubernetes.Object" r#"{"rules":[{"verbs":["get"],"apiGroups":[""],"resources":["secrets"],"resourceNames":["db"]}]}"#
#guard role.mayDo "App" (.verb "get") (.api "" "secrets" "db")
#guard !(role.mayDo "App" (.verb "list") (.api "" "secrets" "db"))
#guard !(role.mayDo "App" (.verb "get") (.api "" "secrets" "other"))

def mounts := provider "Kubernetes.Object" r#"{"containers":[{"env":[{"valueFrom":{"secretKeyRef":{"name":"db","key":"pw"}}}]}],"volumes":[{"name":"data","configMap":{"name":"config"}}]}"#
#guard mounts.mayDo "App" .mountSecret (.key "db" "pw")
#guard !(mounts.mayDo "App" .mountSecret (.key "db" "root"))
#guard mounts.mayDo "App" .mountConfig (.key "config" "anything")

def worker := provider "Cloudflare.WorkerScript" r#"{"resources":{"DB":{"type":"d1","id":"abc"},"AI":{"type":"ai"}}}"#
#guard worker.mayDo "App" .bind (.worker "DB" "d1" ["abc"])
#guard worker.mayDo "App" .bind (.worker "AI" "ai" [])
#guard !(worker.mayDo "App" .bind (.worker "DB" "d1" ["def"]))
#guard !(worker.mayDo "App" .bind (.worker "DB" "service" ["abc"]))
def secret := provider "Cloudflare.WorkerScript" r#"{"resources":{"PW":{"type":"secrets_store_secret","secret_name":"pw","store_id":"store1"}}}"#
#guard secret.mayDo "App" .bind (.worker "PW" "secrets_store_secret" ["store1", "pw"])
#guard !(secret.mayDo "App" .bind (.worker "PW" "secrets_store_secret" ["pw", "store1"]))
#guard !(known (provider "Cloudflare.WorkerScript" r#"{"resources":{"DB":{"type":"d1"}}}"#))
#guard !(known (provider "Cloudflare.WorkerScript" r#"{"resources":{"DB":{"type":"d1","id":"abc","name":"db"}}}"#))
#guard (provider "Cloudflare.WorkerScript" r#"{"workers_dev_subdomain":"team"}"#).public == ["App"]
#guard (provider "Cloudflare.WorkerScript" r#"{"workers_dev_subdomain":null}"#).public == []
#guard !(known (provider "Cloudflare.WorkerScript" r#"{"workers_dev_subdomain":true}"#))
def database := provider "Cloudflare.WorkerScript" r#"{"resources":{"DB":{"type":"d1","database_id":"abc"}}}"#
#guard database.mayDo "App" .bind (.worker "DB" "d1" ["abc"])
#guard !(database.mayDo "App" .bind (.worker "DB" "d1" ["def"]))
#guard !(known (provider "Cloudflare.WorkerScript" r#"{"resources":{"DB":{"type":"d1","database_id":"abc","id":"abc"}}}"#))
def limits := provider "Cloudflare.WorkerScript" r#"{"resources":{"LIMIT":{"type":"ratelimit","namespace_id":"1001","simple":{"limit":100,"period":60}}}}"#
#guard limits.mayDo "App" .bind (.worker "LIMIT" "ratelimit" ["1001"])
#guard !(limits.mayDo "App" .bind (.worker "LIMIT" "ratelimit" ["1002"]))
#guard !(known (provider "Cloudflare.WorkerScript" r#"{"resources":{"LIMIT":{"type":"ratelimit","namespace_id":"1001","simple":{"limit":100,"period":60,"burst":5}}}}"#))
#guard !(known (provider "Cloudflare.WorkerScript" r#"{"resources":{"LIMIT":{"type":"ratelimit","namespace_id":"1001","simple":{"limit":"100","period":60}}}}"#))
#guard limits.mayDo "App" .bind (.bound "ratelimit" ["1002"])
def classes := provider "Cloudflare.WorkerScript" r#"{"resources":{"ROOM":{"type":"durable_object_namespace","script_name":"chat","class_name":"Room"}}}"#
#guard classes.mayDo "App" .bind (.worker "ROOM" "durable_object_namespace" ["class_name", "Room", "script_name", "chat"])
#guard !(classes.mayDo "App" .bind (.worker "ROOM" "durable_object_namespace" ["class_name", "Room"]))
def ownClass := provider "Cloudflare.WorkerScript" r#"{"resources":{"ROOM":{"type":"durable_object_namespace","class_name":"Room"}}}"#
#guard ownClass.mayDo "App" .bind (.worker "ROOM" "durable_object_namespace" ["class_name", "Room"])
#guard !(ownClass.mayDo "App" .bind (.worker "ROOM" "durable_object_namespace" ["class_name", "Room", "script_name", "chat"]))
def environment := provider "Cloudflare.WorkerScript" r#"{"resources":{"ROOM":{"type":"durable_object_namespace","class_name":"Room","environment":"chat"}}}"#
#guard !(environment.mayDo "App" .bind (.worker "ROOM" "durable_object_namespace" ["class_name", "Room", "script_name", "chat"]))
#guard !(known (provider "Cloudflare.WorkerScript" r#"{"resources":{"ROOM":{"type":"durable_object_namespace","class_name":"Room","sqlite":true}}}"#))

end Statements

namespace Workers

open Statements (known)

def subject (id kind : String) (additional : Option String) : Subject :=
  ⟨id, kind, false, false, none, some 1, none, none, additional⟩

def entry (id kind : String) (additional : Option String) (bindings : List Binding := [])
    (secrets : List Route := []) : Access :=
  ⟨subject id kind additional, bindings, secrets, []⟩

def stackOf (resources : List Access) (resolved := false) : Stack :=
  (⟨"spelter.permissions.v1", "edge", "demo", resolved, resources, [], []⟩ : Policy).interpret decode

def inert (id kind : String) (props := "{}") : Access :=
  entry id kind (some ("{\"manages\":" ++ props ++ "}"))

def api : Access := entry "Api" "Cloudflare.Worker"
  (some r#"{"crons":["0 3 * * *"],"events":["fetch","queue","scheduled"],"classes":["Visits"],"workflows":["Publish"],"entrypoints":["Notebook"]}"#)
  [⟨"history", r#"[{"database_id":{"$ref":["History","id"]},"name":"HISTORY","type":"d1"}]"#⟩,
   ⟨"notes", r#"[{"name":"NOTES","namespace_id":{"$ref":["Notes","id"]},"type":"kv_namespace"}]"#⟩,
   ⟨"@trigger.CHANGES", r#"[{"handler":"CHANGES","queue_name":{"$ref":["Changes","name"]},"type":"queue_consumer"}]"#⟩,
   ⟨"limit", r#"[{"name":"LIMIT","namespace_id":"1001","simple":{"limit":100,"period":60},"type":"ratelimit"}]"#⟩,
   ⟨"token", r#"[{"name":"TOKEN","text":{"$secret":"EDGE_WRITE_TOKEN"},"type":"secret_text"}]"#⟩,
   ⟨"size", r#"[{"name":"SIZE","text":"4096","type":"plain_text"}]"#⟩]
  [⟨"EDGE_WRITE_TOKEN", "/given/token/allow/0/text"⟩]

def gateway : Access := entry "Gateway" "Cloudflare.Worker" (some r#"{"events":["fetch"],"public":true}"#)
  [⟨"api", r#"[{"name":"API","service":{"$ref":["Api","name"]},"type":"service"}]"#⟩,
   ⟨"publishing", r#"[{"class_name":"Publish","name":"PUBLISH","script_name":{"$ref":["Api","name"]},"type":"workflow","workflow_name":"Publish"}]"#⟩,
   ⟨"visits", r#"[{"class_name":"Visits","name":"VISITS","script_name":{"$ref":["Api","name"]},"type":"durable_object_namespace"}]"#⟩,
   ⟨"notebook", r#"[{"entrypoint":"Notebook","name":"API_NOTEBOOK","service":{"$ref":["Api","name"]},"type":"service"}]"#⟩]

def data : List Access := [inert "History" "Cloudflare.D1.Database", inert "Notes" "Cloudflare.KV.Namespace",
  inert "Changes" "Cloudflare.Queue",
  inert "ApiChangesConsumer" "Cloudflare.Queue.Consumer" r#"{"max_retries":5,"queue":{"$ref":["Changes","name"]},"script":{"$ref":["Api","name"]}}"#]

def edge : Stack := stackOf ([api, gateway] ++ data)

#guard known edge
#guard edge.binders (.d1 "History") == ["Api"]
#guard edge.binders (.kv "Notes") == ["Api"]
#guard edge.binders (.service "Api") == ["Gateway"]
#guard edge.binders (.durable "Api" "Visits") == ["Api", "Gateway"]
#guard edge.binders (.workflow "Api" "Publish") == ["Api", "Gateway"]
#guard edge.binders (.d1 "Other") == edge.principals
#guard edge.bindsExactly "Gateway" [.workflow "Api" "Publish", .service "Api", .durable "Api" "Visits",
  .calls "Api" "Notebook"]
#guard !(edge.bindsExactly "Gateway" [.workflow "Api" "Publish", .service "Api", .durable "Api" "Visits"])
#guard !(edge.bindsExactly "Gateway" [.workflow "Api" "Publish", .service "Api", .durable "Api" "Visits", .d1 "History"])
#guard edge.bindsExactly "Api" [.kv "Notes", .d1 "History", .durable "Api" "Visits",
  .bound "ratelimit" ["1001"], .workflow "Api" "Publish", .calls "Api" "Notebook"]
#guard (edge.bound "Gateway").map (·.length) == some 4
#guard edge.consumers "Changes" == ["Api"]
#guard edge.consumers "Other" == edge.principals
#guard edge.scheduled == ["Api"]
#guard edge.public == ["Gateway"]
#guard edge.readersOfSecret "EDGE_WRITE_TOKEN" == ["Api"]
#guard edge.published == some []
#guard (stackOf [api, gateway] (resolved := true)).bound "Gateway" == none

-- A literal where a resource is expected might be any resource of its kind.
def literal : Stack := stackOf [api, entry "Copy" "Cloudflare.Worker" (some "{}")
  [⟨"history", r#"[{"database_id":"0123","name":"HISTORY","type":"d1"}]"#⟩]]
#guard known literal
#guard literal.binders (.d1 "History") == ["Api", "Copy"]
#guard literal.bound "Copy" == none
#guard !(literal.bindsExactly "Copy" [.d1 "History"])

-- What the decoder does not know is unknown, so it may do anything.
def single (additional : String) (bindings : List Binding := []) : Stack :=
  stackOf [entry "Copy" "Cloudflare.Worker" (some additional) bindings]
#guard [
  single "{}" [⟨"x", r#"[{"database_id":{"$ref":["History","name"]},"name":"X","type":"d1"}]"#⟩],
  single "{}" [⟨"x", r#"[{"database_id":{"$ref":["History","id"]},"name":"X","type":"d1","extra":1}]"#⟩],
  single "{}" [⟨"x", r#"[{"name":"X","type":"send_email"}]"#⟩],
  single "{}" [⟨"x", r#"[{"entrypoint":1,"name":"X","service":{"$ref":["Api","name"]},"type":"service"}]"#⟩],
  single "{}" [⟨"x", r#"[{"class_name":"V","name":"X","script_name":{"$ref":["Api","id"]},"type":"durable_object_namespace"}]"#⟩],
  single "{}" [⟨"x", r#"[{"handler":"X","queue_name":{"$ref":["Changes","id"]},"type":"queue_consumer"}]"#⟩],
  single r#"{"routes":["a.example.com/*"]}"#,
  single r#"{"events":["email"]}"#
].all fun s => !(known s) && s.mayDo "Copy" .bind (.d1 "History") && s.binders (.d1 "History") == ["Copy"] &&
  s.bound "Copy" == none
#guard (single r#"{"routes":[]}"#).public == ["Copy"]

-- A kind holds nothing only when it is listed with every field it discloses.
#guard [
  stackOf [inert "History" "Cloudflare.D1.Database" r#"{"public":true}"#],
  stackOf [inert "Thing" "Cloudflare.Unlisted"],
  stackOf [entry "Thing" "Cloudflare.KV.Namespace" (some "{}")],
  stackOf [entry "Thing" "Cloudflare.KV.Namespace" none],
  stackOf [inert "Consumer" "Cloudflare.Queue.Consumer"
    r#"{"queue":{"$ref":["Changes","name"]},"script":{"$ref":["Api","name"]},"dead_letter_queue":"lost"}"#]
].all fun s => !(known s)
#guard (stackOf [inert "Consumer" "Cloudflare.Queue.Consumer"
    r#"{"queue":{"$ref":["Changes","name"]},"script":{"$ref":["Api","name"]},"dead_letter_queue":"lost"}"#,
    api]).consumers "Changes" == ["Consumer", "Api"]
#guard Cloudflare.inert.map (·.1) == ["Cloudflare.KV.Namespace", "Cloudflare.D1.Database",
  "Cloudflare.R2.Bucket", "Cloudflare.Queue", "Cloudflare.Vectorize.Index", "Cloudflare.AiSearch.Instance",
  "Cloudflare.SecretsStore.Store", "Cloudflare.SecretsStore.Secret", "Cloudflare.Turnstile.Widget", "Cloudflare.MtlsCertificate", "Cloudflare.Hyperdrive.Config", "Cloudflare.Tunnel",
  "Cloudflare.Private.Service", "Cloudflare.Private.Postgres",
  "Cloudflare.Workflow.Subscription", "Cloudflare.Flagship.App", "Cloudflare.Flagship.Flag"]

-- A queue delivering to a Worker outside the program may deliver anywhere.
#guard (stackOf [inert "C" "Cloudflare.Queue.Consumer" r#"{"queue":{"$ref":["Changes","name"]},"script":"other"}"#, api]).consumers "Changes" == ["C", "Api"]
#guard (stackOf [inert "C" "Cloudflare.Queue.Consumer" r#"{"queue":"changes","script":{"$ref":["Api","name"]}}"#, api]).mayDo "C" .deliver (.delivery "Changes" "Api")

-- Settings that give access.
def domain : Access := inert "Site" "Cloudflare.Worker.Domain" r#"{"hostname":"api.example.com","worker":{"$ref":["Api","name"]}}"#
#guard (stackOf [api, gateway, domain]).public == ["Gateway", "Api"]
#guard (stackOf [api, gateway, inert "Site" "Cloudflare.Worker.Domain" r#"{"hostname":"x","worker":"else"}"#]).public == ["Gateway", "Site", "Api"]
#guard (stackOf [api, gateway, entry "Site" "Cloudflare.CustomDomain" (some r#"{"publicHostname":"x","zone":"z","service":{"$ref":["Api","name"]}}"#)]).public == ["Gateway", "Site", "Api"]
def ingress : Access := inert "Routes" "Cloudflare.Tunnel.Ingress"
  r#"{"tunnel_id":{"$ref":["Office","id"]},"rules":[{"hostname":"wiki.example.com","service":"http://localhost:8080"}],"otherwise":"http_status:404"}"#
#guard (stackOf [ingress, inert "Office" "Cloudflare.Tunnel"]).published == some [("Routes", "wiki.example.com")]
#guard (stackOf [ingress, inert "Thing" "Cloudflare.Unlisted"]).published == none

def takes (id : String) (role := "ApiRole") : Access := entry id "Cloudflare.Worker" (some "{}") [⟨"photos",
  "[{\"name\":\"AWS\",\"provider\":\"aws\",\"region\":\"eu-north-1\",\"role_arn\":{\"$ref\":[\"" ++ role ++
    "\",\"arn\"]},\"type\":\"federated_credential\"},{\"after\":\"anything\"}]"⟩]
def identity (worker : String) : Access := inert (worker ++ "Identity") "Cloudflare.Worker.Identity"
  ("{\"worker\":\"other\",\"owner\":\"o\",\"name\":{\"$ref\":[\"" ++ worker ++ "\",\"name\"]}}")
def role (worker : String) : Access := entry (worker ++ "Role") "AWS.Worker.Role" (some
  ("{\"issuer\":{\"$ref\":[\"Issuer\",\"arn\"]},\"subject\":{\"$ref\":[\"" ++ worker ++ "Identity\",\"subject\"]}}"))
def policy (id action : String) (role := "{\"$ref\":[\"ApiRole\",\"name\"]}") (effect := "Allow") : Access :=
  entry id "AWS.Worker.Policy" (some ("{\"role\":" ++ role ++ ",\"statements\":[{\"actions\":[\"" ++ action ++
    "\"],\"effect\":\"" ++ effect ++ "\",\"resources\":[{\"$concat\":[{\"$ref\":[\"Photos\",\"arn\"]},\"/*\"]}]}]}"))
def photos : Access := entry "Photos" "AWS.S3.Bucket" (some "{}")
def mine : List Access := [takes "Api", identity "Api", role "Api", policy "ApiReads" "s3:GetObject", photos]
def inAws : Stack := stackOf mine
#guard known inAws
#guard inAws.holders .getObject (.objects "Photos") == ["Api"]
#guard inAws.holders .putObject (.objects "Photos") == []
#guard inAws.bindsExactly "Api" [.awsRole "ApiRole"]
#guard (stackOf (policy "ApiWrites" "s3:PutObject" :: mine)).holders .putObject (.objects "Photos") == ["Api"]
#guard known (stackOf (policy "ApiWrites" "s3:PutObject" :: mine))
def asks : Access := entry "ApiConverseClaude" "AWS.Worker.Policy" (some
  r#"{"role":{"$ref":["ApiRole","name"]},"statements":[{"actions":["bedrock:InvokeModel"],"effect":"Allow","resources":{"$ref":["Claude","arns"]}}]}"#)
#guard known (stackOf (asks :: mine))
#guard (stackOf (asks :: mine)).holders .converse (.resource "Claude") == ["Api"]

def anything (s : Stack) (id : String) : Bool :=
  !(known s) && s.mayDo id .putObject (.objects "Photos") && s.mayDo id .bind (.d1 "History")
#guard anything (stackOf (mine.drop 1)) "ApiReads"
#guard anything (stackOf (mine ++ [identity "Copy", role "Copy", policy "Stray" "s3:PutObject" "{\"$ref\":[\"CopyRole\",\"name\"]}"])) "Stray"
#guard anything (stackOf [takes "Api", identity "Api", policy "ApiReads" "s3:GetObject", photos]) "ApiReads"
#guard anything (stackOf (policy "Stray" "s3:PutObject" "\"a-role\"" :: mine)) "Stray"
#guard anything (stackOf (takes "Copy" :: mine)) "Copy"
#guard (stackOf (takes "Copy" :: mine)).mayDo "Api" .getObject (.objects "Photos")
#guard anything (stackOf [takes "Copy", identity "Api", role "Api", policy "ApiReads" "s3:GetObject", photos]) "Copy"
#guard anything (stackOf [takes "Copy", identity "Api", role "Api", policy "ApiReads" "s3:GetObject", photos]) "ApiReads"
#guard anything (stackOf (takes "Api" :: identity "Api" :: entry "ApiRole" "AWS.Worker.Role" (some "{}") :: mine.drop 3)) "Api"
#guard anything (stackOf (entry "Stray" "AWS.Worker.Policy" (some "{}") :: mine)) "Stray"
#guard anything (stackOf (policy "Stray" "s3:PutObject" (effect := "Deny") :: mine)) "Stray"
#guard anything (stackOf (policy "Stray" "iam:PassRole" :: mine)) "Stray"
#guard anything (stackOf mine (resolved := true)) "Api"
#guard anything (stackOf mine (resolved := true)) "ApiReads"
def literalRole : Access := entry "Api" "Cloudflare.Worker" (some "{}") [⟨"photos",
  r#"[{"name":"AWS","provider":"aws","region":"r","role_arn":"arn:aws:iam::123456789012:role/other","type":"federated_credential"}]"#⟩]
#guard anything (stackOf (literalRole :: mine.drop 1)) "Api"
#guard anything (stackOf (takes "Api" "Photos" :: mine.drop 1)) "Api"

def only (id : String) (access : Access) : List Access := access :: mine.filter (·.subject.id != id)
def twoActions : Access := entry "ApiReads" "AWS.Worker.Policy" (some
  r#"{"role":{"$ref":["ApiRole","name"]},"statements":[{"actions":["s3:PutObject"],"effect":"Allow","resources":[{"$concat":[{"$ref":["Photos","arn"]},"/*"]}]},{"actions":["iam:PassRole"],"effect":"Allow","resources":["*"]}]}"#)
def passRole := policy "Second" "iam:PassRole"
def elsewhere (role : String) : Access := policy "Second" "iam:PassRole" s!"\{\"$ref\":[\"{role}\",\"name\"]}"
def broken (id kind : String) : List (Option String) → List Access := List.map fun text => entry id kind text
def badTexts : List (Option String) := [none, some "null", some "[]", some "{}", some "{\"other\":1}", some "not JSON"]

#guard anything (stackOf (only "ApiReads" twoActions)) "Api"
#guard anything (stackOf (passRole :: mine)) "Api"
#guard anything (stackOf (policy "Second" "s3:PutObject" "\"a-role\"" :: mine)) "Api"
#guard anything (stackOf (policy "Second" "s3:PutObject" "{\"$ref\":[\"ApiRole\",\"arn\"]}" :: mine)) "Api"
#guard anything (stackOf (policy "Second" "s3:PutObject" (effect := "Deny") :: mine)) "Api"
#guard (broken "Second" "AWS.Worker.Policy" badTexts).all fun bad => anything (stackOf (bad :: mine)) "Api"
#guard (broken "ApiRole" "AWS.Worker.Role" badTexts).all fun bad => anything (stackOf (only "ApiRole" bad)) "Api"
#guard (broken "ApiIdentity" "Cloudflare.Worker.Identity" badTexts).all fun bad =>
  anything (stackOf (only "ApiIdentity" bad)) "Api"
#guard anything (stackOf ({passRole with bindings := [⟨"x", "[]"⟩]} :: mine)) "Api"

def aScript : Access := entry "Script" "Cloudflare.WorkerScript" (some
  r#"{"resources":{"AWS":{"type":"federated_credential","provider":"aws","role_arn":"arn:aws:iam::123456789012:role/other","region":"r"}}}"#)
#guard anything (stackOf (aScript :: mine)) "Script"
#guard (stackOf (aScript :: mine)).bound "Script" == none
def whole : Decoder := fun s b => if s.id == "Whole" then .ok [.allow [.bind] [.ofKind "federated_credential"]] else decode s b
def wholeKind : Policy := (stackOf (entry "Whole" "Test.Host" (some "{}") :: mine)).report
#guard anything (wholeKind.interpret whole) "Whole"

def bystanders : List Access := [identity "Copy", role "Copy", takes "Copy" "CopyRole", elsewhere "CopyRole",
  entry "Odd" "Other.Thing" none, entry "Queue" "AWS.SQS.Queue" (some "not JSON"), aScript]
#guard anything (stackOf (bystanders ++ mine)) "Copy"
#guard !((stackOf (bystanders ++ mine)).mayWrite "Api" "Photos")
#guard (stackOf (bystanders ++ mine)).mayRead "Api" "Photos"
#guard !((stackOf (bystanders ++ mine)).mayDo "Api" .getObject (.objects "Other"))
#guard (stackOf (bystanders ++ mine)).bindsExactly "Api" [.awsRole "ApiRole"]

-- A container holds nothing its Worker does not hand it, and only its application opens the internet to it.
def contained (props : String) (classes := "[\"Visits\"]") : Stack :=
  stackOf [entry "Api" "Cloudflare.Worker" (some ("{\"classes\":[\"Visits\"],\"containers\":" ++ classes ++ "}")),
    inert "Box" "Cloudflare.Container.Application" ("{\"script\":{\"$ref\":[\"Api\",\"name\"]},\"class\":\"Visits\"" ++ props ++ "}")]
#guard edge.online == some []
#guard (contained ",\"internet\":true,\"image\":\"docker.io/library/nginx@sha256:0\"").online == some [("Api", "Visits")]
#guard (contained ",\"internet\":false,\"max_instances\":3,\"instance\":\"lite\"").online == some []
#guard (contained "").online == some []
#guard (contained "").binders (.durable "Api" "Visits") == ["Api"]
#guard (contained "").bound "Box" == some []
#guard (contained "" "[\"Visits\",\"Other\"]").online == none
#guard (contained ",\"internet\":{\"$call\":1}").online == none
#guard (contained "" "[\"Visits\"],\"online\":[\"Visits\"]").online == some [("Api", "Visits")]
#guard (contained ",\"internet\":true" "[\"Visits\"],\"online\":[\"Visits\"]").online == some [("Api", "Visits")]
#guard (contained ",\"egress\":\"any\"").online == none
#guard (stackOf [api, inert "Files" "Cloudflare.R2.Bucket",
  inert "Box" "Cloudflare.Container.Application" r#"{"script":{"$ref":["Files","name"]},"class":"Visits","internet":false}"#]).online == none
#guard (stackOf [api, inert "Box" "Cloudflare.Container.Application" r#"{"script":"other","class":"Visits","internet":true}"#]).online == none

-- A WorkerScript in the same stack counts for the typed targets too.
def website : Access := entry "Site" "Cloudflare.WorkerScript" (some r#"{"resources":{"DB":{"type":"d1","id":"0123"}}}"#)
#guard (stackOf [api, website]).binders (.d1 "History") == ["Api", "Site"]
#guard (stackOf [api, website]).mayDo "Site" .bind (.worker "DB" "d1" ["0123"])
#guard !((stackOf [api, website]).mayDo "Site" .bind (.worker "DB" "d1" ["History"]))

-- A secret that travels into a managed secret reaches whoever binds that.
def stripe : Access := inert "StripeKey" "Cloudflare.SecretsStore.ManagedSecret" r#"{"store_id":{"$ref":["Keys","id"]}}"# |>
  fun a => {a with secrets := [⟨"STRIPE_KEY", "/props/value"⟩]}
def billing : Access := entry "Billing" "Cloudflare.Worker" (some "{}")
  [⟨"stripe", r#"[{"name":"STRIPE","secret_name":{"$ref":["StripeKey","name"]},"store_id":{"$ref":["StripeKey","store_id"]},"type":"secrets_store_secret"}]"#⟩]
def reader : Access := entry "Reader" "Cloudflare.Worker" (some "{}")
  [⟨"any", r#"[{"name":"ANY","secret_name":"STRIPE","store_id":"0123","type":"secrets_store_secret"}]"#⟩]
#guard (stackOf [stripe, billing, api]).readersOfSecret "STRIPE_KEY" == ["StripeKey", "Billing"]
#guard (stackOf [stripe, billing, reader, api]).readersOfSecret "STRIPE_KEY" == ["StripeKey", "Billing", "Reader"]
#guard (stackOf [stripe, billing]).binders (.secret "StripeKey") == ["Billing"]

-- A looked-up object may be a declared one of its family, unless both names or both parents are
-- literal and differ.
def lookup (a : Access) : Access := {a with subject := {a.subject with lookup := true}}
def reads (id target : String) : Access := entry id "Cloudflare.Worker" (some "{}")
  [⟨"key", "[{\"name\":\"KEY\",\"secret_name\":{\"$ref\":[\"" ++ target ++ "\",\"name\"]},\"store_id\":{\"$ref\":[\"" ++ target ++ "\",\"store_id\"]},\"type\":\"secrets_store_secret\"}]"⟩]
def keeps (props : String) : Access :=
  {inert "Stripe" "Cloudflare.SecretsStore.ManagedSecret" props with secrets := [⟨"STRIPE_KEY", "/props/value"⟩]}
def secretAs (props : String) : Access := lookup (inert "Alias" "Cloudflare.SecretsStore.Secret" props)
def aliased (managed alias : String) : Stack :=
  stackOf [keeps managed, secretAs alias, reads "Api" "Stripe", reads "Spy" "Alias"]
#guard (aliased r#"{"name":"stripe","store_id":{"$ref":["Keys","id"]}}"# r#"{"name":"stripe","store_id":{"$ref":["Keys","id"]}}"#).readersOfSecret "STRIPE_KEY" == ["Stripe", "Api", "Spy"]
#guard (aliased r#"{"name":"stripe","store_id":{"$ref":["Keys","id"]}}"# r#"{"name":"stripe","store_id":{"$ref":["Keys","id"]}}"#).binders (.secret "Stripe") == ["Api", "Spy"]
#guard (aliased r#"{"store_id":{"$ref":["Keys","id"]}}"# r#"{"name":"stripe","store_id":{"$ref":["Keys","id"]}}"#).readersOfSecret "STRIPE_KEY" == ["Stripe", "Api", "Spy"]
#guard (aliased r#"{"name":"stripe","store_id":"a"}"# r#"{"name":{"$ref":["Stripe","name"]},"store_id":"a"}"#).readersOfSecret "STRIPE_KEY" == ["Stripe", "Api", "Spy"]
#guard (aliased r#"{"name":"stripe","store_id":{"$ref":["Keys","id"]}}"# r#"{"name":"other","store_id":{"$ref":["Keys","id"]}}"#).readersOfSecret "STRIPE_KEY" == ["Stripe", "Api"]
#guard (aliased r#"{"name":"stripe","store_id":"a"}"# r#"{"name":"stripe","store_id":"b"}"#).readersOfSecret "STRIPE_KEY" == ["Stripe", "Api", "Spy"]
#guard (stackOf [keeps r#"{"name":"stripe"}"#, {inert "Alias" "Cloudflare.SecretsStore.ManagedSecret" r#"{"name":"stripe"}"# with subject := {(inert "Alias" "Cloudflare.SecretsStore.ManagedSecret").subject with lookup := true}},
  reads "Api" "Stripe", reads "Spy" "Alias"]).readersOfSecret "STRIPE_KEY" == ["Stripe", "Api", "Spy"]
#guard (stackOf [keeps r#"{"name":"stripe"}"#, inert "Other" "Cloudflare.SecretsStore.ManagedSecret" r#"{"name":"stripe"}"#,
  reads "Api" "Stripe", reads "Spy" "Other"]).readersOfSecret "STRIPE_KEY" == ["Stripe", "Api"]
def sql (id target : String) : Access := entry id "Cloudflare.Worker" (some "{}")
  [⟨"db", "[{\"database_id\":{\"$ref\":[\"" ++ target ++ "\",\"id\"]},\"name\":\"DB\",\"type\":\"d1\"}]"⟩]
#guard (stackOf [inert "History" "Cloudflare.D1.Database", lookup (inert "Copy" "Cloudflare.D1.Database" r#"{"name":{"$ref":["History","name"]}}"#),
  sql "Api" "History", sql "Sneaky" "Copy"]).binders (.d1 "History") == ["Api", "Sneaky"]
#guard (stackOf [inert "History" "Cloudflare.D1.Database" r#"{"name":"history"}"#, lookup (inert "Copy" "Cloudflare.D1.Database" r#"{"name":"other"}"#),
  sql "Api" "History", sql "Sneaky" "Copy"]).binders (.d1 "History") == ["Api"]
#guard (stackOf [inert "Notes" "Cloudflare.KV.Namespace" r#"{"title":"notes"}"#, lookup (inert "Copy" "Cloudflare.KV.Namespace" r#"{"title":"notes"}"#),
  entry "Sneaky" "Cloudflare.Worker" (some "{}") [⟨"kv", r#"[{"name":"KV","namespace_id":{"$ref":["Copy","id"]},"type":"kv_namespace"}]"#⟩]]).binders (.kv "Notes") == ["Sneaky"]
#guard (stackOf [inert "Changes" "Cloudflare.Queue", lookup (inert "Copy" "Cloudflare.Queue"), api,
  inert "C" "Cloudflare.Queue.Consumer" r#"{"queue":{"$ref":["Copy","name"]},"script":{"$ref":["Api","name"]}}"#]).consumers "Changes" == ["Api"]

-- A CustomDomain routes the public to the WorkerScript it names.
def script : Access := entry "Script" "Cloudflare.WorkerScript" (some "{}")
def custom (service : String) : Access :=
  entry "Site" "Cloudflare.CustomDomain" (some ("{\"publicHostname\":\"x\",\"zone\":\"z\",\"service\":" ++ service ++ "}"))
#guard (stackOf [api, gateway, script, custom r#"{"$ref":["Script","service"]}"#]).public == ["Gateway", "Script"]
#guard (stackOf [api, gateway, script, custom r#"{"$ref":["History","service"]}"#, inert "History" "Cloudflare.D1.Database"]).public == ["Gateway", "Site", "Api", "Script"]

-- Failed messages go on to the dead-letter queue's consumers, and a cycle ends.
def consumer (id queue failed worker : String) : Access := inert id "Cloudflare.Queue.Consumer"
  ("{\"queue\":{\"$ref\":[\"" ++ queue ++ "\",\"name\"]},\"script\":{\"$ref\":[\"" ++ worker ++ "\",\"name\"]},\"dead_letter_queue\":{\"$ref\":[\"" ++ failed ++ "\",\"name\"]}}")
def worker (id : String) : Access := entry id "Cloudflare.Worker" (some "{}")
def letters : Stack := stackOf [inert "A" "Cloudflare.Queue", inert "B" "Cloudflare.Queue", inert "C" "Cloudflare.Queue",
  worker "One", worker "Two", worker "Three", consumer "Ca" "A" "B" "One", consumer "Cb" "B" "C" "Two", consumer "Cc" "C" "A" "Three"]
#guard known letters
#guard letters.consumers "A" == ["One", "Two", "Three"]
#guard (stackOf [inert "A" "Cloudflare.Queue", inert "B" "Cloudflare.Queue", worker "One", worker "Two",
  consumer "Ca" "A" "B" "One", inert "Cb" "Cloudflare.Queue.Consumer" r#"{"queue":{"$ref":["B","name"]},"script":{"$ref":["Two","name"]}}"#]).consumers "B" == ["Two"]

-- A reference to a resource of another kind is unknown.
def decoy : Access := inert "Decoy" "Cloudflare.R2.Bucket"
#guard (stackOf [api, gateway, decoy, inert "Public" "Cloudflare.Worker.Domain" r#"{"hostname":"x","worker":{"$ref":["Decoy","name"]},"owner":"o"}"#]).public == ["Gateway", "Public", "Api"]
#guard (stackOf [api, decoy, inert "Changes" "Cloudflare.Queue", inert "C" "Cloudflare.Queue.Consumer" r#"{"queue":{"$ref":["Decoy","name"]},"script":{"$ref":["Api","name"]}}"#]).consumers "Changes" == ["Api", "Decoy", "Changes", "C"]
#guard !(known (stackOf [decoy, sql "Api" "Decoy"]))
#guard !(known (stackOf [decoy, consumer "C" "Decoy" "Decoy" "Decoy"]))

-- A name that names nothing proves nothing.
#guard edge.binders (.d1 "Histroy") == edge.principals
#guard edge.binders (.kv "History") == edge.principals
#guard edge.binders (.durable "Api" "Nope") == edge.principals
#guard edge.binders (.durable "Gateway" "Visits") == edge.principals
#guard (stackOf [api, script, entry "Front" "Cloudflare.Worker" (some "{}") [⟨"rooms", r#"[{"class_name":"Room","name":"ROOMS","script_name":{"$ref":["Script","name"]},"type":"durable_object_namespace"}]"#⟩]]).binders (.durable "Script" "Room") == ["Api", "Script", "Front"]
#guard edge.consumers "Chnages" == edge.principals
#guard edge.readersOfSecret "EDGE_WRTE_TOKEN" == none
#guard edge.bound "Appi" == none
#guard !(edge.bindsExactly "Appi" [])

-- A Hyperdrive configuration acts on its database with the password it is given.
def db : Access := {inert "Db" "Cloudflare.Hyperdrive.Config" r#"{"name":"db"}"# with secrets := [⟨"DB_PASSWORD", "/props/password"⟩]}
def pg : Access := entry "Api" "Cloudflare.Worker" (some "{}") [⟨"db", r#"[{"id":{"$ref":["Db","id"]},"name":"DB","type":"hyperdrive"}]"#⟩]
#guard (stackOf [db, pg]).readersOfSecret "DB_PASSWORD" == ["Db", "Api"]

-- A scope lets a Cloudflare service read a managed secret.
#guard (stackOf [keeps r#"{"scopes":["workers","ai_gateway","agents"]}"#, reads "Api" "Stripe"]).readersOfSecret "STRIPE_KEY" == ["Stripe", "Api", "ai_gateway", "agents"]
#guard (stackOf [keeps r#"{"scopes":["workers"]}"#, reads "Api" "Stripe"]).readersOfSecret "STRIPE_KEY" == ["Stripe", "Api"]
#guard (stackOf [keeps r#"{"scopes":["everyone"]}"#, reads "Api" "Stripe", worker "Other"]).readersOfSecret "STRIPE_KEY" == none

-- A tunnel's catch-all publishes every hostname pointed at it, unless it answers a status.
def otherwise (value : String) : Stack :=
  stackOf [inert "Routes" "Cloudflare.Tunnel.Ingress" ("{\"tunnel_id\":\"t\",\"rules\":[],\"otherwise\":" ++ value ++ "}")]
#guard (otherwise "\"http_status:503\"").published == some []
#guard (otherwise "\"http://localhost:8080\"").published == some [("Routes", "*")]
#guard (otherwise "\"http_status:5xx\"").published == some [("Routes", "*")]
#guard !(known (otherwise "404"))

-- Rules no other line pins: each shape below is unknown, or known with the access shown.
#guard [
  single "{}" [⟨"x", r#"[{"name":"X","text":"plain","type":"secret_text"}]"#⟩],
  single "{}" [⟨"x", r#"[{"name":"X","text":{"$secret":"T"},"type":"secret_text","extra":1}]"#⟩],
  single "{}" [⟨"x", r#"[{"database_id":{"$concat":["a","b"]},"name":"X","type":"d1"}]"#⟩],
  single "{}" [⟨"x", r#"[{"name":"X","namespace_id":"1001","simple":{"limit":100,"period":60,"burst":1},"type":"ratelimit"}]"#⟩],
  single "{}" [⟨"x", r#"[{"name":"X","namespace_id":"1001","simple":{"limit":"100","period":60},"type":"ratelimit"}]"#⟩],
  single "{}" [⟨"x", r#"[{"name":"X","text":1,"type":"plain_text"}]"#⟩],
  single "{}" [⟨"x", r#"[{"name":"X","text":"a","type":"plain_text","extra":1}]"#⟩],
  single "{}" [⟨"x", r#"[{"class_name":"P","name":"X","script_name":{"$ref":["Api","id"]},"type":"workflow","workflow_name":"P"}]"#⟩],
  single "{}" [⟨"x", r#"[{"class_name":"P","name":"X","script_name":1,"type":"workflow","workflow_name":"P"}]"#⟩],
  single "{}" [⟨"x", r#"[{"class_name":"V","name":"X","script_name":1,"type":"durable_object_namespace"}]"#⟩],
  single "{}" [⟨"x", r#"[{"name":"X","type":"ai","extra":1}]"#⟩],
  single "{}" [⟨"x", r#"[{"name":"X","type":"version_metadata","extra":1}]"#⟩],
  single "{}" [⟨"x", r#"[{"name":"X","type":"assets","extra":1}]"#⟩],
  single "{}" [⟨"x", r#"[{"dataset":"d","name":"X","type":"analytics_engine","extra":1}]"#⟩],
  single "{}" [⟨"x", r#"[{"handler":"X","queue_name":1,"type":"queue_consumer"}]"#⟩]
].all fun s => !(known s)
#guard [
  stackOf [inert "R" "Cloudflare.Tunnel.Ingress" r#"{"tunnel_id":"t","rules":[{"hostname":"a","service":"s","extra":1}]}"#],
  stackOf [api, inert "D" "Cloudflare.Worker.Domain" r#"{"hostname":"a","worker":{"$ref":["Api","id"]}}"#]
].all fun s => !(known s)
#guard (single "{}" [⟨"x", r#"[{"name":"X","secret_name":{"$ref":["B","name"]},"store_id":{"$ref":["A","store_id"]},"type":"secrets_store_secret"}]"#⟩]).bound "Copy" == none
#guard (stackOf [entry "Copy" "Cloudflare.Worker" (some "{}") [⟨"x", r#"[{"class_name":"P","name":"X","script_name":"other","type":"workflow","workflow_name":"P"}]"#⟩], api]).mayDo "Copy" .bind (.workflow "Api" "Publish")
#guard (stackOf [entry "Copy" "Cloudflare.Worker" (some "{}") [⟨"x", r#"[{"class_name":"V","name":"X","script_name":"other","type":"durable_object_namespace"}]"#⟩], api]).mayDo "Copy" .bind (.durable "Api" "Visits")
#guard (single "{}" [⟨"x", r#"[{"handler":"X","queue_name":"jobs","type":"queue_consumer"}]"#⟩]).mayDo "Copy" .deliver (.delivery "Changes" "Copy")
#guard (stackOf [stripe, billing, entry "Script" "Cloudflare.WorkerScript" (some r#"{"resources":{"KEY":{"type":"secrets_store_secret","store_id":"s","secret_name":"stripe"}}}"#)]).readersOfSecret "STRIPE_KEY" == ["StripeKey", "Billing", "Script"]

-- A call reaches one entrypoint, and `callers` counts every way to reach a Worker.
#guard edge.binders (.calls "Api" "Notebook") == ["Api", "Gateway"]
#guard edge.binders (.service "Api") == ["Gateway"]
#guard edge.binders (.calls "Api" "Accounts") == edge.principals
#guard edge.binders (.calls "Gateway" "Notebook") == edge.principals
#guard edge.callers "Api" == ["Api", "Gateway"]
#guard edge.callers "Gateway" == []
#guard edge.callers "History" == edge.principals
#guard (stackOf [api, entry "Literal" "Cloudflare.Worker" (some "{}") [⟨"x", r#"[{"entrypoint":"Notebook","name":"X","service":"api","type":"service"}]"#⟩]]).binders (.calls "Api" "Notebook") == ["Api", "Literal"]
#guard (stackOf [api, entry "Literal" "Cloudflare.Worker" (some "{}") [⟨"x", r#"[{"entrypoint":"Notebook","name":"X","service":"api","type":"service"}]"#⟩]]).binders (.service "Api") == []
#guard !(known (stackOf [api, entry "Wrong" "Cloudflare.Worker" (some "{}") [⟨"x", r#"[{"entrypoint":"Notebook","name":"X","service":{"$ref":["Api","id"]},"type":"service"}]"#⟩]]))
#guard (stackOf [api, script, entry "Front" "Cloudflare.Worker" (some "{}") [⟨"x", r#"[{"entrypoint":"Any","name":"X","service":{"$ref":["Script","name"]},"type":"service"}]"#⟩]]).binders (.calls "Script" "Any") == ["Api", "Script", "Front"]
#guard (stackOf [api, entry "Site" "Cloudflare.WorkerScript" (some r#"{"resources":{"API":{"type":"service","service":"api","entrypoint":"Notebook"}}}"#)]).binders (.calls "Api" "Notebook") == ["Api", "Site"]
#guard (stackOf [api, entry "Site" "Cloudflare.WorkerScript" (some r#"{"resources":{"API":{"type":"service","service":"api","entrypoint":"Notebook"}}}"#)]).mayDo "Site" .bind (.worker "API" "service" ["api", "Notebook"])

-- A Worker presenting a client certificate acts with its private key.
def origin : Access := {inert "Origin" "Cloudflare.MtlsCertificate" r#"{"name":"origin","certificates":"PEM","private_key":{"$secret":"ORIGIN_KEY"}}"# with secrets := [⟨"ORIGIN_KEY", "/props/private_key"⟩]}
def presents (id target : String) : Access := entry id "Cloudflare.Worker" (some "{}")
  [⟨"origin", "[{\"certificate_id\":{\"$ref\":[\"" ++ target ++ "\",\"id\"]},\"certificate_name\":{\"$ref\":[\"" ++ target ++ "\",\"name\"]},\"name\":\"ORIGIN\",\"type\":\"mtls_certificate\"}]"⟩]
#guard known (stackOf [origin, presents "Api" "Origin"])
#guard (stackOf [origin, presents "Api" "Origin", worker "Other"]).binders (.certificate "Origin") == ["Api"]
#guard (stackOf [origin, presents "Api" "Origin", worker "Other"]).readersOfSecret "ORIGIN_KEY" == ["Origin", "Api"]
#guard (stackOf [origin, presents "Api" "Origin", lookup (inert "Copy" "Cloudflare.MtlsCertificate" r#"{"name":{"$ref":["Origin","name"]}}"#),
  presents "Spy" "Copy"]).readersOfSecret "ORIGIN_KEY" == ["Origin", "Api", "Spy"]
#guard (stackOf [origin, presents "Api" "Origin", lookup (inert "Copy" "Cloudflare.MtlsCertificate" r#"{"name":"other"}"#),
  presents "Spy" "Copy"]).readersOfSecret "ORIGIN_KEY" == ["Origin", "Api"]
#guard (stackOf [origin, entry "Any" "Cloudflare.Worker" (some "{}") [⟨"x", r#"[{"certificate_id":"0123","name":"X","type":"mtls_certificate"}]"#⟩]]).readersOfSecret "ORIGIN_KEY" == ["Origin", "Any"]
#guard !(known (stackOf [origin, entry "Bad" "Cloudflare.Worker" (some "{}") [⟨"x", r#"[{"certificate_id":1,"name":"X","type":"mtls_certificate"}]"#⟩]]))
#guard (stackOf [origin, entry "Site" "Cloudflare.WorkerScript" (some r#"{"resources":{"O":{"type":"mtls_certificate","certificate_id":"0123"}}}"#)]).binders (.certificate "Origin") == ["Site"]

-- A field that gives no reach takes any value, a rule without a hostname answers every
-- hostname, and an entrypoint named default is the HTTP handler.
#guard known (stackOf [api, inert "R" "Cloudflare.Tunnel.Ingress" r#"{"tunnel_id":"t","rules":[{"hostname":"a","service":{"$call":1}}]}"#])
#guard (stackOf [api, inert "D" "Cloudflare.Worker.Domain" r#"{"hostname":{"$call":1},"worker":{"$ref":["Api","name"]},"owner":{"$call":2}}"#]).public == ["Api"]
#guard (stackOf [api, script, custom r#"{"$ref":["Script","service"]}"#] |>.report.resources |> fun rs => stackOf (rs.map fun r =>
  if r.subject.id == "Site" then {r with subject := {r.subject with additional := some r#"{"publicHostname":{"$call":1},"zone":{"$call":2},"service":{"$ref":["Script","service"]}}"#}} else r)).public == ["Script"]
#guard (stackOf [inert "R" "Cloudflare.Tunnel.Ingress" r#"{"tunnel_id":"t","rules":[{"hostname":"","service":"s"}]}"#]).published == some [("R", "*")]
#guard (stackOf [inert "R" "Cloudflare.Tunnel.Ingress" r#"{"tunnel_id":"t","rules":[{"hostname":{"$call":1},"service":"s"}]}"#]).published == some [("R", "*")]
#guard (stackOf [api, entry "Front" "Cloudflare.Worker" (some "{}") [⟨"x", r#"[{"entrypoint":"default","name":"X","service":{"$ref":["Api","name"]},"type":"service"}]"#⟩]]).binders (.service "Api") == ["Front"]
#guard (stackOf [api, entry "Site" "Cloudflare.WorkerScript" (some r#"{"resources":{"API":{"type":"service","service":"api","entrypoint":"default"}}}"#)]).binders (.service "Api") == ["Site"]

-- A name is declared by what its Worker exports, not by what it may bind.
#guard (stackOf [api, entry "Literal" "Cloudflare.Worker" (some r#"{"entrypoints":["Notebook"]}"#) [⟨"x", r#"[{"entrypoint":"Other","name":"X","service":"third","type":"service"}]"#⟩]]).binders (.calls "Literal" "Notbook") == ["Api", "Literal"]

-- Who reads a secret is unknown when what keeps it is, and lists the services of a scope
-- once.
#guard (stackOf [keeps r#"{"scopes":{"$call":1}}"#, reads "Api" "Stripe"]).readersOfSecret "STRIPE_KEY" == none
#guard (stackOf [keeps r#"{"scopes":["workers","ai_gateway"]}"#,
  {inert "Other" "Cloudflare.SecretsStore.ManagedSecret" r#"{"scopes":["ai_gateway"]}"# with secrets := [⟨"STRIPE_KEY", "/props/value"⟩]},
  reads "Api" "Stripe"]).readersOfSecret "STRIPE_KEY" == ["Stripe", "Other", "Api", "ai_gateway"]
#guard (stackOf [keeps r#"{"scopes":["ai_gateway"]}"#,
  {inert "Other" "Cloudflare.SecretsStore.ManagedSecret" r#"{"scopes":{"$call":1}}"# with secrets := [⟨"STRIPE_KEY", "/props/value"⟩]}]).readersOfSecret "STRIPE_KEY" == none
#guard Target.ai == .bound "ai" []

-- https://developers.cloudflare.com/workers/observability/logs/tail-workers/
def watch : Access := entry "Watch" "Cloudflare.Worker" (some r#"{"events":["tail"]}"#)
def tailed (id consumer : String) : Access := entry id "Cloudflare.Worker" (some "{}")
  [⟨"@tail", "[{\"service\":" ++ consumer ++ ",\"type\":\"tail_consumer\"}]"⟩]
def watched : Stack := stackOf [watch, tailed "Web" r#"{"$ref":["Watch","name"]}"#, api]
#guard known watched
#guard watched.watchers "Web" == ["Watch"]
#guard watched.watchers "Watch" == []
#guard watched.watchers "Api" == []
#guard watched.watchers "Wbe" == watched.principals
#guard watched.callers "Watch" == []
#guard watched.bindsExactly "Web" []
#guard (stackOf ([watch, tailed "Web" r#"{"$ref":["Watch","name"]}"#] ++ data)).watchers "History" ==
  (stackOf ([watch, tailed "Web" r#"{"$ref":["Watch","name"]}"#] ++ data)).principals
#guard (stackOf [watch, tailed "Web" r#""by-hand""#]).watchers "Web" == ["Watch", "Web"]
#guard (stackOf [watch, tailed "Web" "{\"$call\":1}"]).watchers "Web" == ["Watch", "Web"]
#guard !(known (stackOf [watch, tailed "Web" r#"{"$ref":["Watch","id"]}"#]))
#guard !(known (stackOf [tailed "Web" r#"{"$ref":["Changes","name"]}"#, inert "Changes" "Cloudflare.Queue"]))
#guard (stackOf [watch, lookup (entry "Copy" "Cloudflare.WorkerScript" (some "{}")),
  tailed "Web" r#"{"$ref":["Copy","name"]}"#]).watchers "Web" == ["Watch", "Copy", "Web"]
#guard (stackOf [watch, lookup (entry "Copy" "Cloudflare.WorkerScript" (some "{}")),
  tailed "Web" r#"{"$ref":["Watch","name"]}"#]).watchers "Web" == ["Watch", "Copy"]
#guard !(known (stackOf [entry "Web" "Cloudflare.Worker" (some r#"{"events":["telepathy"]}"#)]))

def renders : Stack := stackOf [entry "Web" "Cloudflare.Worker" (some "{}")
  [⟨"a", r#"[{"name":"BROWSER","type":"browser"}]"#⟩, ⟨"b", r#"[{"name":"IMAGES","type":"images"}]"#⟩,
   ⟨"c", r#"[{"name":"LOADER","type":"worker_loader"}]"#⟩, ⟨"d", r#"[{"name":"MEDIA","type":"media"}]"#⟩],
  entry "Site" "Cloudflare.WorkerScript" (some r#"{"resources":{"B":{"type":"browser"},"I":{"type":"images"}}}"#)]
#guard known renders
#guard renders.bindsExactly "Web" [.browser, .images, .loader, .media]
#guard renders.binders .browser == ["Web", "Site"]
#guard renders.binders .images == ["Web", "Site"]
#guard renders.binders .loader == ["Web"]
#guard renders.binders .media == ["Web"]
#guard renders.mayDo "Site" .bind (.worker "B" "browser" [])
#guard !(known (stackOf [entry "Web" "Cloudflare.Worker" (some "{}") [⟨"a", r#"[{"name":"BROWSER","type":"browser","remote":true}]"#⟩]]))

end Workers
