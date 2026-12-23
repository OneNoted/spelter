use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use spelter::prelude::*;
use spelter::{App, Bindings, MemoryState, Options, Plan, Secret};
use spelter_aws::{Aws, bedrock, lambda, s3, sqs};
use spelter_cloudflare::Cloudflare;
use spelter_cloudflare::simulator::{self, ACCOUNT, Account};
use spelter_cloudflare::worker::{Request, Response, Worker};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

spelter::declare! {
    pub Photos: s3::Bucket = s3::Bucket::new("Photos").name("photos");
    pub Jobs: sqs::Queue<String> = sqs::Queue::new("Jobs");
    pub Claude: bedrock::Model = bedrock::Model::new("Claude", "anthropic.claude-haiku-5-5");
    pub Fast: bedrock::Model = bedrock::Model::new("Fast", "anthropic.claude-haiku-5-5").through("global");
    pub Old: s3::Bucket = s3::Bucket::new("Old").name("archive");
    pub Archive: s3::Bucket = s3::Bucket::new("Archive").name("archive");
    pub Other: s3::Bucket = s3::Bucket::new("Other").name("other");
}

#[derive(Default)]
struct Role {
    trust: String,
    tags: Vec<(String, String)>,
    policies: BTreeMap<String, String>,
    attached: Vec<String>,
}

#[derive(Default)]
struct Amazon {
    issuers: BTreeMap<String, Vec<String>>,
    raced: bool,
    roles: BTreeMap<String, Role>,
    buckets: BTreeMap<String, String>,
    writes: Vec<String>,
    may_not_list: bool,
    answers_in: Vec<&'static str>,
}

const TRUST: &str = "arn:aws:iam::123456789012:oidc-provider/oidc.cloudflare.com/accounts/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/federated";

const PROFILE: &str =
    "arn:aws:bedrock:eu-north-1:123456789012:inference-profile/eu.anthropic.claude-haiku-5-5";

fn model(region: &str) -> String {
    format!("arn:aws:bedrock:{region}::foundation-model/anthropic.claude-haiku-5-5")
}

fn xml(action: &str, inside: &str) -> ResponseTemplate {
    let body =
        format!("<{action}Response><{action}Result>{inside}</{action}Result></{action}Response>");
    ResponseTemplate::new(200).set_body_raw(body, "text/xml")
}

fn refused(status: u16, code: &str) -> ResponseTemplate {
    let body = format!(
        "<ErrorResponse><Error><Code>{code}</Code><Message>{code}</Message></Error></ErrorResponse>"
    );
    ResponseTemplate::new(status).set_body_raw(body, "text/xml")
}

fn encoded(text: &str) -> String {
    text.bytes().map(|byte| format!("%{byte:02X}")).collect()
}

impl Amazon {
    fn respond(&mut self, request: &wiremock::Request) -> ResponseTemplate {
        let body = String::from_utf8_lossy(&request.body).into_owned();
        let mut form = request.url.clone();
        form.set_query(Some(&body));
        let form: BTreeMap<String, String> = form.query_pairs().into_owned().collect();
        let get = |name: &str| form.get(name).cloned().unwrap_or_default();
        match form.get("Action") {
            Some(action) => self.iam(action, &get),
            None if request.url.path().contains("anthropic") => self.model(request.url.path()),
            None if request.url.path() == "/inference-profiles" => self.profiles(),
            None => self.s3(request, body),
        }
    }

    fn model(&self, path: &str) -> ResponseTemplate {
        assert!(path.ends_with("/anthropic.claude-haiku-5-5"), "{path}");
        ResponseTemplate::new(200).set_body_json(json!({
            "modelDetails": {
                "modelArn": model("eu-north-1"),
                "inferenceTypesSupported": ["INFERENCE_PROFILE"],
            },
            "agreementAvailability": {"status": "NOT_AVAILABLE"},
        }))
    }

    fn profiles(&self) -> ResponseTemplate {
        let models = self
            .answers_in
            .iter()
            .map(|region| json!({"modelArn": model(region)}));
        let models: Vec<Value> = models.collect();
        ResponseTemplate::new(200).set_body_json(json!({"inferenceProfileSummaries": [{
            "inferenceProfileId": PROFILE.rsplit('/').next(),
            "inferenceProfileArn": PROFILE,
            "models": models,
        }]}))
    }

