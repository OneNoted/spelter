use std::{cell::RefCell, collections::BTreeMap};

use serde::{Deserialize, Serialize};
use spelter::{Bindings, Data, Declare, Error, Host, Result};

/// The Kubernetes binding host. Application crates can implement
/// `Bindings<Pod>` for their own typed clients.
pub struct Pod;

impl Host for Pod {
    type Allow = Access;
    type Env = ();
}

/// Access requested by one binding. Service discovery does not grant API
/// access. Secret keys are mounted by kubelet, never read by Spelter.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Access {
    Service {
        name: String,
        port: u16,
    },
    SecretKey {
        name: String,
        key: String,
        variable: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        generated: bool,
    },
    ConfigKey {
        name: String,
        key: String,
        variable: String,
    },
    ConfigMap {
        name: String,
    },
}

/// Materialize the exact bindings requested by this workload.
pub async fn connect<B: Bindings<Pod>>() -> Result<B> {
    let source = match std::env::var("SPELTER_BINDINGS") {
        Ok(source) => source,
        Err(std::env::VarError::NotPresent) => "{}".into(),
        Err(_) => return Err(Error::invalid("invalid Kubernetes pod bindings")),
    };
    let fields = serde_json::from_str::<BTreeMap<String, serde_json::Value>>(&source)?;
    let wired = fields
        .into_iter()
        .map(|(key, value)| (key, Data::from(value)))
        .collect();
    spelter::connect::<Pod, B>(wired, &()).await
}

/// A client's address of a Service: a Deployment this stack declares, or
/// one another owner manages, declared with [`service!`](crate::service).
pub trait Endpoint: Bindings<Pod> {
    /// `host:port` within the workload's namespace.
    fn address(&self) -> &str;
}

#[doc(hidden)]
pub fn service_grant(name: &str, port: u16) -> spelter::Grant<Pod, String> {
    spelter::Grant::new("Kubernetes.Service", format!("{name}:{port}")).allow(Access::Service {
        name: name.into(),
        port,
    })
}

/// Something that has a Kubernetes Service: a [`Deployment`](crate::Deployment)
/// whose handler returns a `Router`, or an image's with a port.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no Kubernetes Service",
    label = "only a Deployment serves",
    note = "a caller binds `Service<T>` where `T` declares a `Deployment` with a port; `service!` names one that another owner manages"
)]
pub trait Serves: crate::workload::Kind {}

/// The address of a Deployment that `S` declares: its name and port, as
/// the declaration states them. Binding it orders the caller after the
/// Service and gives the caller none of the server's own bindings.
///
/// ```compile_fail
/// use spelter_kubernetes::{Job, Service};
///
/// spelter::declare! {
///     pub Cleanup: Job<()> = Job::new("cleanup").handler(|_: ()| async { Ok(()) });
/// }
///
/// // A Job has no Service.
/// fn call(_target: Service<Cleanup>) {}
/// ```
pub struct Service<S: Declare<Resource: Serves>> {
    address: String,
    marker: std::marker::PhantomData<fn() -> S>,
}

// The server itself can own non-cloneable clients. Its address can still
// be shared by independent callers.
impl<S: Declare<Resource: Serves>> Clone for Service<S> {
    fn clone(&self) -> Self {
        Self {
            address: self.address.clone(),
            marker: std::marker::PhantomData,
        }
    }
}

impl<S: Declare<Resource: Serves>> std::fmt::Debug for Service<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Service").field(&self.address).finish()
    }
}

impl<S: Declare<Resource: Serves>> Service<S> {
    /// `host:port` within the caller's namespace.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The Service's DNS name within the caller's namespace.
    pub fn host(&self) -> &str {
        self.address.rsplit_once(':').map_or("", |(host, _)| host)
    }

    /// The Service's port.
    pub fn port(&self) -> u16 {
        let port = self.address.rsplit_once(':').map(|(_, port)| port);
        port.and_then(|port| port.parse().ok()).unwrap_or_default()
    }
}

