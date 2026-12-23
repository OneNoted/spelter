//! IAM policy statements.
//!
//! Bindings such as [`s3::GetObject`](crate::s3::GetObject) attach the
//! statements they need to the function's role, so you rarely write these.

use serde::{Deserialize, Serialize};
use spelter::{Declare, Grant, Host, Input, Output, Result, Scope};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    Allow,
    /// Deny the actions, whatever else allows them.
    Deny,
}

/// One IAM policy statement: these actions on these resources.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Statement {
    pub effect: Effect,
    /// For example `s3:GetObject`.
    pub actions: Vec<String>,
    /// The ARNs the actions apply to.
    pub resources: Vec<String>,
}

impl Statement {
    /// A resource is an ARN, or an output that will be one, such as
    /// `bucket.arn`.
    pub fn allow<A, R>(
        actions: impl IntoIterator<Item = A>,
        resources: impl IntoIterator<Item = R>,
    ) -> Input<crate::lambda::Allow>
    where
        A: Into<String>,
        R: Into<Input<String>>,
    {
        Needs::new(actions, resources).statement()
    }
}

pub(crate) struct Needs {
    pub(crate) actions: Vec<String>,
    pub(crate) resources: Input<Vec<String>>,
}

impl Needs {
    pub(crate) fn new<A, R>(
        actions: impl IntoIterator<Item = A>,
        resources: impl IntoIterator<Item = R>,
    ) -> Self
    where
        A: Into<String>,
        R: Into<Input<String>>,
    {
        Needs {
            actions: actions.into_iter().map(Into::into).collect(),
            resources: Input::list(resources.into_iter().map(Into::into)),
        }
    }

    pub(crate) fn on_all(actions: &[&str], resources: &Output<Vec<String>>) -> Self {
        Needs {
            actions: actions.iter().map(|action| (*action).to_owned()).collect(),
            resources: resources.into(),
        }
    }

    pub(crate) fn statement<T>(&self) -> Input<T> {
        Input::fields([
            ("effect", Input::from(Effect::Allow).erase()),
            ("actions", Input::from(self.actions.clone()).erase()),
            ("resources", self.resources.clone().erase()),
        ])
    }
}

pub(crate) trait Reaches: Host + Sized {
    fn wired<D: Declare>(
        capability: &str,
        what: &str,
        value: &Output<String>,
    ) -> Grant<Self, String>;

    fn reach<D: Declare, W>(
        cx: &Scope,
        capability: &str,
        needs: &[Needs],
        grant: Grant<Self, W>,
    ) -> Result<Grant<Self, W>>;
}

impl Reaches for crate::lambda::Function {
    fn wired<D: Declare>(capability: &str, _: &str, value: &Output<String>) -> Grant<Self, String> {
        Grant::new(capability, value)
    }

    fn reach<D: Declare, W>(
        _: &Scope,
        _: &str,
        needs: &[Needs],
        grant: Grant<Self, W>,
    ) -> Result<Grant<Self, W>> {
        Ok(needs
            .iter()
            .fold(grant, |grant, needs| grant.allow(needs.statement())))
    }
}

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