    fn iam(&mut self, action: &str, get: &dyn Fn(&str) -> String) -> ResponseTemplate {
        let missing = || refused(404, "NoSuchEntity");
        let (role, policy) = (get("RoleName"), get("PolicyName"));
        if !action.starts_with("Get") && !action.starts_with("List") {
            self.writes.push(action.to_owned());
        }
        match action {
            "GetCallerIdentity" => xml(
                action,
                "<Arn>arn:aws:iam::123456789012:user/test</Arn><UserId>AIDA</UserId><Account>123456789012</Account>",
            ),
            "GetOpenIDConnectProvider" => {
                match self.issuers.get(&get("OpenIDConnectProviderArn")) {
                    Some(audiences) => {
                        let audiences = audiences.iter().map(|a| format!("<member>{a}</member>"));
                        let audiences = String::from_iter(audiences);
                        xml(action, &format!("<ClientIDList>{audiences}</ClientIDList>"))
                    }
                    None => missing(),
                }
            }
            "CreateOpenIDConnectProvider" => {
                let arn =
                    get("Url").replace("https://", "arn:aws:iam::123456789012:oidc-provider/");
                let audiences = vec![get("ClientIDList.member.1")];
                self.issuers.insert(arn.clone(), audiences);
                if self.raced {
                    return refused(409, "EntityAlreadyExists");
                }
                xml(
                    action,
                    &format!("<OpenIDConnectProviderArn>{arn}</OpenIDConnectProviderArn>"),
                )
            }
            "CreateRole" => {
                let tag = |n: usize| {
                    let (key, value) = (
                        get(&format!("Tags.member.{n}.Key")),
                        get(&format!("Tags.member.{n}.Value")),
                    );
                    (!key.is_empty()).then_some((key, value))
                };
                let made = Role {
                    trust: get("AssumeRolePolicyDocument"),
                    tags: (1..).map_while(tag).collect(),
                    ..Role::default()
                };
                let shown = shown(&role, &made);
                self.roles.insert(role, made);
                xml(action, &shown)
            }
            "GetRole" => match self.roles.get(&role) {
                Some(found) => xml(action, &shown(&role, found)),
                None => missing(),
            },
            "DeleteRole" => match self.roles.get(&role) {
                Some(found) if !found.policies.is_empty() || !found.attached.is_empty() => {
                    refused(409, "DeleteConflict")
                }
                Some(_) => {
                    self.roles.remove(&role);
                    xml(action, "")
                }
                None => missing(),
            },
            _ => {
                let Some(found) = self.roles.get_mut(&role) else {
                    return missing();
                };
                match action {
                    "ListRolePolicies" | "ListAttachedRolePolicies" if self.may_not_list => {
                        refused(403, "AccessDenied")
                    }
                    "ListRolePolicies" => {
                        let names = found.policies.keys();
                        let names = names.map(|name| format!("<member>{name}</member>"));
                        let names = String::from_iter(names);
                        xml(
                            action,
                            &format!(
                                "<PolicyNames>{names}</PolicyNames><IsTruncated>false</IsTruncated>"
                            ),
                        )
                    }
                    "ListAttachedRolePolicies" => {
                        let from = get("Marker").parse().unwrap_or(0);
                        let arn = found.attached.get(from);
                        let arn = arn.map(|arn| format!("<member><PolicyName>p</PolicyName><PolicyArn>{arn}</PolicyArn></member>"));
                        let arn = arn.unwrap_or_default();
                        let next = from + 1;
                        let more = match next < found.attached.len() {
                            true => {
                                format!("<IsTruncated>true</IsTruncated><Marker>{next}</Marker>")
                            }
                            false => "<IsTruncated>false</IsTruncated>".to_owned(),
                        };
                        xml(
                            action,
                            &format!("<AttachedPolicies>{arn}</AttachedPolicies>{more}"),
                        )
                    }
                    "PutRolePolicy" => {
                        found.policies.insert(policy, get("PolicyDocument"));
                        xml(action, "")
                    }
                    "GetRolePolicy" => match found.policies.get(&policy) {
                        Some(document) => xml(
                            action,
                            &format!(
                                "<RoleName>{role}</RoleName><PolicyName>{policy}</PolicyName><PolicyDocument>{}</PolicyDocument>",
                                encoded(document)
                            ),
                        ),
                        None => missing(),
                    },
                    "DeleteRolePolicy" => match found.policies.remove(&policy) {
                        Some(_) => xml(action, ""),
                        None => missing(),
                    },
                    other => panic!("IAM was asked to {other}"),
                }
            }
        }
    }

