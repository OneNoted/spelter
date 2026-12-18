//! IAM policy statements.
//!
//! You rarely write these. A binding such as [`s3::GetObject`](crate::s3::GetObject)
//! attaches the statement it needs to the function that binds it, and the
//! function's role ends up with exactly what its code uses.

use serde::{Deserialize, Serialize};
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Statement {
    /// Grant or deny.
    pub effect: Effect,
    /// The actions, for example `s3:GetObject`.
    pub actions: Vec<String>,
    /// The ARNs the actions apply to.
    pub resources: Vec<String>,
}

impl Statement {
    /// Allow `actions` on `resources`, as what a capability asks a Lambda
    /// function's role for. A resource is an ARN, or an output that will be
    /// one, such as `bucket.arn`.
    pub fn allow<A, R>(
        actions: impl IntoIterator<Item = A>,
        resources: impl IntoIterator<Item = R>,
    ) -> Input<crate::lambda::Allow>
    where
        A: Into<String>,
        R: Into<Input<String>>,
    {
        let actions: Vec<String> = actions.into_iter().map(Into::into).collect();
        Input::fields([
            ("effect", Input::from(Effect::Allow).erase()),
            ("actions", Input::from(actions).erase()),
            ("resources", Input::<Vec<String>>::list(resources).erase()),
        ])
    }
}

/// The policy document for a set of resolved statements, or `None` if
/// there are none. Statements are sorted and deduplicated so the same
/// bindings always give the same document.
#[cfg(not(spelter_function))]
pub(crate) fn policy_document(statements: &[Statement]) -> Option<String> {
    use serde_json::{Value, json};

    let mut rendered: Vec<(String, Value)> = statements
        .iter()
        .map(|statement| {
            let mut actions = statement.actions.clone();
            actions.sort();
            actions.dedup();
            let mut resources = statement.resources.clone();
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
    use serde_json::Value;

    use super::*;

    fn allow(action: &str, resource: &str) -> Statement {
        Statement {
            effect: Effect::Allow,
            actions: vec![action.to_string()],
            resources: vec![resource.to_string()],
        }
    }

    #[test]
    fn no_statements_means_no_policy() {
        assert_eq!(policy_document(&[]), None);
    }

    #[test]
    fn the_document_does_not_depend_on_binding_order() {
        let get = allow("s3:GetObject", "arn:aws:s3:::photos/*");
        let put = allow("s3:PutObject", "arn:aws:s3:::photos/*");
        let forward = policy_document(&[get.clone(), put.clone(), get.clone()]).unwrap();
        let backward = policy_document(&[put, get]).unwrap();
        assert_eq!(forward, backward);
        let parsed: Value = serde_json::from_str(&forward).unwrap();
        assert_eq!(parsed["Statement"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["Statement"][0]["Action"][0], "s3:GetObject");
    }
}
