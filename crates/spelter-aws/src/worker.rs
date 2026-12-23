#[cfg(not(spelter_function))]
use spelter::ResourceExt;
use spelter::{Declare, Error, Grant, Input, Output, Result, Scope};
use spelter_cloudflare::identity::Signer;
use spelter_cloudflare::worker::{Env, Request, Response, Worker, header};
use spelter_cloudflare::{Allow, binding_name_of};
#[cfg(not(spelter_function))]
use spelter_cloudflare::{
    declared_name,
    identity::{self, beside},
};

#[cfg(not(spelter_function))]
use crate::Aws;
#[cfg(not(spelter_function))]
use crate::iam::Statement;
use crate::iam::{Needs, Reaches};

mod again;
#[cfg(not(spelter_function))]
mod deploy;

pub(crate) use again::Service;

const BINDING: &str = "AWS";
const REGION: &str = "AWS_REGION";

#[cfg(not(spelter_function))]
#[spelter::attrs]
pub struct IssuerAttrs {
    pub arn: String,
}

#[cfg(not(spelter_function))]
#[spelter::resource("AWS.Worker.Issuer", attrs = IssuerAttrs, provider = Aws)]
pub struct Issuer {
    #[prop(required, immutable)]
    pub issuer: String,
}

#[cfg(not(spelter_function))]
#[spelter::attrs]
pub struct RoleAttrs {
    pub name: String,
    pub arn: String,
    pub region: String,
    pub trusts_only_the_worker: bool,
}

#[cfg(not(spelter_function))]
#[spelter::resource("AWS.Worker.Role", attrs = RoleAttrs, provider = Aws)]
pub struct Role {
    #[prop(required, immutable)]
    pub issuer: String,
    #[prop(required, immutable)]
    pub subject: String,
}

#[cfg(not(spelter_function))]
#[spelter::attrs]
pub struct PolicyAttrs {
    pub name: String,
    pub role: String,
    pub as_written: bool,
}

#[cfg(not(spelter_function))]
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

    pub(crate) async fn fetch(&self, service: Service, request: Request) -> Result<Response> {
        again::send(&self.signer, service, request).await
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
pub(crate) fn code_of(headers: &header::HeaderMap, body: &[u8]) -> Option<String> {
    if body.trim_ascii_start().starts_with(b"<") {
        return elements(&String::from_utf8_lossy(body), "Code").next();
    }
    let header = headers.get("x-amzn-errortype");
    let header = header.and_then(|value| Some(value.to_str().ok()?.to_owned()));
    let code = header.or_else(|| {
        let body: serde_json::Value = serde_json::from_slice(body).ok()?;
        let said = body.get("__type").or_else(|| body.get("code"));
        said?.as_str().map(str::to_owned)
    })?;
    let code = code.split(':').next().unwrap_or_default();
    Some(code.rsplit('#').next().unwrap_or_default().to_owned())
}

pub(crate) fn elements(xml: &str, name: &str) -> impl Iterator<Item = String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let parts = xml.split(open.as_str()).skip(1);
    let texts = parts.filter_map(|part| part.split_once(close.as_str()));
    let texts: Vec<String> = texts.map(|(text, _)| plain(text)).collect();
    texts.into_iter()
}

// https://www.w3.org/TR/xml/#sec-predefined-ent
fn plain(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(any(feature = "sqs", feature = "invoke"))]
pub(crate) async fn refused(service: &str, response: Response) -> Refused {
    let (head, body) = response.into_inner().into_parts();
    let status = head.status;
    let body = body.bytes().await.unwrap_or_default();
    let code = code_of(&head.headers, &body);
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let mut said = ["message", "Message"].iter();
    let said = said.find_map(|name| body.get(name)?.as_str());
    let kind = crate::refusal::kind_of(code.as_deref(), Some(status.as_u16()));
    let error = match (&code, said) {
        (Some(code), Some(message)) => Error::new(kind, format!("{code}: {message}")),
        (Some(code), None) => Error::new(kind, code.clone()),
        _ => Error::new(kind, format!("{service} answered {status}")),
    };
    Refused { code, error }
}