    fn s3(&mut self, request: &wiremock::Request, body: String) -> ResponseTemplate {
        let name = request.url.path().trim_matches('/').to_owned();
        let there = self.buckets.get(&name);
        match (request.method.as_str(), there) {
            ("PUT", _) => {
                self.buckets.insert(name, body);
                ResponseTemplate::new(200)
            }
            (_, None) => refused(404, "NoSuchBucket"),
            ("HEAD", _) => ResponseTemplate::new(200),
            ("DELETE", _) => {
                self.buckets.remove(&name);
                ResponseTemplate::new(204)
            }
            (_, Some(body)) => {
                let tags = body.split("<Tag>").skip(1).map(|tag| {
                    let tag = tag.split("</Tag>").next().unwrap_or_default();
                    format!("<Tag>{tag}</Tag>")
                });
                let tags = String::from_iter(tags);
                let body = format!("<Tagging><TagSet>{tags}</TagSet></Tagging>");
                ResponseTemplate::new(200).set_body_raw(body, "text/xml")
            }
        }
    }
}

fn shown(name: &str, role: &Role) -> String {
    let tags = role
        .tags
        .iter()
        .map(|(key, value)| format!("<member><Key>{key}</Key><Value>{value}</Value></member>"));
    format!(
        "<Role><Path>/</Path><RoleName>{name}</RoleName><RoleId>AROA</RoleId><Arn>arn:aws:iam::123456789012:role/{name}</Arn><CreateDate>2026-12-23T00:00:00Z</CreateDate><AssumeRolePolicyDocument>{}</AssumeRolePolicyDocument><Tags>{}</Tags></Role>",
        encoded(&role.trust),
        String::from_iter(tags)
    )
}

#[derive(Bindings)]
#[allow(dead_code)]
struct Reads {
    photos: s3::GetObject<Photos>,
}

#[derive(Bindings)]
#[allow(dead_code)]
struct Writes {
    photos: s3::PutObject<Photos>,
}

#[derive(Bindings)]
#[allow(dead_code)]
struct Both {
    photos: s3::GetObject<Photos>,
    again: s3::GetObject<Photos>,
    uploads: s3::PutObject<Photos>,
}

#[derive(Bindings)]
#[allow(dead_code)]
struct Asks {
    photos: s3::GetObject<Photos>,
    uploads: s3::PutObject<Photos>,
    claude: bedrock::Converse<Claude>,
}

async fn answer<B>(_: &B, _: Request) -> Result<Response> {
    Ok(Response::ok(""))
}

struct Project {
    cloudflare: MockServer,
    account: Arc<Mutex<Account>>,
    _amazon: MockServer,
    amazon: Arc<Mutex<Amazon>>,
    aws: Aws,
    state: MemoryState,
}

fn stage(name: &str) -> Options {
    Options::stage(name)
}

impl Project {
    async fn new() -> Self {
        let (cloudflare, account) = simulator::account().await;
        let server = MockServer::start().await;
        let amazon = Arc::new(Mutex::new(Amazon::default()));
        let answers = amazon.clone();
        Mock::given(any())
            .respond_with(move |request: &wiremock::Request| {
                answers.lock().unwrap().respond(request)
            })
            .mount(&server)
            .await;
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region("eu-north-1")
            .endpoint_url(server.uri())
            .credentials_provider(aws_credential_types::Credentials::for_tests())
            .load()
            .await;
        Project {
            cloudflare,
            account,
            _amazon: server,
            amazon,
            aws: Aws::from_config(config),
            state: MemoryState::new(),
        }
    }

    fn app<F, Fut>(&self, program: F) -> App
    where
        F: Fn(Scope) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        Stack::new("shop")
            .state_key(Secret::new([7; 32]))
            .provide(self.aws.clone())
            .provide(Cloudflare::mock(self.cloudflare.uri()).account(ACCOUNT))
            .state(self.state.clone())
            .program(program)
    }

    fn api<B: Bindings<Worker> + Send + Sync>(&self) -> App {
        self.app(|cx| async move {
            cx.add(Photos);
            cx.add(Worker::new("Api").handler(answer::<B>));
            Ok(())
        })
    }

    fn asking(&self) -> App {
        self.app(|cx| async move {
            cx.add(Photos);
            cx.lookup(Claude);
            cx.add(Worker::new("Api").handler(answer::<Asks>));
            Ok(())
        })
    }

    async fn plan<B: Bindings<Worker> + Send + Sync>(&self) -> Plan {
        let options = stage("prod");
        let app = self.api::<B>();
        simulator::prebuilt::<B, _>(app.plan(&options))
            .await
            .unwrap()
    }

    async fn deploy<B: Bindings<Worker> + Send + Sync>(&self) -> Result<()> {
        let options = stage("prod");
        let app = self.api::<B>();
        simulator::prebuilt::<B, _>(app.deploy(&options))
            .await
            .map(drop)
    }

    fn amazon(&self) -> MutexGuard<'_, Amazon> {
        self.amazon.lock().unwrap()
    }

    fn account(&self) -> MutexGuard<'_, Account> {
        self.account.lock().unwrap()
    }

    fn worker(&self) -> (String, Vec<Value>) {
        let account = self.account();
        let [script] = Vec::from_iter(account.scripts.values())[..] else {
            panic!("expected one Worker, found {:?}", account.scripts.keys());
        };
        let bindings = script.metadata["bindings"].as_array().into_iter().flatten();
        let federated = |b: &&Value| b["type"] == "federated_credential";
        (
            script.id.clone(),
            bindings.filter(federated).cloned().collect(),
        )
    }

    fn role(&self) -> (String, Value, Vec<Value>) {
        let amazon = self.amazon();
        let [(name, role)] = Vec::from_iter(&amazon.roles)[..] else {
            panic!("expected one role, found {:?}", amazon.roles.keys());
        };
        let read = |text: &String| serde_json::from_str(text).unwrap();
        let policies = role.policies.values().map(read).collect();
        (name.clone(), read(&role.trust), policies)
    }
}

