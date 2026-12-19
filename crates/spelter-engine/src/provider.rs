//! The providers of a deploy, and a program that answers nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};

use futures_util::future::BoxFuture;
use serde_json::Value;
use spelter_core::{Data, Error, Program, Provider, ProviderConfig, Result, Row, SecretRef};

type Recover = fn(&BTreeMap<String, Row>, &Providers) -> Result<Providers>;

struct Registered {
    provider: Arc<dyn Provider>,
    origin: Option<String>,
}

/// The providers of a deploy, by resource type.
#[derive(Clone, Default)]
pub struct Providers {
    by_kind: HashMap<String, Arc<Registered>>,
    defaults: BTreeSet<String>,
    configurations: HashMap<ProviderConfig, HashMap<String, Arc<Registered>>>,
    recover: Option<Recover>,
    recovered: Arc<OnceLock<HashMap<String, Arc<Registered>>>>,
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
        self.defaults.contains(kind) || self.recovered.get().is_some_and(|m| m.contains_key(kind))
    }

    pub fn set_recover(&mut self, recover: Recover) {
        self.recover = Some(recover);
        self.recovered = Arc::default();
    }

    pub(crate) fn recover(&self, rows: &BTreeMap<String, Row>) -> Result<()> {
        if let Some(recover) = self.recover
            && !rows.is_empty()
            && self.recovered.get().is_none()
        {
            let mut extra = recover(rows, self)?;
            extra.by_kind.retain(|k, _| !self.by_kind.contains_key(k));
            if !extra.by_kind.is_empty() {
                let _ = self.recovered.set(extra.by_kind);
            }
        }
        Ok(())
    }

    /// Install a full set of resource implementations for an explicit target.
    pub fn configure(&mut self, config: ProviderConfig, providers: Providers) -> Result<()> {
        self.configure_with(config, providers, crate::Advice::plain)
    }

    /// [`Providers::configure`], saying what to do in the words of
    /// `advise`.
    pub fn configure_with(
        &mut self,
        config: ProviderConfig,
        providers: Providers,
        advise: fn(&crate::Advice) -> String,
    ) -> Result<()> {
        config.check()?;
        let entries = if !config.local && config.name.is_none() {
            &mut self.by_kind
        } else {
            self.configurations.entry(config.clone()).or_default()
        };
        if let Some(kind) = providers.by_kind.keys().find(|k| entries.contains_key(*k)) {
            return Err(Error::invalid(format!(
                "duplicate provider configuration for {kind} ({config:?}). {}",
                advise(&crate::Advice::ProviderNames)
            )));
        }
        entries.extend(providers.by_kind);
        Ok(())
    }

    fn entries(&self, config: &ProviderConfig) -> Option<&HashMap<String, Arc<Registered>>> {
        if config.local || config.name.is_some() {
            self.configurations.get(config)
        } else {
            Some(&self.by_kind)
        }
    }

    fn extra(&self, config: &ProviderConfig) -> Option<&HashMap<String, Arc<Registered>>> {
        (!config.local && config.name.is_none())
            .then(|| self.recovered.get())
            .flatten()
    }

    fn lookup(&self, kind: &str, config: &ProviderConfig) -> Option<&Registered> {
        self.entries(config)?
            .get(kind)
            .or_else(|| self.extra(config)?.get(kind))
            .map(Arc::as_ref)
    }

    pub(crate) fn select(&self, kind: &str, config: &ProviderConfig) -> Option<&dyn Provider> {
        self.lookup(kind, config).map(|p| &*p.provider)
    }

    pub(crate) fn aliases_for(&self, kinds: &BTreeSet<&str>) -> BTreeSet<&'static str> {
        std::iter::once(&self.by_kind)
            .chain(self.recovered.get())
            .chain(self.configurations.values())
            .flatten()
            .filter(|(kind, _)| kinds.contains(kind.as_str()))
            .flat_map(|(_, entry)| entry.provider.aliases().iter().copied())
            .collect()
    }

    pub(crate) fn canonical<'a>(
        &'a self,
        kind: &str,
        config: &ProviderConfig,
    ) -> Result<Option<&'a str>> {
        let Some(entries) = self.entries(config) else {
            return Ok(None);
        };
        let mut aliases = entries
            .iter()
            .chain(self.extra(config).into_iter().flatten())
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
        self.list_config(kind, &ProviderConfig { local, name: None })
            .await
    }

    /// List a particular provider configuration without evaluating the program.
    pub async fn list_config(&self, kind: &str, config: &ProviderConfig) -> Result<Vec<Value>> {
        self.select(kind, config)
            .ok_or_else(|| Error::invalid(format!("missing provider for {kind}")))?
            .list()
            .await
    }

    /// True if this resource type has a provider.
    pub fn contains(&self, kind: &str) -> bool {
        self.by_kind.contains_key(kind)
            || self.recovered.get().is_some_and(|m| m.contains_key(kind))
    }

    pub(crate) fn origin(&self, kind: &str, config: &ProviderConfig) -> Option<&str> {
        self.lookup(kind, config)?.origin.as_deref()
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

    fn secret<'a>(&'a self, secret: &'a SecretRef) -> BoxFuture<'a, Result<spelter_core::Hidden>> {
        Box::pin(async move {
            Err(Error::invalid(format!(
                "the document uses the secret {secret:?}, and no program is attached to supply it"
            )))
        })
    }
}
