use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use spelter::{Bindings, Data, Error, Host, Result};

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

/// Coordinates of a typed Service. Reuse these when declaring the workload.
pub trait Endpoint: Bindings<Pod> {
    const NAME: &'static str;
    const PORT: u16;
    fn address(&self) -> &str;

    #[doc(hidden)]
    fn grant_service() -> spelter::Grant<Pod, String> {
        let address = format!("{}:{}", Self::NAME, Self::PORT);
        spelter::Grant::new("Kubernetes.Service", address).allow(Access::Service {
            name: Self::NAME.into(),
            port: Self::PORT,
        })
    }

    #[doc(hidden)]
    fn check_address(address: &str) -> Result<()> {
        if address != format!("{}:{}", Self::NAME, Self::PORT) {
            spelter::bail!("unexpected service address for {}", Self::NAME);
        }
        Ok(())
    }
}

/// A typed client address for a Rust [Server](crate::Server). Binding it
/// creates a dependency on the Service, without granting the caller access
/// to the server's own bindings.
///
/// ```compile_fail
/// use spelter_kubernetes::Service;
///
/// // A background job has no server endpoint.
/// struct Cleanup;
/// fn call(_target: Service<Cleanup>) {}
/// ```
pub struct Service<S: crate::Server> {
    address: String,
    marker: std::marker::PhantomData<fn() -> S>,
}

// The server itself can own non-cloneable clients. Its address can still
// be shared by independent callers.
impl<S: crate::Server> Clone for Service<S> {
    fn clone(&self) -> Self {
        Self {
            address: self.address.clone(),
            marker: std::marker::PhantomData,
        }
    }
}

impl<S: crate::Server> std::fmt::Debug for Service<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Service").field(&self.address).finish()
    }
}

impl<S: crate::Server> Service<S> {
    pub fn host(&self) -> &'static str {
        S::SERVICE
    }

    pub fn address(&self) -> &str {
        &self.address
    }
}

impl<S: crate::Server> Endpoint for Service<S> {
    const NAME: &'static str = S::SERVICE;
    const PORT: u16 = S::PORT;
    fn address(&self) -> &str {
        &self.address
    }
}

impl<S: crate::Server> Bindings<Pod> for Service<S> {
    const CONTRACT: spelter::BindingContract = {
        use spelter::BindingContract::*;
        Group(&[
            Label("Kubernetes.Service"),
            Label(S::SERVICE),
            Number(S::PORT as u64),
        ])
    };
    type Wiring = String;

    fn grant(_: &spelter::Scope) -> Result<spelter::Grant<Pod, String>> {
        Ok(Self::grant_service())
    }

    async fn connect(address: String, _: &()) -> Result<Self> {
        Self::check_address(&address)?;
        Ok(Self {
            address,
            marker: std::marker::PhantomData,
        })
    }
}

/// One mounted key. A client may be generic over the credential it needs.
pub trait SecretKey: Bindings<Pod> {
    /// Whether consuming this key declares a new single-key Secret.
    const GENERATED: bool = false;
    const NAME: &'static str;
    const KEY: &'static str;
    fn expose(&self) -> &str;
}

/// Define a dependency on a named Service in the workload's namespace.
/// The generated type also supplies the name and port to the deployment.
#[macro_export]
macro_rules! service {
    ($vis:vis $name:ident, $service:literal, $port:literal $(,)?) => {
        #[derive(Clone, Debug)]
        $vis struct $name(String);

        impl $name {
            pub const NAME: &'static str = $service;
            pub const PORT: u16 = $port;
            /// DNS name within this namespace, validated at connection time.
            pub fn host(&self) -> &'static str { Self::NAME }
            pub fn address(&self) -> &str { &self.0 }
        }

        impl $crate::Endpoint for $name {
            const NAME: &'static str = $service;
            const PORT: u16 = $port;
            fn address(&self) -> &str { self.address() }
        }

        impl ::spelter::Bindings<$crate::Pod> for $name {
            const CONTRACT: ::spelter::BindingContract = {
                use ::spelter::BindingContract::*;
                Group(&[Label("Kubernetes.Service"), Label(Self::NAME), Number(Self::PORT as u64)])
            };
            type Wiring = String;
            fn grant(_: &::spelter::Scope) -> ::spelter::Result<::spelter::Grant<$crate::Pod, String>> {
                Ok(<Self as $crate::Endpoint>::grant_service())
            }
            async fn connect(address: String, _: &()) -> ::spelter::Result<Self> {
                <Self as $crate::Endpoint>::check_address(&address)?;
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
