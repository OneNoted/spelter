use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use futures::future::{BoxFuture, LocalBoxFuture};
use serde_json::{Value, json};
use spelter_core::{Error, LocalState, Result, StateStore};

use crate::Registration;

/// Public identity labels the provider verified. Never put tokens, raw SDK
/// responses or credential paths here.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AuthIdentity {
    pub principal: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
}

/// Local selectors a provider understands. Listing them must not start a login,
/// run a credential plugin or contact a service.
#[derive(Debug, serde::Serialize)]
pub struct AuthProfiles {
    /// An explicit selector, if any. Its identity is not verified.
    pub selected: Option<String>,
    pub names: std::collections::BTreeSet<String>,
}

/// Add desktop settings to a native sign-in tool after
/// [`crate::tool_environment`], so it can open a browser and find its
/// configuration.
pub fn login_environment(command: &mut std::process::Command) {
    for key in [
        "BROWSER",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
        "APPDATA",
        "LOCALAPPDATA",
        "LANG",
        "TERM",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
}

/// Given the requested scopes.
pub type AuthLogin = fn(&[String]) -> Result<()>;

/// Sign-in for a provider's default client. Register it with
/// [`crate::contribute!`]. Only `auth status NAME` runs the credential check.
pub struct AuthProvider {
    pub name: &'static str,
    pub environment: &'static [&'static str],
    /// Shown when the check fails. The underlying error is suppressed because
    /// it can include a service response, unless the check refuses with
    /// [`ErrorKind::Invalid`](crate::ErrorKind::Invalid): that message is
    /// shown instead, so write it for the user.
    pub setup: &'static str,
    pub status: fn() -> BoxFuture<'static, Result<AuthIdentity>>,
    /// Never return credentials or file contents.
    pub profiles: Option<fn() -> Result<AuthProfiles>>,
    /// Interactive sign-in with the provider's native tool, given only the
    /// requested scopes. The tool owns any stored session.
    pub login: Option<AuthLogin>,
}

inventory::collect!(AuthProvider);

/// Run as `provider NAME COMMAND`. The result is printed as JSON.
pub struct ProviderCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub run: fn(Vec<String>) -> BoxFuture<'static, Result<Value>>,
}

/// Selected by `--backend NAME`.
pub struct StateBackend {
    pub name: &'static str,
    pub description: &'static str,
    pub connect: fn() -> BoxFuture<'static, Result<Arc<dyn StateStore>>>,
}

/// A local session owns its provider processes until the requested work
/// finishes.
pub struct Dev {
    pub stage: String,
    pub target: DevTarget,
}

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

/// Services a linked provider crate adds to the CLI. Register it with
/// [`crate::contribute!`]. Resource types come from [`crate::manages!`].
pub struct Contribution {
    pub name: &'static str,
    pub commands: &'static [ProviderCommand],
    pub backends: &'static [StateBackend],
    pub dev: Option<DevService>,
}

inventory::collect!(Contribution);

/// What `cargo spelter build` runs for a stack without its own
/// [`App::on_build`](crate::App::on_build), given the stage and the output
/// directory. It must not need provider credentials. Returns `false` when the
/// stack declares nothing this provider builds.
pub type BuildService = for<'a> fn(
    &'a crate::App,
    &'a str,
    Option<&'a std::path::Path>,
) -> LocalBoxFuture<'a, Result<bool>>;

/// A standalone build for the resource kinds a provider crate manages, such as
/// a stack's Worker module. Register it with [`crate::contribute!`].
pub struct ProviderBuild {
    pub name: &'static str,
    pub build: BuildService,
}

inventory::collect!(ProviderBuild);

pub(crate) async fn provider_builds(
    app: &crate::App,
    stage: &str,
    out: Option<&std::path::Path>,
) -> Result<bool> {
    let mut built = false;
    for provider in inventory::iter::<ProviderBuild> {
        built |= (provider.build)(app, stage, out).await?;
    }
    Ok(built)
}

/// Register a [`Contribution`] or [`AuthProvider`] with the CLI.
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
    auth: BTreeMap<&'static str, &'static AuthProvider>,
}

impl Catalog {
    pub fn linked() -> Result<Self> {
        Self::new(inventory::iter::<Contribution>)?.with_auth(inventory::iter::<AuthProvider>)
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
        Ok(Self {
            providers,
            stores,
            auth: BTreeMap::new(),
        })
    }

    fn with_auth(mut self, items: impl IntoIterator<Item = &'static AuthProvider>) -> Result<Self> {
        for item in items {
            if item.name.trim().is_empty()
                || item.setup.trim().is_empty()
                || item.environment.iter().any(|key| {
                    key.is_empty()
                        || key.starts_with(|c: char| c.is_ascii_digit())
                        || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                })
            {
                return Err(Error::invalid(
                    "auth providers require a name, setup guidance and valid environment variable names",
                ));
            }
            if self.auth.insert(item.name, item).is_some() {
                return Err(Error::invalid(format!(
                    "duplicate auth provider {}",
                    item.name
                )));
            }
        }
        Ok(self)
    }

