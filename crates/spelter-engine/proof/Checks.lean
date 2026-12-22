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
