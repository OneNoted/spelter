use std::collections::BTreeSet;

use aws_sdk_iam::Client;
use aws_sdk_iam::types::Role;
use serde_json::Value;
use spelter::{ByHand, Error, Result, Unseen};

use crate::aws::{code, describe, is_missing};

pub(crate) async fn read(iam: &Client, name: &str) -> Result<Option<Role>> {
    match iam.get_role().role_name(name).send().await {
        Ok(found) => Ok(found.role),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(describe(&error).context(format!("looking up role {name}"))),
    }
}

// https://docs.aws.amazon.com/IAM/latest/APIReference/API_Role.html
pub(crate) fn same_document(live: &str, wanted: &Value) -> bool {
    let live = percent_encoding::percent_decode_str(live).decode_utf8_lossy();
    serde_json::from_str::<Value>(&live).is_ok_and(|live| live == *wanted)
}

pub(crate) fn retrusted(role: &Role, wanted: &Value) -> Option<ByHand> {
    let live = role.assume_role_policy_document().unwrap_or_default();
    let name = role.role_name();
    (!same_document(live, wanted)).then(|| ByHand::Found {
        what: format!("Somebody changed whom role {name} trusts."),
        undo: format!(
            "aws iam update-assume-role-policy --role-name {name} --policy-document '{wanted}'"
        ),
        blocks: false,
    })
}

// https://docs.aws.amazon.com/IAM/latest/APIReference/API_DeleteRole.html
pub(crate) async fn attached(
    iam: &Client,
    role: &str,
    ours: impl Fn(&str) -> bool,
) -> Result<Vec<ByHand>> {
    let unseen = |permission: &str| {
        ByHand::Unseen(Unseen {
            what: format!("policies that somebody added to role {role}"),
            why: format!("this identity needs {permission}"),
        })
    };
    let (inline, managed) = tokio::join!(inline(iam, role), managed(iam, role));
    let mut found = Vec::new();
    match inline {
        Ok(names) => found.extend(names.into_iter().filter(|name| !ours(name)).map(|name| {
            ByHand::Found {
                what: format!(
                    "The inline policy {name} is on role {role}, and Spelter did not write it."
                ),
                undo: format!("aws iam delete-role-policy --role-name {role} --policy-name {name}"),
                blocks: true,
            }
        })),
        Err(Refused::Denied) => found.push(unseen("iam:ListRolePolicies")),
        Err(Refused::Failed(error)) => return Err(error),
    }
    match managed {
        Ok(arns) => found.extend(arns.into_iter().map(|arn| ByHand::Found {
            what: format!("The managed policy {arn} is attached to role {role}, and Spelter did not attach it."),
            undo: format!("aws iam detach-role-policy --role-name {role} --policy-arn {arn}"),
            blocks: true,
        })),
        Err(Refused::Denied) => found.push(unseen("iam:ListAttachedRolePolicies")),
        Err(Refused::Failed(error)) => return Err(error),
    }
    Ok(found)
}

pub(crate) async fn unblocked(iam: &Client, role: &str, ours: impl Fn(&str) -> bool) -> Result<()> {
    let found = attached(iam, role, ours).await?;
    let blocking = found.iter().filter_map(|found| match found {
        ByHand::Found { what, undo, .. } => Some(format!("{what} To undo it: `{undo}`")),
        ByHand::Unseen(_) => None,
    });
    let blocking = Vec::from_iter(blocking);
    if blocking.is_empty() {
        return Ok(());
    }
    Err(Error::conflict(format!(
        "AWS does not delete role {role} while it has other policies. {}",
        blocking.join(" ")
    )))
}

enum Refused {
    Denied,
    Failed(Error),
}

macro_rules! refused {
    ($error:expr, $role:expr) => {
        match $error {
            error if is_missing(&error) => return Ok(BTreeSet::new()),
            error if code(&error) == Some("AccessDenied") => Refused::Denied,
            error => Refused::Failed(
                describe(&error).context(format!("listing the policies of role {}", $role)),
            ),
        }
    };
}

async fn inline(iam: &Client, role: &str) -> Result<BTreeSet<String>, Refused> {
    let mut names = BTreeSet::new();
    let mut pages = iam
        .list_role_policies()
        .role_name(role)
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        match page {
            Ok(page) => names.extend(page.policy_names),
            Err(error) => return Err(refused!(error, role)),
        }
    }
    Ok(names)
}

async fn managed(iam: &Client, role: &str) -> Result<BTreeSet<String>, Refused> {
    let mut arns = BTreeSet::new();
    let pages = iam.list_attached_role_policies().role_name(role);
    let mut pages = pages.into_paginator().send();
    while let Some(page) = pages.next().await {
        match page {
            Ok(page) => {
                let policies = page.attached_policies.unwrap_or_default();
                arns.extend(policies.into_iter().filter_map(|policy| policy.policy_arn));
            }
            Err(error) => return Err(refused!(error, role)),
        }
    }
    Ok(arns)
}