impl<S: Declare<Resource: Serves> + Default + 'static> Endpoint for Service<S> {
    fn address(&self) -> &str {
        &self.address
    }
}

impl<S: Declare<Resource: Serves> + Default + 'static> Bindings<Pod> for Service<S> {
    type Wiring = String;

    fn grant(cx: &spelter::Scope) -> Result<spelter::Grant<Pod, String>> {
        let server = S::default().declare(cx.info());
        let (name, port) = crate::workload::Kind::endpoint(&server)?;
        NAMED.with_borrow_mut(|named| {
            named.insert(
                name.clone(),
                crate::workload::plain(std::any::type_name::<S>()),
            );
        });
        Ok(service_grant(&name, port))
    }

    async fn connect(address: String, _: &()) -> Result<Self> {
        let service = Self {
            address,
            marker: std::marker::PhantomData,
        };
        if service.host().is_empty() || service.port() == 0 {
            spelter::bail!("invalid service address {:?}", service.address);
        }
        Ok(service)
    }
}

thread_local! {
    /// The declared types that bindings named as `Service<T>`, by the
    /// Service's name, since the namespace that adds the caller last took
    /// them. A namespace reports a missing Service with the `ns.add` that
    /// would declare it. `ns.add` asks for grants and takes these in one
    /// synchronous call, so they are the caller's own.
    static NAMED: RefCell<BTreeMap<String, String>> = const { RefCell::new(BTreeMap::new()) };
}

/// The declared types named as `Service<T>` since this was last called.
pub(crate) fn named_services() -> BTreeMap<String, String> {
    NAMED.with_borrow_mut(std::mem::take)
}

/// One mounted key. A client may be generic over the credential it needs.
pub trait SecretKey: Bindings<Pod> {
    /// Whether consuming this key declares a new single-key Secret.
    const GENERATED: bool = false;
    const NAME: &'static str;
    const KEY: &'static str;
    fn expose(&self) -> &str;
}

/// Define a dependency on a Service that another owner manages in the
/// workload's namespace. Borrow it with `Namespace::existing_service`. A
/// Deployment this stack declares is bound as [`Service<T>`](Service).
#[macro_export]
macro_rules! service {
    ($vis:vis $name:ident, $service:literal, $port:literal $(,)?) => {
        #[derive(Clone, Debug)]
        $vis struct $name(String);

        impl $name {
            pub const NAME: &'static str = $service;
            pub const PORT: u16 = $port;
            /// DNS name within this namespace.
            pub fn host(&self) -> &'static str { Self::NAME }
            pub fn address(&self) -> &str { &self.0 }
        }

        impl $crate::Endpoint for $name {
            fn address(&self) -> &str { self.address() }
        }

        impl ::spelter::Bindings<$crate::Pod> for $name {
            const CONTRACT: ::spelter::BindingContract = {
                use ::spelter::BindingContract::*;
                Group(&[Label("Kubernetes.Service"), Label(Self::NAME), Number(Self::PORT as u64)])
            };
            type Wiring = String;
            fn grant(_: &::spelter::Scope) -> ::spelter::Result<::spelter::Grant<$crate::Pod, String>> {
                Ok($crate::service_grant(Self::NAME, Self::PORT))
            }
            async fn connect(address: String, _: &()) -> ::spelter::Result<Self> {
                Ok(Self(address))
            }
        }
    };
}

/// Request a new immutable Secret, shared only by the workloads that bind
/// this key. Each generated key has a distinct Secret name. Spelter generates
/// the value at first creation and never returns it to the stack.
#[macro_export]
macro_rules! generated_key {
    ($vis:vis $name:ident, $secret:literal, $key:literal $(,)?) => {
        $crate::secret_key!(@key true; $vis $name, $secret, $key);
    };
}

