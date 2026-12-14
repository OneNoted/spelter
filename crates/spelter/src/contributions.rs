//! CLI extensions available before a program declares any resources.
//! Providers register static metadata. Only the selected callback runs.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use futures::future::{BoxFuture, LocalBoxFuture};
use serde_json::{Value, json};
use spelter_core::{Error, LocalState, Result, StateStore};

use crate::Registration;

/// A command exposed under `provider NAME COMMAND`. Its result is printed as JSON.
pub struct ProviderCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub run: fn(Vec<String>) -> BoxFuture<'static, Result<Value>>,
}

/// A state backend selected by `--backend NAME`.
pub struct StateBackend {
    pub name: &'static str,
    pub description: &'static str,
    pub connect: fn() -> BoxFuture<'static, Result<Arc<dyn StateStore>>>,
}

/// A local session owns its provider processes until the requested work finishes.
pub struct Dev {
    pub stage: String,
    pub target: DevTarget,
}

/// Serve the stack or start a command inside the provider environment.
pub enum DevTarget {
    /// Build the local configuration without starting a listener.
    Prepare {
        function: Option<String>,
    },
    Stack {
        function: Option<String>,
        port: u16,
    },
    Command {
        program: std::ffi::OsString,
        args: Vec<std::ffi::OsString>,
    },
}

pub type DevService = fn(&crate::App, Dev) -> LocalBoxFuture<'_, Result<()>>;

/// Additional services supplied by a linked provider crate. Register one
/// with [`crate::contribute!`]. Resource types are already discovered from
/// [`crate::manages!`].
pub struct Contribution {
    pub name: &'static str,
    pub commands: &'static [ProviderCommand],
    pub backends: &'static [StateBackend],
    pub dev: Option<DevService>,
}

inventory::collect!(Contribution);

/// Make a provider's commands and state backends available to the CLI.
#[macro_export]
macro_rules! contribute {
    ($contribution:expr $(,)?) => {
        $crate::__inventory::submit! { $contribution }
    };
}

static LOCAL: StateBackend = StateBackend {
    name: "local",
    description: "Local files in SPELTER_DIR or .spelter",
    connect: || Box::pin(async { Ok(Arc::new(LocalState::from_env()) as Arc<dyn StateStore>) }),
};

pub(crate) struct Catalog {
    providers: BTreeMap<&'static str, &'static Contribution>,
    stores: BTreeMap<&'static str, &'static StateBackend>,
}

impl Catalog {
    pub fn linked() -> Result<Self> {
        Self::new(inventory::iter::<Contribution>)
    }

    fn new(items: impl IntoIterator<Item = &'static Contribution>) -> Result<Self> {
        let mut providers = BTreeMap::new();
        let mut stores = BTreeMap::from([(LOCAL.name, &LOCAL)]);
        for item in items {
            if providers.insert(item.name, item).is_some() {
                return Err(Error::invalid(format!("duplicate provider {}", item.name)));
            }
            let mut commands = std::collections::BTreeSet::new();
            for cmd in item.commands {
                if !commands.insert(cmd.name) {
                    return Err(Error::invalid(format!(
                        "duplicate command {} {}",
                        item.name, cmd.name
                    )));
                }
            }
            for store in item.backends {
                if stores.insert(store.name, store).is_some() {
                    return Err(Error::invalid(format!(
                        "duplicate state backend {}",
                        store.name
                    )));
                }
            }
        }
        Ok(Self { providers, stores })
    }

    pub fn describe(&self) -> Value {
        let mut resources = BTreeMap::<_, std::collections::BTreeSet<_>>::new();
        for r in inventory::iter::<Registration> {
            resources.entry(r.origin).or_default().insert(r.kind);
        }
        let commands: BTreeMap<_, _> = self
            .providers
            .iter()
            .map(|(name, provider)| {
                let entries: BTreeMap<_, _> = provider
                    .commands
                    .iter()
                    .map(|c| (c.name, c.description))
                    .collect();
                (name, entries)
            })
            .collect();
        let dev: Vec<_> = self
            .providers
            .values()
            .filter(|p| p.dev.is_some())
            .map(|p| p.name)
            .collect();
        json!({"resources":resources, "commands":commands, "backends":self.backends(), "dev":dev})
    }

