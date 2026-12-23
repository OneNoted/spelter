use bytes::Bytes;
#[cfg(not(spelter_function))]
use spelter::ResourceExt;
use spelter::{Declare, Error, Grant, Input, Output, Result, Scope};
use spelter_cloudflare::identity::Signer;
use spelter_cloudflare::worker::{Body, Env, Request, Response, Worker};
use spelter_cloudflare::{Allow, binding_name_of};
#[cfg(not(spelter_function))]
use spelter_cloudflare::{
    declared_name,
    identity::{self, beside},
};

#[cfg(not(spelter_function))]
use crate::Aws;
pub(crate) use crate::again::Service;
use crate::again::{self, Line, Unread};
#[cfg(not(spelter_function))]
use crate::iam::Statement;
use crate::iam::{Needs, Reaches};

#[cfg(not(spelter_function))]
mod deploy;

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
        let (head, body) = request.into_inner().into_parts();
        let request = http::Request::from_parts(head, body.bytes().await?);
        let answered = again::send(&self.signer, service, request).await?;
        Ok(answered.map(Body::from).into())
    }

    pub(crate) async fn open(&self, request: http::Request<Bytes>) -> Result<Unread> {
        let body = request.body().clone();
        crate::bedrock::opened(&self.signer, hashed(request, &body)).await
    }
}

impl Line for Signer {
    async fn fetch(&self, request: http::Request<Bytes>) -> Result<http::Response<Unread>> {
        let answered = Signer::fetch(self, request.map(Body::from).into()).await?;
        Ok(answered.into_inner().map(Body::chunks))
    }

    fn pause(&self, duration: std::time::Duration) -> impl Future<Output = ()> + Send {
        Signer::pause(self, duration)
    }

    fn chance(&self) -> f64 {
        Signer::chance(self)
    }
}

#[cfg(any(feature = "sqs", feature = "invoke"))]
pub(crate) async fn refused(service: &str, response: Response) -> crate::refusal::Refused {
    let (head, body) = response.into_inner().into_parts();
    let body = body.bytes().await.unwrap_or_default();
    crate::refusal::refused(service, http::Response::from_parts(head, ()), &body)
}

// https://developers.cloudflare.com/workers/configuration/federated-credentials/aws/
pub(crate) fn hashed<T>(mut request: http::Request<T>, body: &[u8]) -> http::Request<T> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(body);
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if let Ok(hex) = hex.parse() {
        request.headers_mut().insert("x-amz-content-sha256", hex);
    }
    request
}