fn trusts(id: &str) -> Value {
    let issuer = TRUST.split_once(":oidc-provider/").unwrap().1;
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": {"Federated": TRUST},
            "Action": "sts:AssumeRoleWithWebIdentity",
            "Condition": {
                "StringEquals": {
                    format!("{issuer}:aud"): "sts.amazonaws.com",
                    format!("{issuer}:sub"): format!("worker:{id}"),
                },
                "Bool": {"sts:RoleAuthorizedByIdp": "true"},
            },
        }],
    })
}

fn allows(action: &str, resource: &str) -> Value {
    json!({"Effect": "Allow", "Action": [action], "Resource": [resource]})
}

fn reads() -> Value {
    json!({"Version": "2012-10-17", "Statement": [
        allows("s3:GetObject", "arn:aws:s3:::photos/*"),
        allows("s3:ListBucket", "arn:aws:s3:::photos"),
    ]})
}

fn writes() -> Value {
    json!({"Version": "2012-10-17", "Statement": [allows("s3:PutObject", "arn:aws:s3:::photos/*")]})
}

#[tokio::test]
async fn a_worker_gets_a_role_that_only_it_can_take_before_its_code() {
    let project = Project::new().await;
    let said = project.plan::<Both>().await.render(false);
    assert!(
        said.contains("Lets this AWS account take what Cloudflare signs"),
        "{said}"
    );
    assert!(project.amazon().writes.is_empty());

    project.account().refuse_uploads = true;
    project.deploy::<Both>().await.unwrap_err();
    let (id, bindings) = project.worker();
    assert!(bindings.is_empty());
    let (name, trust, policies) = project.role();
    assert_eq!(trust, trusts(&id));
    assert_eq!(policies, [reads(), writes()]);
    assert_eq!(project.amazon().issuers[TRUST], ["sts.amazonaws.com"]);

    project.account().refuse_uploads = false;
    project.deploy::<Both>().await.unwrap();
    let arn = format!("arn:aws:iam::123456789012:role/{name}");
    let binding = json!({"type": "federated_credential", "name": "AWS", "provider": "aws", "role_arn": arn, "region": "eu-north-1"});
    assert_eq!(project.worker(), (id, vec![binding]));
    for (name, text) in [("AWS_REGION", "eu-north-1"), ("PHOTOS_BUCKET", "photos")] {
        let account = project.account();
        let script = account.scripts.values().next().unwrap();
        let bindings = script.metadata["bindings"].as_array().unwrap();
        let found = bindings.iter().find(|binding| binding["name"] == name);
        let wanted = json!({"type": "plain_text", "name": name, "text": text});
        assert_eq!(found, Some(&wanted));
    }
    assert_eq!(project.role().0, name);
    let again = project.plan::<Both>().await;
    assert!(again.is_noop(), "{}", again.render(false));
}