    pub fn dev(&self, name: Option<&str>) -> Result<DevService> {
        if let Some(name) = name {
            return self
                .providers
                .get(name)
                .and_then(|p| p.dev)
                .ok_or_else(|| Error::invalid(format!("no linked dev service for {name:?}")));
        }
        let mut services = self.providers.values().filter_map(|p| p.dev);
        let service = services
            .next()
            .ok_or_else(|| Error::invalid("no provider linked to this program supports dev"))?;
        if services.next().is_some() {
            return Err(Error::invalid(
                "several dev services are linked. Select one with --provider",
            ));
        }
        Ok(service)
    }

    pub fn backends(&self) -> BTreeMap<&str, &str> {
        self.stores
            .values()
            .map(|s| (s.name, s.description))
            .collect()
    }

    pub async fn connect(&self, name: &str) -> Result<Arc<dyn StateStore>> {
        let store = self.stores.get(name).ok_or_else(|| {
            Error::invalid(format!(
                "unknown state backend {name:?}. Run state backends to see the linked stores"
            ))
        })?;
        (store.connect)().await
    }

    pub async fn invoke(&self, provider: &str, name: &str, args: Vec<String>) -> Result<Value> {
        let cmd = self
            .providers
            .get(provider)
            .and_then(|p| p.commands.iter().find(|c| c.name == name))
            .ok_or_else(|| Error::invalid(format!("unknown provider command {provider} {name}")))?;
        (cmd.run)(args).await
    }
}

static PROFILE: OnceLock<String> = OnceLock::new();

pub(crate) fn set_profile(name: String) -> Result<()> {
    if name.trim().is_empty() {
        return Err(Error::invalid("the profile name cannot be empty"));
    }
    PROFILE
        .set(name)
        .map_err(|_| Error::invalid("the profile was already selected"))
}

/// An explicit CLI profile or the process's `SPELTER_PROFILE`. An env file
/// cannot redirect credentials to a different account.
pub fn profile() -> Option<String> {
    PROFILE.get().cloned().or_else(|| {
        std::env::var("SPELTER_PROFILE")
            .ok()
            .filter(|s| !s.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    static STORE: StateBackend = StateBackend {
        name: "db",
        description: "example",
        connect: || panic!("metadata discovery connected to a database"),
    };
    static A: Contribution = Contribution {
        name: "a",
        commands: &[],
        dev: None,
        backends: std::slice::from_ref(&STORE),
    };
    static B: Contribution = Contribution {
        name: "b",
        commands: &[],
        dev: None,
        backends: std::slice::from_ref(&STORE),
    };

    #[test]
    fn dev_selection_is_lazy_and_requires_an_unambiguous_provider() {
        static FIRST: Contribution = Contribution {
            name: "one",
            commands: &[],
            backends: &[],
            dev: Some(|_, _| panic!("started a service during discovery")),
        };
        static SECOND: Contribution = Contribution {
            name: "two",
            commands: &[],
            backends: &[],
            dev: FIRST.dev,
        };
        assert!(Catalog::new([&A]).unwrap().dev(None).is_err());
        assert!(Catalog::new([&A, &FIRST]).unwrap().dev(None).is_ok());
        let services = Catalog::new([&SECOND, &FIRST, &A]).unwrap();
        assert_eq!(services.describe()["dev"], json!(["one", "two"]));
        assert!(services.dev(None).is_err());
        assert!(services.dev(Some("two")).is_ok());
        assert!(services.dev(Some("a")).is_err());
    }

    #[test]
    fn discovery_is_lazy_and_names_are_unique() {
        let catalog = Catalog::new([&A]).unwrap();
        assert_eq!(catalog.backends()["db"], "example");
        assert!(Catalog::new([&A, &A]).is_err());
        assert!(Catalog::new([&A, &B]).is_err());
    }
}