/// Define access to one key in an existing Secret. Its name and key are
/// public. Its value enters only the container that requests this binding.
#[macro_export]
macro_rules! secret_key {
    ($vis:vis $name:ident, $secret:literal, $key:literal $(,)?) => {
        $crate::secret_key!(@key false; $vis $name, $secret, $key);
    };
    (@key $generated:literal; $vis:vis $name:ident, $secret:literal, $key:literal) => {
        #[derive(Clone, Debug)]
        $vis struct $name(::spelter::Secret);
        impl $name {
            pub const NAME: &'static str = $secret;
            pub const KEY: &'static str = $key;
            pub fn expose(&self) -> &str { self.0.expose() }
            fn variable() -> String {
                format!("SPELTER_KEY_{}", stringify!($name).to_ascii_uppercase())
            }
        }
        impl $crate::SecretKey for $name {
            const GENERATED: bool = $generated;
            const NAME: &'static str = $secret;
            const KEY: &'static str = $key;
            fn expose(&self) -> &str { self.expose() }
        }
        impl ::spelter::Bindings<$crate::Pod> for $name {
            const CONTRACT: ::spelter::BindingContract = {
                use ::spelter::BindingContract::*;
                Group(&[Label("Kubernetes.SecretKey"), Label(stringify!($name)), Label(Self::NAME), Label(Self::KEY), Number($generated as u64)])
            };
            type Wiring = String;
            fn grant(_: &::spelter::Scope) -> ::spelter::Result<::spelter::Grant<$crate::Pod, String>> {
                Ok(::spelter::Grant::new("Kubernetes.SecretKey", Self::variable())
                    .allow($crate::Access::SecretKey {
                        name: Self::NAME.into(),
                        key: Self::KEY.into(),
                        variable: Self::variable(),
                        generated: $generated,
                    }))
            }
            async fn connect(variable: String, _: &()) -> ::spelter::Result<Self> {
                if variable != Self::variable() {
                    ::spelter::bail!("invalid secret key reference for {}", stringify!($name));
                }
                let value = ::std::env::var(variable).map_err(|_| {
                    ::spelter::Error::invalid(concat!("missing secret key for ", stringify!($name)))
                })?;
                Ok(Self(::spelter::Secret::new(value)))
            }
        }
    };
}

/// Bind one public ConfigMap entry without giving a pod a Kubernetes API
/// token. Managed ConfigMaps trigger a rollout when their contents change.
/// Declare the ConfigMap in the workload's namespace, in any order, or
/// borrow it with `Namespace::existing_config_map`.
#[macro_export]
macro_rules! config_key {
    ($vis:vis $name:ident, $map:literal, $key:literal $(,)?) => {
        #[derive(Clone, Debug)]
        $vis struct $name(String);
        impl $name {
            pub const NAME: &'static str = $map;
            pub const KEY: &'static str = $key;
            pub fn value(&self) -> &str { &self.0 }
            fn variable() -> String {
                format!("SPELTER_CONFIG_{}", stringify!($name).to_ascii_uppercase())
            }
        }
        impl ::spelter::Bindings<$crate::Pod> for $name {
            const CONTRACT: ::spelter::BindingContract = {
                use ::spelter::BindingContract::*;
                Group(&[Label("Kubernetes.ConfigKey"), Label(stringify!($name)), Label(Self::NAME), Label(Self::KEY)])
            };
            type Wiring = String;
            fn grant(_: &::spelter::Scope) -> ::spelter::Result<::spelter::Grant<$crate::Pod, String>> {
                Ok(::spelter::Grant::new("Kubernetes.ConfigKey", Self::variable())
                    .allow($crate::Access::ConfigKey {
                        name: Self::NAME.into(),
                        key: Self::KEY.into(),
                        variable: Self::variable(),
                    }))
            }
            async fn connect(variable: String, _: &()) -> ::spelter::Result<Self> {
                if variable != Self::variable() {
                    ::spelter::bail!("invalid config key reference for {}", stringify!($name));
                }
                let value = ::std::env::var(variable).map_err(|_| {
                    ::spelter::Error::invalid(concat!("missing config key for ", stringify!($name)))
                })?;
                Ok(Self(value))
            }
        }
    };
}
