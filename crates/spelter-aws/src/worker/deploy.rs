use std::collections::BTreeSet;

use aws_sdk_iam::Client;
use serde_json::{Value, json};
use spelter::{
    Apply, AsRecorded, ByHand, Delete, Error, Evidence, Forecast, Found, Identity, NameOptions,
    Observation, Observe, Planning, Provider, Result, Verdict, judge,
};

use super::{
    Issuer, IssuerAttrs, IssuerProps, Policy, PolicyAttrs, PolicyProps, Role, RoleAttrs, RoleProps,
};
use crate::aws::{Aws, code, describe, is_missing};
use crate::iam::policy_document;
use crate::ownership;
use crate::role::{self, same_document};

// https://developers.cloudflare.com/workers/configuration/federated-credentials/
const AUDIENCE: &str = "sts.amazonaws.com";

// https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_iam-quotas.html
const LONGEST_ROLE: usize = 64;
const LONGEST_POLICY: usize = 128;

impl Aws {
    async fn iam(&self) -> Client {
        Client::new(self.config().await)
    }

    async fn issuer_arn(&self, issuer: &str) -> Result<String> {
        let identity = self.identity().await?;
        if identity.partition != "aws" {
            return Err(Error::invalid(format!(
                "Cloudflare signs a Worker's requests only for AWS's public regions, and {} is not one",
                identity.region
            )));
        }
        let account = &identity.account_id;
        Ok(format!("arn:aws:iam::{account}:oidc-provider/{issuer}"))
    }
}

async fn issuer(iam: &Client, arn: &str) -> Result<bool> {
    let found = iam
        .get_open_id_connect_provider()
        .open_id_connect_provider_arn(arn)
        .send()
        .await;
    let audiences = match found {
        Ok(found) => found.client_id_list.unwrap_or_default(),
        Err(error) if is_missing(&error) => return Ok(false),
        Err(error) => {
            return Err(describe(&error).context(format!("looking up identity provider {arn}")));
        }
    };
    if audiences.iter().any(|audience| audience == AUDIENCE) {
        return Ok(true);
    }
    Err(Error::invalid(format!(
        "this AWS account has {arn}, and it does not take the audience {AUDIENCE}, which Cloudflare signs for. Somebody else made it, so Spelter does not change it. Add the audience with `aws iam add-client-id-to-open-id-connect-provider --open-id-connect-provider-arn {arn} --client-id {AUDIENCE}`"
    )))
}

impl Provider<Issuer> for Aws {
    fn describe(&self, _: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description::bindings_only()
    }

    async fn destination(&self) -> Result<Option<String>> {
        self.destination_id().await
    }

    fn observation(&self) -> Observation {
        Observation::Always
    }

    fn physical_key(&self, identity: Identity<'_>, props: &IssuerProps) -> Result<String> {
        let id = identity.naming_id.unwrap_or(identity.id);
        Ok(format!("{} for {id}", props.issuer))
    }

    async fn observe(&self, request: Observe<'_, Issuer>) -> Result<Option<Found<IssuerAttrs>>> {
        let arn = self.issuer_arn(&request.props.issuer).await?;
        let evidence = Evidence {
            recorded: AsRecorded::Same,
            ..Evidence::default()
        };
        let found = issuer(&self.iam().await, &arn).await?;
        Ok(found.then(|| Found::new(IssuerAttrs { arn }, evidence)))
    }

    async fn plan(&self, request: Planning<'_, Issuer>) -> Result<Forecast<Issuer>> {
        let forecast = request.forecast();
        let Some(props) = request.props else {
            return Ok(forecast);
        };
        let arn = self.issuer_arn(&props.issuer).await?;
        let there = issuer(&self.iam().await, &arn).await?;
        let forecast = forecast.attrs(&IssuerAttrs { arn: arn.clone() });
        Ok(forecast.note(if there {
            "This AWS account takes what Cloudflare signs for this Cloudflare account already. Nothing is made.".to_owned()
        } else {
            format!(
                "Lets this AWS account take what Cloudflare signs for this Cloudflare account. It lets nobody in by itself. Every stage and stack shares it, so it stays when they go. `aws iam delete-open-id-connect-provider --open-id-connect-provider-arn {arn}` removes it."
            )
        }))
    }

    async fn apply(&self, request: Apply<'_, Issuer>) -> Result<IssuerAttrs> {
        let arn = self.issuer_arn(&request.props.issuer).await?;
        let iam = self.iam().await;
        if issuer(&iam, &arn).await? {
            return Ok(IssuerAttrs { arn });
        }
        let made = iam
            .create_open_id_connect_provider()
            .url(format!("https://{}", request.props.issuer))
            .client_id_list(AUDIENCE)
            .send()
            .await;
        match made {
            Ok(_) => Ok(IssuerAttrs { arn }),
            // https://docs.aws.amazon.com/IAM/latest/APIReference/API_CreateOpenIDConnectProvider.html
            Err(error) if code(&error) == Some("EntityAlreadyExists") => Err(Error::not_ready(
                format!("another deploy is making identity provider {arn}"),
            )),
            Err(error) => {
                Err(describe(&error).context(format!("creating identity provider {arn}")))
            }
        }
    }

