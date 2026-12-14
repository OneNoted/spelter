//! Declare a Worker's environment once. The stack supplies values and
//! resource references. The Wasm handler receives typed workers-rs clients.
//!
//! ```
//! use spelter_worker::{WorkerBindings, Kv};
//! #[derive(WorkerBindings)]
//! struct Settings {
//!     show_counts: bool,
//!     links: Kv,
//! }
//! # #[cfg(not(target_arch = "wasm32"))]
//! let settings = Settings { show_counts: false, links: Kv::new("namespace-id") };
//! # #[cfg(target_arch = "wasm32")]
//! # fn handler(env: worker::Env) -> worker::Result<()> {
//! let settings = Settings::from_env(&env)?;
//! # Ok(()) }
//! ```
//!
//! Text and number fields are public. Use [Secret] for a reference to a
//! Cloudflare Secrets Store entry. There is no plaintext secret constructor.

pub use spelter_macros::WorkerBindings;
#[cfg(target_arch = "wasm32")]
pub use worker::{Env, Result};

#[cfg(not(target_arch = "wasm32"))]
mod host;
#[cfg(not(target_arch = "wasm32"))]
pub use host::*;

/// A shared set of named bindings. Derive this on a struct with named fields.
/// A field named `click_count` binds to `CLICK_COUNT`. Use
/// `#[binding(name = "COUNT")]` to select an existing binding by name.
pub trait WorkerBindings: Sized {
    #[cfg(not(target_arch = "wasm32"))]
    fn into_bindings(self) -> std::collections::BTreeMap<String, Binding>;

    #[cfg(target_arch = "wasm32")]
    fn from_env(env: &Env) -> Result<Self>;
}

mod sealed {
    pub trait Field {}
}

/// The supported field types are identical on the host and in Wasm.
#[doc(hidden)]
pub trait Field: sealed::Field + Sized {
    #[cfg(not(target_arch = "wasm32"))]
    fn bind(self) -> Binding;

    #[cfg(target_arch = "wasm32")]
    fn read(env: &Env, name: &str) -> Result<Self>;
}

macro_rules! text {
    ($($ty:ty),*) => {$(
        impl sealed::Field for $ty {}
        impl Field for $ty {
            #[cfg(not(target_arch = "wasm32"))]
            fn bind(self) -> Binding {
                Binding::PlainText { text: self.to_string() }
            }
            #[cfg(target_arch = "wasm32")]
            fn read(env: &Env, name: &str) -> Result<Self> {
                let value = env.var(name)?.to_string();
                let text = match (stringify!($ty), value.as_str()) {
                    ("bool", "1") => "true",
                    ("bool", "0") => "false",
                    (_, value) => value,
                };
                text.parse().map_err(|_| format!("expected {} for binding {name}", stringify!($ty)).into())
            }
        }
    )*}
}

text!(String, bool, i8, i16, i32, i64, u8, u16, u32, u64);

macro_rules! resource {
    ($name:ident, $client:ident, $get:ident, $kind:ident, $($field:ident),+) => {
        #[cfg(not(target_arch = "wasm32"))]
        pub struct $name { $($field: String),+ }
        #[cfg(not(target_arch = "wasm32"))]
        impl $name {
            /// Select an existing Cloudflare resource.
            pub fn new($($field: impl Into<String>),+) -> Self {
                Self { $($field: $field.into()),+ }
            }
        }
        #[cfg(target_arch = "wasm32")]
        pub use worker::$client as $name;
        impl sealed::Field for $name {}
        impl Field for $name {
            #[cfg(not(target_arch = "wasm32"))]
            fn bind(self) -> Binding {
                Binding::$kind { $($field: self.$field),+ }
            }
            #[cfg(target_arch = "wasm32")]
            fn read(env: &Env, name: &str) -> Result<Self> {
                env.$get(name)
            }
        }
    };
}

resource!(Kv, KvStore, kv, KvNamespace, namespace_id);
resource!(D1, D1Database, d1, D1, id);
resource!(Bucket, Bucket, bucket, R2Bucket, bucket_name);
resource!(Queue, Queue, queue, Queue, queue_name);
resource!(Service, Fetcher, service, Service, service);
resource!(
    Secret,
    SecretStore,
    secret_store,
    SecretsStoreSecret,
    store_id,
    secret_name
);
