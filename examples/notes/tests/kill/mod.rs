//! Killing a deploy part way, and reading from the emulator what it left.
//!
//! A deploy runs with an HTTP client that lets some calls that change
//! something through and then never answers another: the deploying process
//! was killed. Reads always go through.

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use aws_smithy_runtime_api::client::http::{
    HttpClient, HttpConnector, HttpConnectorFuture, SharedHttpConnector, http_client_fn,
};
use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
use spelter::Result;
use spelter::serde_json::Value;
use tokio::sync::Notify;

#[derive(Debug)]
struct Cut {
    inner: SharedHttpConnector,
    /// Changing calls still let through, while `after` is `None`.
    budget: Arc<AtomicIsize>,
    /// Let changing calls through until this one has gone through.
    after: Option<String>,
    stopped: Arc<AtomicBool>,
    hung: Arc<Notify>,
    seen: Arc<Mutex<Vec<String>>>,
}

/// The name of a call that changes something, or `None` for a read: a
/// JSON or query API's action, or a REST call's method and path, with
/// Lambda's named.
fn operation(request: &HttpRequest) -> Option<String> {
    let target = request
        .headers()
        .get("x-amz-target")
        .map(|t| t.rsplit('.').next().unwrap_or(t).to_owned());
    let action = request
        .body()
        .bytes()
        .and_then(|body| std::str::from_utf8(body).ok())
        .and_then(|body| {
            body.split('&')
                .find_map(|pair| pair.strip_prefix("Action="))
                .map(str::to_owned)
        });
    if let Some(operation) = target.or(action) {
        let read = ["Get", "List", "Describe"]
            .iter()
            .any(|read| operation.starts_with(read));
        return (!read).then_some(operation);
    }
    let method = request.method();
    if matches!(method, "GET" | "HEAD") {
        return None;
    }
    let uri = request.uri();
    let path = uri.split("://").nth(1).map_or(uri, |rest| {
        rest.find('/').map_or("/", |slash| &rest[slash..])
    });
    let path = path.split('?').next().unwrap_or_default();
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let lambda = match (method, parts.as_slice()) {
        ("POST", [_, "functions"]) => "CreateFunction",
        ("PUT", [_, "functions", _, "code"]) => "UpdateFunctionCode",
        ("PUT", [_, "functions", _, "configuration"]) => "UpdateFunctionConfiguration",
        ("POST", [_, "functions", _, "versions"]) => "PublishVersion",
        ("POST", [_, "functions", _, "aliases"]) => "CreateAlias",
        ("PUT", [_, "functions", _, "aliases", _]) => "UpdateAlias",
        ("DELETE", [_, "functions", _]) => "DeleteFunction",
        ("POST", [_, "functions", _, "url"]) => "CreateFunctionUrlConfig",
        ("DELETE", [_, "functions", _, "url"]) => "DeleteFunctionUrlConfig",
        ("POST", [_, "functions", _, "policy"]) => "AddPermission",
        ("DELETE", [_, "functions", _, "policy", _]) => "RemovePermission",
        _ => return Some(format!("{method} {path}")),
    };
    Some(lambda.to_owned())
}

impl HttpConnector for Cut {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        // Killed right after `after`: nothing more goes out, not even a read.
        if self.after.is_some() && self.stopped.load(Ordering::SeqCst) {
            self.hung.notify_one();
            return HttpConnectorFuture::new(std::future::pending());
        }
        if let Some(operation) = operation(&request) {
            let stop = match &self.after {
                Some(_) => self.stopped.load(Ordering::SeqCst),
                None => self.budget.fetch_sub(1, Ordering::SeqCst) <= 0,
            };
            if stop {
                self.hung.notify_one();
                return HttpConnectorFuture::new(std::future::pending());
            }
            if self.after.as_ref() == Some(&operation) {
                self.stopped.store(true, Ordering::SeqCst);
            }
            self.seen.lock().unwrap().push(operation);
        }
        self.inner.call(request)
    }
}

/// A configuration whose deploys are killed, and what to watch.
pub struct Kill {
    pub config: aws_config::SdkConfig,
    /// Fires when a call is held: the deploy is dead from here.
    pub hung: Arc<Notify>,
    /// The changing calls that went through, in order.
    pub seen: Arc<Mutex<Vec<String>>>,
}