#[tokio::test]
async fn a_worker_may_do_exactly_what_a_function_with_the_same_fields_may() {
    #[derive(Bindings)]
    #[allow(dead_code)]
    struct Everything {
        get: s3::GetObject<Photos>,
        old: s3::GetObjectVersion<Photos>,
        put: s3::PutObject<Photos>,
        delete: s3::DeleteObject<Photos>,
        list: s3::ListObjects<Photos>,
        send: sqs::Send<Jobs>,
        call: lambda::Invoke<Callee>,
        ask: bedrock::Converse<Claude>,
    }
    async fn called(_: &(), _: String) -> Result<String> {
        Ok(String::new())
    }
    spelter::declare! {
        pub Callee: lambda::Function<(), String, String> = lambda::Function::new("Callee").handler(called);
    }
    async fn invoked(_: &Everything, _: String) -> Result<String> {
        Ok(String::new())
    }
    let project = Project::new().await;
    let app = project.app(|cx| async move {
        cx.add(Photos);
        cx.add(Jobs);
        cx.lookup(Claude);
        cx.add(Callee);
        cx.add(lambda::Function::new("Function").handler(invoked));
        cx.add(Worker::new("Api").handler(answer::<Everything>));
        Ok(())
    });
    let options = stage("prod");
    let document = simulator::prebuilt::<Everything, _>(app.document(&options));
    let document = document.await.unwrap();
    let find = |id: &str| {
        let resource = document.resources.iter().find(|r| r.id == id).unwrap();
        &resource.inputs
    };
    let allow = |id: &str, field: &str| {
        let allow = serde_json::to_value(&find(id).given[field].allow).unwrap();
        allow.as_array().unwrap().clone()
    };
    for field in ["get", "old", "put", "delete", "list", "send", "call", "ask"] {
        let asked = allow("Function", field);
        let given = allow("Api", field);
        let after = given
            .iter()
            .find_map(|allow| allow["after"]["$ref"][0].as_str());
        let policy = after.unwrap();
        let policy = serde_json::to_value(&find(policy).props).unwrap();
        assert_eq!(policy["statements"], json!(asked), "{field}");
    }
}

#[tokio::test]
async fn a_field_that_changes_has_its_new_policy_before_the_upload_and_loses_the_old_after() {
    let project = Project::new().await;
    project.deploy::<Reads>().await.unwrap();
    let (name, ..) = project.role();
    project.account().refuse_uploads = true;
    project.deploy::<Writes>().await.unwrap_err();
    assert_eq!(project.role().2, [reads(), writes()]);
    project.account().refuse_uploads = false;
    project.deploy::<Writes>().await.unwrap();
    let (same, _, policies) = project.role();
    assert_eq!((same, policies), (name, vec![writes()]));
    project.deploy::<()>().await.unwrap();
    assert!(project.amazon().roles.is_empty());
    assert_eq!(project.worker().1, [] as [Value; 0]);
}

#[tokio::test]
async fn a_worker_with_a_new_id_gets_a_new_role() {
    let project = Project::new().await;
    project.deploy::<Reads>().await.unwrap();
    let (old, ..) = project.role();
    let (id, _) = project.worker();
    project.account().scripts.clear();
    let again = Options {
        force: true,
        ..stage("prod")
    };
    let app = project.api::<Reads>();
    project.account().refuse_uploads = true;
    let stopped = simulator::prebuilt::<Reads, _>(app.deploy(&again)).await;
    stopped.map(drop).unwrap_err();
    assert_eq!(project.amazon().roles.len(), 2);
    project.account().refuse_uploads = false;
    project.deploy::<Reads>().await.unwrap();
    let (name, trust, policies) = project.role();
    let (new, bindings) = project.worker();
    assert_ne!((&name, &new), (&old, &id));
    assert_eq!((trust, policies), (trusts(&new), vec![reads()]));
    assert!(bindings[0]["role_arn"].as_str().unwrap().ends_with(&name));
}

#[tokio::test]
async fn what_somebody_changed_in_aws_is_put_right() {
    let project = Project::new().await;
    project.deploy::<Reads>().await.unwrap();
    let (name, ..) = project.role();
    let policy = project.amazon().roles[&name]
        .policies
        .keys()
        .next()
        .unwrap()
        .clone();
    let everything = json!({"Version": "2012-10-17", "Statement": [allows("*", "*")]}).to_string();
    let widen = |amazon: &mut Amazon| {
        let role = amazon.roles.get_mut(&name).unwrap();
        role.policies.insert(policy.clone(), everything.clone());
    };
    widen(&mut project.amazon());
    project.deploy::<Reads>().await.unwrap();
    assert_eq!(project.role().2, [reads()]);

    project.amazon().roles.get_mut(&name).unwrap().trust = everything;
    let said = project.plan::<Reads>().await.render(false);
    assert!(
        said.contains("Somebody changed whom this role trusts"),
        "{said}"
    );
    project.deploy::<Reads>().await.unwrap();
    let (new, trust, _) = project.role();
    assert_ne!(new, name);
    assert_eq!(trust, trusts(&project.worker().0));

    project.amazon().issuers.clear();
    project.deploy::<Reads>().await.unwrap();
    assert_eq!(project.amazon().issuers.len(), 1);
    assert_eq!(project.role().0, new);
}

