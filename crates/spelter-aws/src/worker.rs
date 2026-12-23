#[cfg(not(spelter_function))]
use spelter::ResourceExt;
use spelter::{Declare, Error, Grant, Input, Output, Result, Scope};
use spelter_cloudflare::identity::Signer;
use spelter_cloudflare::worker::{Env, Request, Response, Worker};
use spelter_cloudflare::{Allow, binding_name_of};
#[cfg(not(spelter_function))]
use spelter_cloudflare::{
    declared_name,
    identity::{self, beside},
};

use crate::Aws;
use crate::iam::{Needs, Reaches, Statement};

#[cfg(not(spelter_function))]
mod deploy;

const BINDING: &str = "AWS";
const REGION: &str = "AWS_REGION";

#[spelter::attrs]
pub struct IssuerAttrs {
    pub arn: String,
}

#[spelter::resource("AWS.Worker.Issuer", attrs = IssuerAttrs, provider = Aws)]
pub struct Issuer {
    #[prop(required, immutable)]
    pub issuer: String,
}

#[spelter::attrs]
pub struct RoleAttrs {
    pub name: String,
    pub arn: String,
    pub region: String,
    pub trusts_only_the_worker: bool,
}

#[spelter::resource("AWS.Worker.Role", attrs = RoleAttrs, provider = Aws)]
pub struct Role {
    #[prop(required, immutable)]
    pub issuer: String,
    #[prop(required, immutable)]
    pub subject: String,
}

#[spelter::attrs]
pub struct PolicyAttrs {
    pub name: String,
    pub role: String,
    pub as_written: bool,
}

#[spelter::resource("AWS.Worker.Policy", attrs = PolicyAttrs, provider = Aws)]
pub struct Policy {
    #[prop(required, immutable)]
    pub role: String,
    #[prop(required, immutable)]
    pub statements: Vec<Statement>,
}

fn text<W>(grant: Grant<Worker, W>, name: &str, value: &Output<String>) -> Grant<Worker, W> {
    grant.allow(Allow::binding(
        name,
        "plain_text",
        [("text", Input::from(value).erase())],
    ))
}

impl Reaches for Worker {
    fn wired<D: Declare>(
        capability: &str,
        what: &str,
        value: &Output<String>,
    ) -> Grant<Self, String> {
        let name = format!("{}_{what}", binding_name_of::<D>());
        text(Grant::new(capability, name.clone()), &name, value)
    }

    #[cfg(spelter_function)]
    fn reach<D: Declare, W>(
        _: &Scope,
        _: &str,
        _: &[Needs],
        grant: Grant<Self, W>,
    ) -> Result<Grant<Self, W>> {
        Ok(grant)
    }

    #[cfg(not(spelter_function))]
    fn reach<D: Declare, W>(
        cx: &Scope,
        capability: &str,
        needs: &[Needs],
        grant: Grant<Self, W>,
    ) -> Result<Grant<Self, W>> {
        let identity = identity::of(cx)?;
        let issuer = beside(cx, "Issuer", |id| {
            Issuer::new(id, &identity.issuer).retain()
        })?;
        let role = beside(cx, "Role", |id| {
            Role::new(id, &issuer.arn, &identity.subject)
        })?;
        let does = capability.rsplit('.').next().unwrap_or_default();
        let policy = beside(cx, &format!("{does}{}", declared_name::<D>()), |id| {
            let statements = needs.iter().map(Needs::statement::<Statement>);
            Policy::new(id, &role.name, Input::<Vec<Statement>>::list(statements))
        })?;
        let role_binding = Allow::binding(
            BINDING,
            "federated_credential",
            [
                ("provider", Input::from("aws".to_owned()).erase()),
                ("role_arn", Input::from(&role.arn).erase()),
                ("region", Input::from(&role.region).erase()),
            ],
        );
        let grant = grant.allow(role_binding).allow(Allow::after(&policy.name));
        Ok(text(grant, REGION, &role.region))
    }
}

#[derive(Clone)]
pub(crate) struct Client {
    signer: Signer,
    pub(crate) region: String,
}

impl Client {
    pub(crate) fn connect(env: &Env, wired: &str) -> Result<(Self, String)> {
        let read = |name: &str| {
            let value = env.var(name).map_err(|error| {
                Error::invalid(format!("the variable {name} is missing: {error}"))
            })?;
            Ok::<_, Error>(value.to_string())
        };
        let client = Client {
            signer: Signer::connect(env, BINDING)?,
            region: read(REGION)?,
        };
        Ok((client, read(wired)?))
    }

    pub(crate) async fn fetch(&self, request: Request) -> Result<Response> {
        self.signer.fetch(request).await
    }
}

// https://developers.cloudflare.com/workers/configuration/federated-credentials/aws/
#[cfg(any(feature = "sqs", feature = "invoke"))]
pub(crate) fn hashed(mut request: Request, body: &[u8]) -> Request {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(body);
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if let Ok(hex) = hex.parse() {
        request.headers_mut().insert("x-amz-content-sha256", hex);
    }
    request
}

#[cfg(any(feature = "sqs", feature = "invoke"))]
pub(crate) struct Refused {
    pub(crate) code: Option<String>,
    pub(crate) error: Error,
}

// https://smithy.io/2.0/aws/protocols/aws-json-1_0-protocol.html#operation-error-serialization
#[cfg(any(feature = "sqs", feature = "invoke"))]
pub(crate) async fn refused(service: &str, response: Response) -> Refused {
    let status = response.status();
    let header = response.headers().get("x-amzn-errortype");
    let header = header.and_then(|value| Some(value.to_str().ok()?.to_owned()));
    let body = response.into_inner().into_body().bytes().await;
    let body = body.unwrap_or_default();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let said = |names: [&str; 2]| {
        let mut found = names.iter().filter_map(|name| body.get(name)?.as_str());
        found.next().map(str::to_owned)
    };
    let code = header.or_else(|| said(["__type", "code"])).map(|code| {
        let code = code.split(':').next().unwrap_or_default();
        code.rsplit('#').next().unwrap_or_default().to_owned()
    });
    let kind = crate::refusal::kind_of(code.as_deref(), Some(status.as_u16()));
    let error = match (&code, said(["message", "Message"])) {
        (Some(code), Some(message)) => Error::new(kind, format!("{code}: {message}")),
        (Some(code), None) => Error::new(kind, code.clone()),
        _ => Error::new(kind, format!("{service} answered {status}")),
    };
    Refused { code, error }
}