fn cut(config: &aws_config::SdkConfig, calls: isize, after: Option<&str>) -> Kill {
    // The client the SDK would choose, which trusts the emulator's
    // certificate through SSL_CERT_FILE.
    let inner = config.http_client().unwrap_or_else(|| {
        use aws_smithy_http_client::tls;
        aws_smithy_http_client::Builder::new()
            .tls_provider(tls::Provider::Rustls(
                tls::rustls_provider::CryptoMode::AwsLc,
            ))
            .build_https()
    });
    let budget = Arc::new(AtomicIsize::new(calls));
    let stopped = Arc::new(AtomicBool::new(false));
    let hung = Arc::new(Notify::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (held, record, after) = (hung.clone(), seen.clone(), after.map(str::to_owned));
    let client = http_client_fn(move |settings, components| {
        SharedHttpConnector::new(Cut {
            inner: inner.http_connector(settings, components),
            budget: budget.clone(),
            after: after.clone(),
            stopped: stopped.clone(),
            hung: held.clone(),
            seen: record.clone(),
        })
    });
    Kill {
        config: config.to_builder().http_client(client).build(),
        hung,
        seen,
    }
}

/// Let `calls` changing calls through, then kill.
pub fn after(calls: usize, config: &aws_config::SdkConfig) -> Kill {
    cut(config, calls as isize, None)
}

/// Kill right after `operation` has gone through: no call after it, read
/// or write, gets an answer.
pub fn after_operation(operation: &str, config: &aws_config::SdkConfig) -> Kill {
    cut(config, 0, Some(operation))
}

/// Every `(action, resource)` pair a role's inline policy allows, or none
/// without one.
pub async fn granted(iam: &aws_sdk_iam::Client, role: &str) -> BTreeSet<(String, String)> {
    let Ok(policy) = iam
        .get_role_policy()
        .role_name(role)
        .policy_name("spelter-bindings")
        .send()
        .await
    else {
        return BTreeSet::new();
    };
    let document: Value = spelter::serde_json::from_str(&percent_decode(policy.policy_document()))
        .expect("a policy is JSON");
    let list = |value: &Value| -> Vec<String> {
        match value {
            Value::String(one) => vec![one.clone()],
            Value::Array(many) => many
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect(),
            _ => Vec::new(),
        }
    };
    let mut pairs = BTreeSet::new();
    for statement in document["Statement"].as_array().unwrap() {
        assert_eq!(statement["Effect"], "Allow");
        for action in list(&statement["Action"]) {
            for resource in list(&statement["Resource"]) {
                pairs.insert((action.clone(), resource));
            }
        }
    }
    pairs
}

/// Whether the managed policy that allows every log group is attached.
pub async fn managed_logging(iam: &aws_sdk_iam::Client, role: &str) -> Result<bool> {
    let attached = iam
        .list_attached_role_policies()
        .role_name(role)
        .send()
        .await?;
    Ok(attached.attached_policies().iter().any(|p| {
        p.policy_arn() == Some("arn:aws:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole")
    }))
}

/// IAM returns policy documents percent-encoded.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// What a version of a function needs from its role, in the emulator's
/// region: to write to its own log group, and what `extra` names.
pub fn needs(
    account: &str,
    function: &str,
    extra: impl IntoIterator<Item = (&'static str, String)>,
) -> BTreeSet<(String, String)> {
    let group = format!("arn:aws:logs:us-east-1:{account}:log-group:/aws/lambda/{function}:*");
    let mut pairs: BTreeSet<(String, String)> = [
        ("logs:CreateLogStream".to_owned(), group.clone()),
        ("logs:PutLogEvents".to_owned(), group),
    ]
    .into();
    pairs.extend(extra.into_iter().map(|(a, r)| (a.to_owned(), r)));
    pairs
}

/// The function whose name starts with `prefix`, if one exists.
pub async fn function_named(
    lambda: &aws_sdk_lambda::Client,
    prefix: &str,
) -> Result<Option<String>> {
    let mut pages = lambda.list_functions().into_paginator().send();
    while let Some(page) = pages.next().await {
        for function in page?.functions() {
            if let Some(name) = function.function_name()
                && name.starts_with(prefix)
            {
                return Ok(Some(name.to_owned()));
            }
        }
    }
    Ok(None)
}

/// Whether the log group exists, and its retention.
pub async fn log_group(
    logs: &aws_sdk_cloudwatchlogs::Client,
    function: &str,
) -> Result<Option<Option<i32>>> {
    let group = format!("/aws/lambda/{function}");
    let found = logs
        .describe_log_groups()
        .log_group_name_prefix(&group)
        .send()
        .await?;
    Ok(found
        .log_groups()
        .iter()
        .find(|g| g.log_group_name() == Some(group.as_str()))
        .map(|g| g.retention_in_days()))
}

/// The configuration of what callers of `function` reach through its
/// alias, or `None` without one.
pub async fn behind_alias(
    lambda: &aws_sdk_lambda::Client,
    function: &str,
) -> Result<
    Option<aws_sdk_lambda::operation::get_function_configuration::GetFunctionConfigurationOutput>,
> {
    let Ok(alias) = lambda
        .get_alias()
        .function_name(function)
        .name("live")
        .send()
        .await
    else {
        return Ok(None);
    };
    Ok(Some(
        lambda
            .get_function_configuration()
            .function_name(function)
            .qualifier(alias.function_version().unwrap())
            .send()
            .await?,
    ))
}

/// Published versions of `function`.
pub async fn published(lambda: &aws_sdk_lambda::Client, function: &str) -> Result<Vec<String>> {
    let versions = lambda
        .list_versions_by_function()
        .function_name(function)
        .send()
        .await?;
    Ok(versions
        .versions()
        .iter()
        .filter_map(|v| v.version())
        .filter(|v| *v != "$LATEST")
        .map(str::to_owned)
        .collect())
}

/// The hex SHA-256 of what a version runs.
pub fn code_hash(base64: Option<&str>) -> Result<String> {
    use base64::Engine;
    Ok(base64::engine::general_purpose::STANDARD
        .decode(base64.unwrap_or_default())?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