#[tokio::test]
async fn every_stage_shares_the_issuer_and_none_deletes_it() {
    spelter::declare! {
        pub Shared: s3::Bucket = s3::Bucket::new("Shared");
    }
    #[derive(Bindings)]
    #[allow(dead_code)]
    struct Sharing {
        files: s3::GetObject<Shared>,
    }
    let project = Project::new().await;
    project.amazon().raced = true;
    let app = project.app(|cx| async move {
        cx.add(Shared);
        cx.add(Worker::new("Api").handler(answer::<Sharing>));
        Ok(())
    });
    let other = stage("test");
    for stage in [&stage("prod"), &other] {
        let deploy = app.deploy(stage);
        simulator::prebuilt::<Sharing, _>(deploy).await.unwrap();
    }
    let issuers = |amazon: &Amazon| {
        amazon
            .writes
            .iter()
            .filter(|w| w.contains("OpenID"))
            .count()
    };
    assert_eq!(issuers(&project.amazon()), 1);
    assert_eq!(project.amazon().roles.len(), 2);

    let empty = project.app(|_| async { Ok(()) });
    let said = empty.plan(&other).await.unwrap().render(false);
    let issuer = TRUST.split_once(":oidc-provider/").unwrap().1;
    let kept = said.split("- ApiIssuer").nth(1).unwrap();
    assert!(kept.starts_with(" (AWS.Worker.Issuer) retained"), "{said}");
    assert!(
        kept.contains(&format!("target \"{issuer} for ApiIssuer\"")),
        "{said}"
    );
    empty.deploy(&other).await.unwrap();
    empty.deploy(&stage("prod")).await.unwrap();
    assert!(project.amazon().roles.is_empty());
    assert!(project.account().scripts.is_empty());
    assert_eq!(project.amazon().issuers.len(), 1);
}

#[tokio::test]
async fn a_worker_may_ask_a_model_wherever_its_profile_answers() {
    let project = Project::new().await;
    project.amazon().answers_in = vec!["eu-north-1", "eu-west-1"];
    let app = project.asking();
    let options = stage("prod");
    let said = simulator::prebuilt::<Asks, _>(app.plan(&options)).await;
    let said = said.unwrap().render(false);
    assert!(said.contains("answered in eu-north-1, eu-west-1"), "{said}");
    assert!(said.contains("nobody has accepted the terms"), "{said}");
    let deploy = || simulator::prebuilt::<Asks, _>(app.deploy(&options));
    deploy().await.unwrap();
    let asks = |regions: &[&str]| {
        let mut arns: Vec<String> = regions.iter().map(|region| model(region)).collect();
        arns.push(PROFILE.to_owned());
        arns.sort();
        json!({"Version": "2012-10-17", "Statement": [{
            "Effect": "Allow",
            "Action": ["bedrock:InvokeModel", "bedrock:InvokeModelWithResponseStream"],
            "Resource": arns,
        }]})
    };
    let written = asks(&["eu-north-1", "eu-west-1"]);
    assert!(
        project.role().2.contains(&written),
        "{:?}",
        project.role().2
    );
    let script = project
        .account()
        .scripts
        .values()
        .next()
        .unwrap()
        .metadata
        .clone();
    let bindings = script["bindings"].as_array().unwrap();
    let id = PROFILE.rsplit('/').next();
    let wanted = json!({"type": "plain_text", "name": "CLAUDE_MODEL", "text": id});
    assert!(bindings.contains(&wanted), "{bindings:?}");
    let again = simulator::prebuilt::<Asks, _>(app.plan(&options)).await;
    assert!(again.unwrap().is_noop());

    project.amazon().answers_in.push("eu-west-3");
    deploy().await.unwrap();
    let written = asks(&["eu-north-1", "eu-west-1", "eu-west-3"]);
    assert!(
        project.role().2.contains(&written),
        "{:?}",
        project.role().2
    );
}

#[tokio::test]
async fn an_issuer_that_does_not_take_the_audience_is_left_alone() {
    let project = Project::new().await;
    project
        .amazon()
        .issuers
        .insert(TRUST.to_owned(), vec!["other".to_owned()]);
    let refused = project.deploy::<Reads>().await.unwrap_err().to_string();
    assert!(
        refused.contains("aws iam add-client-id-to-open-id-connect-provider"),
        "{refused}"
    );
    assert!(project.amazon().writes.is_empty());
    assert!(project.account().scripts.is_empty());
}

const POLICY: &str = r#"import Spelter
open Spelter

