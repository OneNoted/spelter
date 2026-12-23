use spelter::{Grant, Input, ResourceExt, Result, Scope};
use spelter_cloudflare::identity::{self, beside};
use spelter_cloudflare::{Allow, worker::Worker};

use crate::Aws;
use crate::iam::{Needs, Reaches, Statement};

#[cfg(not(spelter_function))]
mod deploy;

const BINDING: &str = "AWS";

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

fn policy_of<D>(capability: &str) -> String {
    let named = std::any::type_name::<D>();
    let named = named.split('<').next().unwrap_or_default();
    let named = named.rsplit("::").next().unwrap_or_default();
    let does = capability.rsplit('.').next().unwrap_or_default();
    format!("{does}{named}")
}

impl Reaches for Worker {
    fn reach<D, W>(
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
        let policy = beside(cx, &policy_of::<D>(capability), |id| {
            let statements = needs.iter().map(Needs::statement::<Statement>);
            Policy::new(id, &role.name, Input::<Vec<Statement>>::list(statements))
        })?;
        let role = Allow::binding(
            BINDING,
            "federated_credential",
            [
                ("provider", Input::from("aws".to_owned()).erase()),
                ("role_arn", Input::from(&role.arn).erase()),
                ("region", Input::from(&role.region).erase()),
            ],
        );
        Ok(grant.allow(role).allow(Allow::after(&policy.name)))
    }
}

pub(crate) fn unfinished() -> spelter::Error {
    spelter::Error::invalid("a Worker cannot call AWS yet")
}