    async fn delete(&self, _: Delete<'_, Issuer>) -> Result<()> {
        Ok(())
    }
}

fn role_name(identity: Identity<'_>) -> String {
    identity.physical_name_with(&NameOptions::default().max_length(LONGEST_ROLE))
}

fn trust(props: &RoleProps) -> Result<Value> {
    let (_, issuer) = props
        .issuer
        .split_once(":oidc-provider/")
        .ok_or_else(|| Error::invalid(format!("{} is not an identity provider", props.issuer)))?;
    Ok(json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": { "Federated": props.issuer },
            "Action": "sts:AssumeRoleWithWebIdentity",
            "Condition": {
                "StringEquals": {
                    format!("{issuer}:aud"): AUDIENCE,
                    format!("{issuer}:sub"): props.subject,
                },
                // https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_policies_iam-condition-keys.html
                "Bool": { "sts:RoleAuthorizedByIdp": "true" },
            },
        }],
    }))
}

fn role_evidence(role: &aws_sdk_iam::types::Role) -> Evidence {
    ownership::evidence(|key| {
        let tag = role.tags().iter().find(|tag| tag.key() == key);
        tag.map(|tag| tag.value())
    })
}

impl Aws {
    async fn role_attrs(&self, name: String, trusts_only_the_worker: bool) -> Result<RoleAttrs> {
        let identity = self.identity().await?;
        Ok(RoleAttrs {
            arn: format!(
                "arn:{}:iam::{}:role/{name}",
                identity.partition, identity.account_id
            ),
            region: identity.region.clone(),
            name,
            trusts_only_the_worker,
        })
    }
}

impl Provider<Role> for Aws {
    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description {
            access: Some(json!({"issuer": r.props["issuer"], "subject": r.props["subject"]})),
            ..Default::default()
        }
    }

    async fn destination(&self) -> Result<Option<String>> {
        self.destination_id().await
    }

    fn observation(&self) -> Observation {
        Observation::Always
    }

    fn physical_key(&self, identity: Identity<'_>, _: &RoleProps) -> Result<String> {
        Ok(role_name(identity))
    }

    async fn observe(&self, request: Observe<'_, Role>) -> Result<Option<Found<RoleAttrs>>> {
        let name = role_name(request.identity);
        let Some(role) = role::read(&self.iam().await, &name).await? else {
            return Ok(None);
        };
        let live = role.assume_role_policy_document().unwrap_or_default();
        let trusted = same_document(live, &trust(request.props)?);
        let attrs = self.role_attrs(name, trusted).await?;
        Ok(Some(Found::new(attrs, role_evidence(&role))))
    }

    async fn by_hand(
        &self,
        request: Observe<'_, Role>,
        ours: &BTreeSet<String>,
    ) -> Result<Vec<ByHand>> {
        let iam = self.iam().await;
        let name = role_name(request.identity);
        let ours = |policy: &str| ours.contains(&policy_key(&name, policy));
        let found = role::read(&iam, &name);
        let (found, attached) = tokio::try_join!(found, role::attached(&iam, &name, ours))?;
        let Some(found) = found else {
            return Ok(Vec::new());
        };
        let evidence = role_evidence(&found);
        let confirmed = request.attrs.is_some();
        if judge(&evidence, request.identity, confirmed, None).verdict != Verdict::Ours {
            return Ok(Vec::new());
        }
        Ok(attached)
    }

    async fn plan(&self, request: Planning<'_, Role>) -> Result<Forecast<Role>> {
        let name = role_name(request.identity);
        if let (Some(_), Some(props)) = (&request.prior, request.props) {
            let role = role::read(&self.iam().await, &name).await?;
            let live = role.as_ref().and_then(|r| r.assume_role_policy_document());
            let wanted = trust(props)?;
            if live.is_some_and(|live| !same_document(live, &wanted)) {
                return Ok(Forecast::replace().note(
                    "Somebody changed whom this role trusts. A new role takes its place, because AWS takes minutes to follow a changed trust.",
                ));
            }
        }
        let attrs = self.role_attrs(name, true).await?;
        Ok(request.forecast().attrs(&attrs))
    }

    async fn apply(&self, request: Apply<'_, Role>) -> Result<RoleAttrs> {
        let iam = self.iam().await;
        let name = role_name(request.identity);
        let wanted = trust(request.props)?;
        if let Some(role) = role::read(&iam, &name).await? {
            let live = role.assume_role_policy_document().unwrap_or_default();
            if !request.may_write(&role_evidence(&role)) || !same_document(live, &wanted) {
                return Err(Error::conflict(format!(
                    "role {name} changed since the plan. Plan again"
                )));
            }
            return self.role_attrs(name, true).await;
        }
        let mut create = iam
            .create_role()
            .role_name(&name)
            .assume_role_policy_document(wanted.to_string())
            .description("What a Worker deployed with spelter may do in AWS");
        for (key, value) in ownership::tags(request.identity) {
            let tag = aws_sdk_iam::types::Tag::builder().key(key).value(value);
            create = create.tags(tag.build()?);
        }
        match create.send().await {
            Ok(_) => self.role_attrs(name, true).await,
            Err(error) if code(&error) == Some("EntityAlreadyExists") => {
                Err(Error::not_ready(format!("IAM is creating role {name}")))
            }
            Err(error) => Err(describe(&error).context(format!("creating role {name}"))),
        }
    }

    async fn delete(&self, request: Delete<'_, Role>) -> Result<()> {
        let iam = self.iam().await;
        let name = role_name(request.identity);
        let Some(role) = role::read(&iam, &name).await? else {
            return Ok(());
        };
        if !request.may_write(&role_evidence(&role)) {
            return Err(Error::conflict(format!("no longer own role {name}")));
        }
        match iam.delete_role().role_name(&name).send().await {
            Ok(_) => Ok(()),
            Err(error) if is_missing(&error) => Ok(()),
            Err(error) => {
                if code(&error) == Some("DeleteConflict") {
                    role::unblocked(&iam, &name, |_| false).await?;
                }
                Err(describe(&error).context(format!("deleting role {name}")))
            }
        }
    }
}