    fn auth(&self, name: &str) -> Result<&AuthProvider> {
        self.auth.get(name).copied().ok_or_else(|| Error::invalid(format!(
            "no linked authentication check for {name:?}. Run providers to see the available checks"
        )))
    }

    pub fn profiles(&self, name: &str) -> Result<Value> {
        let list = self
            .auth(name)?
            .profiles
            .ok_or_else(|| Error::invalid(format!("{name} does not expose local profiles")))?;
        let profiles = list().map_err(|_| Error::msg(format!(
            "could not list local {name} profiles. Check the provider's local tools and configuration"
        )))?;
        let mut value = serde_json::to_value(profiles)?;
        value["provider"] = json!(name);
        Ok(value)
    }

    pub fn login(&self, name: &str, scopes: &[String]) -> Result<()> {
        let auth = self.auth(name)?;
        let login = auth.login.ok_or_else(|| {
            Error::invalid(format!(
                "{name} does not support interactive login. {}",
                auth.setup
            ))
        })?;
        login(scopes)
    }

    pub async fn status(&self, name: &str) -> Result<Value> {
        let auth = self.auth(name)?;
        let checked = (auth.status)().await;
        if let Err(refused) = &checked
            && refused.kind() == spelter_core::ErrorKind::Invalid
        {
            return Err(Error::invalid(refused.to_string()));
        }
        let identity = (checked.ok())
            .filter(|id| !id.principal.trim().is_empty())
            .ok_or_else(|| {
                Error::msg(format!(
                    "could not verify {name} credentials. {}",
                    auth.setup
                ))
            })?;
        let mut value = serde_json::to_value(identity)?;
        value["provider"] = json!(name);
        Ok(value)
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
        let auth: BTreeMap<_, _> = self
            .auth
            .values()
            .map(|auth| {
                (
                    auth.name,
                    json!({"environment":auth.environment, "setup":auth.setup,
                        "profiles":auth.profiles.is_some(), "login":auth.login.is_some()}),
                )
            })
            .collect();
        json!({"resources":resources, "commands":commands, "backends":self.backends(), "dev":dev, "auth":auth})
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

/// The CLI's `--profile` or the process's `SPELTER_PROFILE`. An env file cannot
/// set it.
pub fn profile() -> Option<String> {
    profile_for("SPELTER_PROFILE")
}

/// `--profile`, then the process variable `variable`, then `SPELTER_PROFILE`.
pub fn profile_for(variable: &str) -> Option<String> {
    PROFILE.get().cloned().or_else(|| {
        [variable, "SPELTER_PROFILE"]
            .into_iter()
            .find_map(|name| std::env::var(name).ok().filter(|s| !s.is_empty()))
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

    #[tokio::test]
    async fn auth_discovery_is_lazy_and_private_failures_are_not_rendered() {
        static CHECK: AuthProvider = AuthProvider {
            name: "sample",
            environment: &["SAMPLE_TOKEN"],
            setup: "Sign in with the native client.",
            profiles: Some(|| Err(Error::msg("unfiltered file content"))),
            login: None,
            status: || Box::pin(async { Err(Error::msg("unfiltered service credential")) }),
        };
        static OTHER: AuthProvider = AuthProvider {
            name: "other",
            environment: &[],
            setup: "Sign in.",
            profiles: Some(|| panic!("listing unrelated profiles")),
            login: Some(|_| panic!("starting unrelated login")),
            status: || panic!("running an unrelated check"),
        };
        let catalog = Catalog::new([])
            .unwrap()
            .with_auth([&OTHER, &CHECK])
            .unwrap();
        assert_eq!(
            catalog.describe()["auth"]["sample"]["environment"],
            json!(["SAMPLE_TOKEN"])
        );
        let error = catalog.status("sample").await.unwrap_err().to_string();
        assert!(error.contains(CHECK.setup));
        assert!(!error.contains("unfiltered"));
        assert!(catalog.status("unknown").await.is_err());
        static REFUSING: AuthProvider = AuthProvider {
            name: "refusing",
            environment: &[],
            setup: "Sign in.",
            profiles: None,
            login: None,
            status: || Box::pin(async { Err(Error::invalid("choose one of two accounts")) }),
        };
        let refusing = Catalog::new([]).unwrap().with_auth([&REFUSING]).unwrap();
        let refused = refusing.status("refusing").await.unwrap_err();
        assert_eq!(refused.kind(), spelter_core::ErrorKind::Invalid);
        assert_eq!(refused.to_string(), "choose one of two accounts");
        assert!(
            !catalog
                .profiles("sample")
                .unwrap_err()
                .to_string()
                .contains("unfiltered")
        );
        assert!(catalog.login("sample", &[]).is_err());
        assert!(catalog.with_auth([&CHECK]).is_err());
    }

    #[test]
    fn discovery_is_lazy_and_names_are_unique() {
        let catalog = Catalog::new([&A]).unwrap();
        assert_eq!(catalog.backends()["db"], "example");
        assert!(Catalog::new([&A, &A]).is_err());
        assert!(Catalog::new([&A, &B]).is_err());
    }
}
