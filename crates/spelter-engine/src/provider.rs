//! The providers of a deploy, and a program that answers nothing.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::Value;
use spelter_core::{Data, Error, Program, Provider, Result, SecretRef};

struct Registered {
    provider: Arc<dyn Provider>,
    origin: Option<String>,
}

/// The providers of a deploy, by resource type.
#[derive(Clone, Default)]
pub struct Providers {
    by_kind: HashMap<String, Arc<Registered>>,
    defaults: std::collections::BTreeSet<String>,
    local: HashMap<String, Arc<Registered>>,
}

impl Providers {
    /// No providers.
    pub fn new() -> Self {
        Providers::default()
    }

    /// Add the provider of one resource type, replacing any earlier one.
    /// `origin` names the package the type comes from; it is recorded so
    /// that a later error can say what to add back.
    pub fn insert(
        &mut self,
        kind: impl Into<String>,
        origin: Option<&str>,
        provider: Arc<dyn Provider>,
    ) {
        let kind = kind.into();
        self.defaults.remove(&kind);
        self.by_kind.insert(
            kind,
            Arc::new(Registered {
                provider,
                origin: origin.map(str::to_string),
            }),
        );
    }

    /// Record that this type can be rediscovered by its default constructor.
    pub fn mark_default(&mut self, kind: &str) {
        self.defaults.insert(kind.to_owned());
    }

    pub(crate) fn is_default(&self, kind: &str) -> bool {
        self.defaults.contains(kind)
    }

    /// Register a separate local implementation. A missing local provider
    /// must never silently select the live one.
    pub fn add_local(&mut self, providers: Providers) {
        self.local.extend(providers.by_kind);
    }

    pub(crate) fn select(&self, kind: &str, local: bool) -> Option<&dyn Provider> {
        let entries = if local { &self.local } else { &self.by_kind };
        entries.get(kind).map(|p| &*p.provider)
    }

    pub(crate) fn canonical<'a>(&'a self, kind: &str, local: bool) -> Result<Option<&'a str>> {
        let entries = if local { &self.local } else { &self.by_kind };
        let mut aliases = entries
            .iter()
            .filter(|(name, p)| name.as_str() == kind || p.provider.aliases().contains(&kind));
        let result = aliases.next().map(|(name, _)| name.as_str());
        if aliases.next().is_some() {
            return Err(Error::invalid(format!(
                "multiple providers claim resource type {kind}"
            )));
        }
        Ok(result)
    }

    /// List without adopting, modifying state, or evaluating the stack.
    pub async fn list(&self, kind: &str, local: bool) -> Result<Vec<Value>> {
        self.select(kind, local)
            .ok_or_else(|| Error::invalid(format!("missing provider for {kind}")))?
            .list()
            .await
    }

    /// True if this resource type has a provider.
    pub fn contains(&self, kind: &str) -> bool {
        self.by_kind.contains_key(kind)
    }

    /// The resource types that have a provider, sorted.
    pub fn kinds(&self) -> Vec<&str> {
        let mut kinds: Vec<&str> = self.by_kind.keys().map(String::as_str).collect();
        kinds.sort_unstable();
        kinds
    }

    pub(crate) fn origin(&self, kind: &str) -> Option<&str> {
        self.by_kind.get(kind)?.origin.as_deref()
    }
}

/// A program that holds no functions and no secrets: enough for a document
/// that uses neither.
pub struct NoProgram;

impl Program for NoProgram {
    fn call<'a>(&'a self, closure: u32, _: Vec<Data>) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            Err(Error::invalid(format!(
                "the document calls function {closure}, and no program is attached to answer"
            )))
        })
    }

    fn secret<'a>(&'a self, secret: &'a SecretRef) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            Err(Error::invalid(format!(
                "the document uses the secret {secret:?}, and no program is attached to supply it"
            )))
        })
    }
}
