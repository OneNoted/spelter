use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;
use spelter_core::{Data, Error, Program, Provider, ProviderConfig, Result, SecretRef};

struct Registered {
    provider: Arc<dyn Provider>,
    origin: Option<String>,
}

#[derive(Clone, Default)]
pub struct Providers {
    by_kind: HashMap<String, Arc<Registered>>,
    defaults: BTreeSet<String>,
    configurations: HashMap<ProviderConfig, HashMap<String, Arc<Registered>>>,
}

impl Providers {
    pub fn new() -> Self {
        Providers::default()
    }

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

    pub fn mark_default(&mut self, kind: &str) {
        self.defaults.insert(kind.to_owned());
    }

    pub(crate) fn is_default(&self, kind: &str) -> bool {
        self.defaults.contains(kind)
    }

    pub fn configure(&mut self, config: ProviderConfig, providers: Providers) -> Result<()> {
        self.configure_with(config, providers, crate::Advice::plain)
    }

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

    pub(crate) fn select(&self, kind: &str, config: &ProviderConfig) -> Option<&dyn Provider> {
        self.entries(config)?.get(kind).map(|p| &*p.provider)
    }

    pub async fn list(&self, kind: &str, local: bool) -> Result<Vec<Value>> {
        self.list_config(kind, &ProviderConfig { local, name: None })
            .await
    }

    pub async fn list_config(&self, kind: &str, config: &ProviderConfig) -> Result<Vec<Value>> {
        self.select(kind, config)
            .ok_or_else(|| Error::invalid(format!("missing provider for {kind}")))?
            .list()
            .await
    }

    pub fn contains(&self, kind: &str) -> bool {
        self.by_kind.contains_key(kind)
    }

    pub(crate) fn origin(&self, kind: &str, config: &ProviderConfig) -> Option<&str> {
        self.entries(config)?.get(kind)?.origin.as_deref()
    }
}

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
