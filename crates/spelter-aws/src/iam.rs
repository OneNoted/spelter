//! IAM policy statements.
//!
//! You rarely write these. A binding such as [`s3::GetObject`](crate::s3::GetObject)
//! attaches the statement it needs to the function that binds it, and the
//! function's role ends up with exactly what its code uses.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spelter::Input;

/// Whether a statement grants or denies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    /// Grant the actions.
    Allow,
    /// Deny the actions, whatever else allows them.
    Deny,
}

/// One statement of an IAM policy: these actions, on these resources.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Statement {
    /// Grant or deny.
    pub effect: Effect,
    /// The actions, for example `s3:GetObject`.
    pub actions: Vec<String>,
    /// The ARNs the actions apply to.
    pub resources: Vec<Input<String>>,
}

impl Statement {
    /// Allow `actions` on `resources`.
    pub fn allow<A, R>(
        actions: impl IntoIterator<Item = A>,
        resources: impl IntoIterator<Item = R>,
    ) -> Self
    where
        A: Into<String>,
        R: Into<Input<String>>,
    {
        Statement {
            effect: Effect::Allow,
            actions: actions.into_iter().map(Into::into).collect(),
            resources: resources.into_iter().map(Into::into).collect(),
        }
    }
}

/// The policy document for a set of resolved statements, or `None` if
/// there are none. Statements are sorted and deduplicated so the same
/// bindings always give the same document.
pub(crate) fn policy_document(statements: &[Statement]) -> Option<String> {
    let mut rendered: Vec<(String, Value)> = statements
        .iter()
        .map(|statement| {
            let mut actions = statement.actions.clone();
            actions.sort();
            actions.dedup();
            let mut resources: Vec<String> = statement
                .resources
                .iter()
                .map(|resource| (**resource).clone())
                .collect();
            resources.sort();
            resources.dedup();
            let value = json!({
                "Effect": match statement.effect {
                    Effect::Allow => "Allow",
                    Effect::Deny => "Deny",
                },
                "Action": actions,
                "Resource": resources,
            });
            (value.to_string(), value)
        })
        .collect();
    rendered.sort_by(|a, b| a.0.cmp(&b.0));
    rendered.dedup_by(|a, b| a.0 == b.0);
    if rendered.is_empty() {
        return None;
    }
    let statements: Vec<Value> = rendered.into_iter().map(|(_, value)| value).collect();
    Some(json!({ "Version": "2012-10-17", "Statement": statements }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_statements_means_no_policy() {
        assert_eq!(policy_document(&[]), None);
    }

    #[test]
    fn the_document_does_not_depend_on_binding_order() {
        let get = Statement::allow(["s3:GetObject"], ["arn:aws:s3:::photos/*"]);
        let put = Statement::allow(["s3:PutObject"], ["arn:aws:s3:::photos/*"]);
        let forward = policy_document(&[get.clone(), put.clone(), get.clone()]).unwrap();
        let backward = policy_document(&[put, get]).unwrap();
        assert_eq!(forward, backward);
        let parsed: Value = serde_json::from_str(&forward).unwrap();
        assert_eq!(parsed["Statement"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["Statement"][0]["Action"][0], "s3:GetObject");
    }
}