fn policy_key(role: &str, policy: &str) -> String {
    format!("{role}/{policy}")
}

fn policy_name(identity: Identity<'_>) -> String {
    identity.physical_name_with(&NameOptions::default().max_length(LONGEST_POLICY))
}

fn document(props: &PolicyProps) -> Result<Value> {
    let document = policy_document(&props.statements)
        .ok_or_else(|| Error::invalid("a policy must allow something"))?;
    Ok(serde_json::from_str(&document)?)
}

impl Provider<Policy> for Aws {
    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description {
            access: Some(json!({"role": r.props["role"], "statements": r.props["statements"]})),
            ..Default::default()
        }
    }

    async fn destination(&self) -> Result<Option<String>> {
        self.destination_id().await
    }

    fn observation(&self) -> Observation {
        Observation::Always
    }

    fn physical_key(&self, identity: Identity<'_>, props: &PolicyProps) -> Result<String> {
        Ok(policy_key(&props.role, &policy_name(identity)))
    }

    async fn observe(&self, request: Observe<'_, Policy>) -> Result<Option<Found<PolicyAttrs>>> {
        let (name, role) = (policy_name(request.identity), &request.props.role);
        let iam = self.iam().await;
        let found = iam
            .get_role_policy()
            .role_name(role)
            .policy_name(&name)
            .send()
            .await;
        let as_written = match found {
            Ok(found) => same_document(&found.policy_document, &document(request.props)?),
            Err(error) if is_missing(&error) => return Ok(None),
            Err(error) => {
                let doing = format!("reading policy {name} of role {role}");
                return Err(describe(&error).context(doing));
            }
        };
        let attrs = PolicyAttrs {
            role: role.clone(),
            name,
            as_written,
        };
        let evidence = Evidence {
            named_for_instance: true,
            ..Evidence::default()
        };
        Ok(Some(Found::new(attrs, evidence)))
    }

    async fn plan(&self, request: Planning<'_, Policy>) -> Result<Forecast<Policy>> {
        let forecast = request
            .forecast()
            .know(|policy| &policy.name, &policy_name(request.identity))
            .know(|policy| &policy.as_written, &true);
        Ok(match request.props {
            Some(props) => forecast.know(|policy| &policy.role, &props.role),
            None => forecast,
        })
    }

    async fn apply(&self, request: Apply<'_, Policy>) -> Result<PolicyAttrs> {
        let (name, role) = (policy_name(request.identity), &request.props.role);
        let put = self
            .iam()
            .await
            .put_role_policy()
            .role_name(role)
            .policy_name(&name)
            .policy_document(document(request.props)?.to_string())
            .send()
            .await;
        match put {
            Ok(_) => Ok(PolicyAttrs {
                role: role.clone(),
                name,
                as_written: true,
            }),
            // https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_iam-quotas.html
            Err(error) if code(&error) == Some("LimitExceeded") => {
                Err(describe(&error).context(format!(
                    "IAM allows a role 10240 characters of policies, and role {role} needs more. While a Worker moves to its new code, its role has what the old code needs and what the new code needs. Deploy in two steps: first without the fields the Worker no longer needs, then with the new ones. Or split the Worker into Workers that each need less"
                )))
            }
            Err(error) => {
                Err(describe(&error).context(format!("writing policy {name} of role {role}")))
            }
        }
    }

    async fn delete(&self, request: Delete<'_, Policy>) -> Result<()> {
        let (name, role) = (policy_name(request.identity), &request.props.role);
        let deleted = self
            .iam()
            .await
            .delete_role_policy()
            .role_name(role)
            .policy_name(&name)
            .send()
            .await;
        match deleted {
            Ok(_) => Ok(()),
            Err(error) if is_missing(&error) => Ok(()),
            Err(error) => {
                Err(describe(&error).context(format!("removing policy {name} of role {role}")))
            }
        }
    }
}
