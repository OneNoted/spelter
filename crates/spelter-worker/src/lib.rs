//! Define the environment as the fields of a Worker. A native stack supplies
//! the values. The same struct receives typed clients in the Wasm handler.
//!
//! ```
//! use spelter_worker::{Worker, Kv};
//!
//! #[derive(Worker)]
//! struct Notes {
//!     notes: Kv,
//! }
//!
//! #[cfg(target_arch = "wasm32")]
//! impl spelter_worker::Fetch for Notes {
//!     async fn fetch(&self, req: worker::Request, _: worker::Context) -> worker::Result<worker::Response> {
//!         let note = self.notes.get(&req.path()).text().await?;
//!         worker::Response::ok(note.unwrap_or_default())
//!     }
//! }
//! ```
//!
//! Text and number fields are public. Use [Secret] for a reference to a
//! Cloudflare Secrets Store entry. There is no plaintext secret constructor.

#[doc(hidden)]
pub use const_str;
pub use spelter_macros::{Worker, WorkerBindings};
mod ai;
mod ai_search;
#[cfg(all(feature = "build", not(target_arch = "wasm32")))]
#[doc(hidden)]
pub mod build;
mod vectorize;
pub use ai::*;
pub use ai_search::*;
pub use vectorize::*;
#[cfg(target_arch = "wasm32")]
pub use worker::{Env, Result};

#[cfg(not(target_arch = "wasm32"))]
mod host;
#[cfg(not(target_arch = "wasm32"))]
pub use host::*;

/// A complete Worker entry point. Derive this once, on the struct that
/// implements `spelter_worker::Fetch` in the Wasm build.
pub trait Worker: WorkerBindings {
    /// The identity and field types embedded in the final WebAssembly module.
    /// No values or resource identifiers are included.
    const CONTRACT: &'static str;

    /// A local build and its service dependencies. Only present on the host.
    #[cfg(not(target_arch = "wasm32"))]
    const SOURCE: Source;
}

/// A handler gets exactly the fields it declares. The generated entry point
/// decodes them before dispatching a request on the Worker's event loop.
#[cfg(target_arch = "wasm32")]
#[allow(async_fn_in_trait)]
pub trait Fetch {
    async fn fetch(
        &self,
        request: worker::Request,
        ctx: worker::Context,
    ) -> Result<worker::Response>;
}

/// A shared set of named bindings. Derive this on a struct with named fields.
/// A field named `click_count` binds to `CLICK_COUNT`. Use
/// `#[binding(name = "COUNT")]` to select an existing binding by name.
/// Use `#[binding(flatten)]` on a nested group to keep a feature's
/// dependencies in its own module. Names must be unique across groups.
///
/// ```compile_fail
/// use spelter_worker::{Worker, WorkerBindings};
/// #[derive(WorkerBindings)]
/// struct Previews { enabled: bool }
/// #[derive(Worker)]
/// struct App {
///     enabled: bool,
///     #[binding(flatten)]
///     previews: Previews,
/// }
/// ```
pub trait WorkerBindings: Sized {
    #[doc(hidden)]
    const FIELDS: &'static str;

    #[cfg(not(target_arch = "wasm32"))]
    fn into_bindings(self) -> std::collections::BTreeMap<String, Binding>;

    #[cfg(target_arch = "wasm32")]
    fn from_env(env: &Env) -> Result<Self>;
}

/// Catch collisions between independently compiled groups before a map can
/// overwrite a field. Each row has the form NAME=KIND.
#[doc(hidden)]
pub const fn assert_unique(rows: &[&str]) {
    let mut i = 0;
    while i < rows.len() {
        let mut j = 0;
        while j < i {
            let (a, b) = (rows[i].as_bytes(), rows[j].as_bytes());
            let mut k = 0;
            while k < a.len() && k < b.len() && a[k] == b[k] {
                assert!(a[k] != b'=', "duplicate Worker binding across groups");
                k += 1;
            }
            j += 1;
        }
        i += 1;
    }
}

/// A domain-specific client built from one platform binding. The primitive
/// determines the contract on both targets, so a client cannot add a hidden
/// binding or describe a secret reference as a public variable.
pub trait Adapter: Sized {
    type Binding: Field;
    #[cfg(not(target_arch = "wasm32"))]
    fn into_binding(self) -> Self::Binding;
    #[cfg(target_arch = "wasm32")]
    fn connect(binding: Self::Binding) -> Result<Self>;
}

impl<T: Adapter> sealed::Field for T {}
impl<T: Adapter> Field for T {
    const KIND: &'static str = <T::Binding as Field>::KIND;
    #[cfg(not(target_arch = "wasm32"))]
    fn bind(self) -> Binding {
        self.into_binding().bind()
    }
    #[cfg(target_arch = "wasm32")]
    fn read(env: &Env, name: &str) -> Result<Self> {
        Self::connect(<T::Binding as Field>::read(env, name)?)
    }
}

mod sealed {
    pub trait Field {}
}

/// The supported field types are identical on the host and in Wasm.
#[doc(hidden)]
pub trait Field: sealed::Field + Sized {
    const KIND: &'static str;
    #[cfg(not(target_arch = "wasm32"))]
    fn bind(self) -> Binding;

    #[cfg(target_arch = "wasm32")]
    fn read(env: &Env, name: &str) -> Result<Self>;
}

macro_rules! text {
    ($($ty:ty),*) => {$(
        impl sealed::Field for $ty {}
        impl Field for $ty {
            const KIND: &'static str = stringify!($ty);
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
            const KIND: &'static str = stringify!($name);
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

resource!(Service, Fetcher, service, Service, service);

#[doc(hidden)]
pub trait ServiceBinding: Field {
    const SERVICE_KIND: &'static str = Self::KIND;
}

impl ServiceBinding for Service {}
resource!(
    Secret,
    SecretStore,
    secret_store,
    SecretsStoreSecret,
    store_id,
    secret_name
);

/// A producer with one message type. Mark a Worker field with
/// `#[binding(consumer)]` to subscribe the same Worker in local Wrangler.
pub struct Queue<T = ()> {
    #[cfg(not(target_arch = "wasm32"))]
    name: String,
    #[cfg(target_arch = "wasm32")]
    client: worker::Queue,
    message: std::marker::PhantomData<fn(T)>,
}

impl<T> Queue<T> {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: std::marker::PhantomData,
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub async fn send(&self, message: T) -> Result<()>
    where
        T: serde::Serialize,
    {
        self.client.send(message).await
    }
}

impl<T> sealed::Field for Queue<T> {}
impl<T> Field for Queue<T> {
    const KIND: &'static str = "Queue";

    #[cfg(not(target_arch = "wasm32"))]
    fn bind(self) -> Binding {
        Binding::Queue {
            queue_name: self.name,
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn read(env: &Env, name: &str) -> Result<Self> {
        Ok(Self {
            client: env.queue(name)?,
            message: std::marker::PhantomData,
        })
    }
}

#[doc(hidden)]
pub trait QueueBinding: Field {
    type Message;
    const CONSUMER_KIND: &'static str = "QueueConsumer";
}

impl<T> QueueBinding for Queue<T> {
    type Message = T;
}

/// Receive messages of the exact type sent by a subscribed queue field.
#[cfg(target_arch = "wasm32")]
#[allow(async_fn_in_trait)]
pub trait Consume<T> {
    async fn consume(&self, batch: worker::MessageBatch<T>, ctx: worker::Context) -> Result<()>;
}