theorem nothing_is_unknown :
    stack.grants.all (fun g => match g.statement with | .unknown .. => false | _ => true) = true := by decide

theorem only_the_api_writes_photos :
    stack.holders .putObject (.objects "Photos") = ["Api"] := by decide

theorem nobody_deletes_photos :
    stack.holders .deleteObject (.objects "Photos") = [] := by decide

theorem only_the_api_asks_claude :
    stack.holders .converse (.resource "Claude") = ["Api"] := by decide

theorem the_api_binds_only_its_role : stack.bindsExactly "Api" [.awsRole "ApiRole"] := by decide
"#;

#[tokio::test]
#[ignore = "runs Lean. Use scripts/check proof"]
async fn a_policy_file_holds_a_worker_to_what_is_written_to_aws() {
    let project = Project::new().await;
    let app = project.asking();
    let graph = app.graph(&stage("prod")).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("spelter.lean");
    std::fs::write(&file, POLICY).unwrap();
    let mut permissions = graph.permissions();
    let check = |permissions: &spelter::Permissions| {
        permissions.check_theorems_with(&file, |_| "install Lean".to_owned())
    };
    let report = check(&permissions).unwrap();
    assert!(!report.contains("may do anything"), "{report}");

    let written = permissions.resources.get_mut("ApiPutObjectPhotos").unwrap();
    let access = &mut written.access.additional.as_mut().unwrap()["statements"];
    access[0]["actions"] = json!(["s3:PutObject", "s3:DeleteObject"]);
    let refused = check(&permissions).unwrap_err().to_string();
    assert!(refused.contains("nobody_deletes_photos"), "{refused}");
    assert!(!refused.contains("only_the_api_writes_photos"), "{refused}");

    let written = permissions.resources.get_mut("ApiGetObjectPhotos").unwrap();
    let access = &mut written.access.additional.as_mut().unwrap()["statements"];
    access[0]["actions"] = json!(["s3:GetObject", "iam:PassRole"]);
    let written = permissions.resources.get_mut("ApiPutObjectPhotos").unwrap();
    let access = &mut written.access.additional.as_mut().unwrap()["statements"];
    access[0]["actions"] = json!(["s3:PutObject"]);
    let refused = check(&permissions).unwrap_err().to_string();
    assert!(refused.contains("nobody_deletes_photos"), "{refused}");
}

#[tokio::test]
#[ignore = "runs Lean. Use scripts/check proof"]
async fn an_object_looked_up_under_two_ids_is_one_to_a_policy_file() {
    #[derive(Bindings)]
    #[allow(dead_code)]
    struct Quick {
        fast: bedrock::Converse<Fast>,
        old: s3::GetObject<Old>,
    }
    let project = Project::new().await;
    let app = project.app(|cx| async move {
        cx.lookup(Claude);
        cx.lookup(Fast);
        cx.lookup(Old);
        cx.lookup(Archive);
        cx.lookup(Other);
        cx.add(Worker::new("Quick").handler(answer::<Quick>));
        Ok(())
    });
    let graph = app.graph(&stage("prod")).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("spelter.lean");
    let policy = r#"import Spelter
open Spelter

theorem quick_asks_claude :
    stack.holders .converse (.resource "Claude") = ["Quick"] := by decide

theorem quick_reads_the_archive :
    stack.holders .getObject (.objects "Archive") = ["Quick"] := by decide

theorem nobody_reads_another : stack.holders .getObject (.objects "Other") = [] := by decide
"#;
    std::fs::write(&file, policy).unwrap();
    let checked = graph
        .permissions()
        .check_theorems_with(&file, |_| "install Lean".to_owned());
    let report = checked.unwrap();
    assert!(!report.contains("may do anything"), "{report}");
}

#[tokio::test]
async fn each_worker_has_its_own_role() {
    let project = Project::new().await;
    let app = project.app(|cx| async move {
        cx.add(Photos);
        cx.add(Worker::new("Api").handler(answer::<Reads>));
        cx.scope("admin")
            .add(Worker::new("Api").handler(answer::<Reads>));
        Ok(())
    });
    let prod = stage("prod");
    simulator::prebuilt::<Reads, _>(app.deploy(&prod))
        .await
        .unwrap();
    let (amazon, account) = (project.amazon(), project.account());
    assert_eq!((amazon.roles.len(), account.scripts.len()), (2, 2));
    for script in account.scripts.values() {
        let binding = script.metadata["bindings"].as_array().unwrap();
        let role = binding.iter().find_map(|b| b["role_arn"].as_str()).unwrap();
        let role = &amazon.roles[role.rsplit('/').next().unwrap()];
        let trust: Value = serde_json::from_str(&role.trust).unwrap();
        assert_eq!(trust, trusts(&script.id));
    }
}

const ADMIN: &str = "arn:aws:iam::aws:policy/AdministratorAccess";
const AUDIT: &str = "arn:aws:iam::123456789012:policy/audit";

fn add_by_hand(role: &mut Role) {
    role.policies.insert("mine".to_owned(), "{}".to_owned());
    role.attached = vec![ADMIN.to_owned(), AUDIT.to_owned()];
}

#[tokio::test]
async fn policies_added_by_hand_are_named_and_never_removed() {
    let project = Project::new().await;
    project.deploy::<Both>().await.unwrap();
    let (name, ..) = project.role();
    add_by_hand(project.amazon().roles.get_mut(&name).unwrap());
    let plan = project.plan::<Both>().await;
    assert!(plan.is_noop(), "{plan}");
    let said = [
        format!(
            "! ApiRole: The inline policy mine is on role {name}, and Spelter did not write it. Spelter leaves it as it is. To undo it: `aws iam delete-role-policy --role-name {name} --policy-name mine`"
        ),
        format!(
            "! ApiRole: The managed policy {AUDIT} is attached to role {name}, and Spelter did not attach it. Spelter leaves it as it is. To undo it: `aws iam detach-role-policy --role-name {name} --policy-arn {AUDIT}`"
        ),
        format!("! ApiRole: The managed policy {ADMIN} is attached to role {name}"),
    ];
    for said in &said {
        assert!(plan.render(false).contains(said), "{plan}");
    }
    assert_eq!(plan.by_hand["ApiRole"].len(), 3);
    let app = project.api::<Both>();
    let report = app.drift(&stage("prod")).await.unwrap();
    assert_eq!((report.exit_code(), report.repairs()), (2, false));
    assert_eq!(report.by_hand["ApiRole"], plan.by_hand["ApiRole"]);

    let writes = project.amazon().writes.len();
    let force = Options {
        force: true,
        ..stage("prod")
    };
    simulator::prebuilt::<Both, _>(app.deploy(&force))
        .await
        .unwrap();
    let empty = project.app(|_| async { Ok(()) });
    let refused = empty
        .deploy(&stage("prod"))
        .await
        .map(drop)
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("ApiRole: The inline policy mine is on role"),
        "{refused}"
    );
    assert!(refused.contains("aws iam detach-role-policy"), "{refused}");
    let removed = project.amazon().writes[writes..]
        .iter()
        .filter(|w| w.starts_with("De"))
        .count();
    assert_eq!(removed, 0);
    assert_eq!(project.account().scripts.len(), 1);
    assert_eq!(project.role().2.len(), 3);

    {
        let mut amazon = project.amazon();
        let role = amazon.roles.get_mut(&name).unwrap();
        role.policies.remove("mine");
        role.attached.clear();
    }
    empty.deploy(&stage("prod")).await.unwrap();
    assert!(project.amazon().roles.is_empty());
}

#[tokio::test]
async fn an_identity_that_may_not_list_policies_can_plan_and_says_so() {
    let project = Project::new().await;
    project.deploy::<Reads>().await.unwrap();
    project.amazon().may_not_list = true;
    let plan = project.plan::<Reads>().await;
    assert!(plan.is_noop());
    let said = plan.render(false);
    for permission in ["iam:ListRolePolicies", "iam:ListAttachedRolePolicies"] {
        assert!(
            said.contains(&format!("this identity needs {permission}.")),
            "{said}"
        );
    }
    let report = project.api::<Reads>().drift(&stage("prod")).await.unwrap();
    assert_eq!(report.exit_code(), 0);
}

#[tokio::test]
async fn two_buckets_of_one_name_are_refused_in_one_line() {
    mod archive {
        spelter::declare! {
            pub Photos: super::s3::Bucket = super::s3::Bucket::new("OldPhotos");
        }
    }
    #[derive(Bindings)]
    #[allow(dead_code)]
    struct Mixed {
        new: s3::GetObject<Photos>,
        old: s3::GetObject<archive::Photos>,
    }
    let project = Project::new().await;
    let app = project.app(|cx| async move {
        cx.add(Photos);
        cx.add(archive::Photos);
        cx.add(Worker::new("Api").handler(answer::<Mixed>));
        Ok(())
    });
    let refused = app.document(&stage("prod")).await.unwrap_err();
    assert_eq!(
        refused.to_string(),
        "Cloudflare.Worker \"Api\": two capabilities need the binding PHOTOS_BUCKET for different things; rename one of the declarations"
    );
}
