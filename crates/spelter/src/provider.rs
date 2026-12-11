//! Providers teach spelter how to manage one kind of resource.
//!
//! Anything with an API can be a resource. Declare its props and attributes
//! with [`#[spelter::resource]`](crate::resource) and
//! [`#[spelter::attrs]`](crate::attrs), implement [`Provider`] for it, and
//! the engine plans, deploys and destroys it like any built-in resource.

use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::naming::{NameOptions, physical_name};
use crate::resource::Resource;

/// Which resource an operation is about.
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
    /// The name of the stack.
    pub stack: &'a str,
    /// The stage being deployed.
    pub stage: &'a str,
    /// The logical ID.
    pub id: &'a str,
    /// The fully qualified name: the namespace path and the logical ID.
    pub fqn: &'a str,
    /// Identifies this instance of the resource. Stable until the resource
    /// is replaced.
    pub instance_id: &'a str,
}

impl Context<'_> {
    /// A name for the cloud object: `{stack}-{id}-{stage}-{suffix}`. It is
    /// the same on every call for one instance, so a retried create finds
    /// what an earlier attempt made.
    pub fn physical_name(&self) -> String {
        self.physical_name_with(&NameOptions::default())
    }

    /// [`Context::physical_name`] shaped for a service's naming rules.
    pub fn physical_name_with(&self, options: &NameOptions) -> String {
        physical_name(self.stack, self.stage, self.fqn, self.instance_id, options)
    }
}

/// The input of [`Provider::reconcile`].
pub struct Reconcile<'a, R: Resource> {
    /// Which resource this is.
    pub cx: Context<'a>,
    /// The props the resource should have.
    pub news: &'a R,
    /// The props of the last successful deploy. `None` on a first create
    /// and on an adoption.
    pub olds: Option<&'a R>,
    /// The attributes of the last successful deploy. `None` on a first
    /// create.
    pub output: Option<&'a R::Attrs>,
    /// What other resources attached to this one.
    pub bindings: &'a [R::Binding],
}

/// The input of [`Provider::delete`].
pub struct Delete<'a, R: Resource> {
    /// Which resource this is.
    pub cx: Context<'a>,
    /// The props of the last successful deploy, if they can still be read.
    pub olds: Option<&'a R>,
    /// The attributes of the resource to delete.
    pub output: &'a R::Attrs,
}

/// The input of [`Provider::diff`].
pub struct DiffRequest<'a, R: Resource> {
    /// Which resource this is.
    pub cx: Context<'a>,
    /// The props the resource should have.
    pub news: &'a R,
    /// The props it was last deployed with.
    pub olds: &'a R,
    /// Its current attributes.
    pub output: &'a R::Attrs,
    /// The bindings it should have.
    pub bindings: &'a [R::Binding],
}

/// The input of [`Provider::read`].
pub struct Read<'a, R: Resource> {
    /// Which resource this is.
    pub cx: Context<'a>,
    /// The props the resource should have.
    pub news: &'a R,
    /// The attributes recorded in state, when there are any.
    pub output: Option<&'a R::Attrs>,
}

/// How a changed resource gets to its new props.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Diff {
    /// The change does not need the cloud to be touched.
    Noop,
    /// Update the resource in place.
    Update,
    /// Create a new resource and delete the old one.
    Replace {
        /// Delete the old resource before creating the new one, for
        /// resources that cannot exist twice.
        delete_first: bool,
    },
}

impl Diff {
    /// Replace by creating the new resource first, so dependents move to it
    /// without downtime.
    pub fn replace() -> Self {
        Diff::Replace {
            delete_first: false,
        }
    }
}

/// What [`Provider::read`] found in the cloud.
#[derive(Clone, Debug)]
pub enum Found<A> {
    /// The resource exists and this stack owns it.
    Owned(A),
    /// The resource exists but something else created it. The engine
    /// refuses to take it over unless adoption was asked for.
    Unowned(A),
}

/// The lifecycle of one kind of resource.
///
/// Only `reconcile` and `delete` are required. Both must be safe to run
/// again after a partial failure: the engine retries them when a deploy is
/// interrupted between a cloud call and the state being saved.
pub trait Provider<R: Resource>: Send + Sync + 'static {
    /// Make the cloud match `news`, whatever is there now, and return the
    /// attributes. Called for creates, updates and adoptions alike.
    ///
    /// Write it as observe, ensure, sync: look up what exists, create it if
    /// missing, then change only what differs. Do not branch on whether
    /// `output` is `None`.
    fn reconcile(&self, request: Reconcile<'_, R>)
    -> impl Future<Output = Result<R::Attrs>> + Send;

    /// Delete the resource. A resource that is already gone is a success.
    fn delete(&self, request: Delete<'_, R>) -> impl Future<Output = Result<()>> + Send;

    /// Decide how to apply a change. Called only when props or bindings
    /// differ from the last deploy. `None` selects the default: replace if
    /// an immutable prop changed, otherwise update in place.
    fn diff(
        &self,
        request: DiffRequest<'_, R>,
    ) -> impl Future<Output = Result<Option<Diff>>> + Send {
        let _ = request;
        async { Ok(None) }
    }

    /// Look for the resource in the cloud. The engine asks when state has
    /// no record of it, to recover from a lost state write and to adopt
    /// existing infrastructure.
    fn read(
        &self,
        request: Read<'_, R>,
    ) -> impl Future<Output = Result<Option<Found<R::Attrs>>>> + Send {
        let _ = request;
        async { Ok(None) }
    }
}

/// The untyped view of a provider the engine works with.
pub(crate) trait ErasedProvider: Send + Sync {
    fn reconcile<'a>(
        &'a self,
        cx: Context<'a>,
        news: &'a Value,
        olds: Option<&'a Value>,
        output: Option<&'a Value>,
        bindings: &'a [Value],
    ) -> BoxFuture<'a, Result<Value>>;

    fn delete<'a>(
        &'a self,
        cx: Context<'a>,
        olds: Option<&'a Value>,
        output: &'a Value,
    ) -> BoxFuture<'a, Result<()>>;

    fn diff<'a>(
        &'a self,
        cx: Context<'a>,
        news: &'a Value,
        olds: &'a Value,
        output: &'a Value,
        bindings: &'a [Value],
    ) -> BoxFuture<'a, Result<Option<Diff>>>;

    fn read<'a>(
        &'a self,
        cx: Context<'a>,
        news: &'a Value,
        output: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<Option<Found<Value>>>>;
}

struct Typed<R: Resource> {
    provider: R::Provider,
    resource: PhantomData<fn() -> R>,
}

fn props<R: Resource>(cx: &Context<'_>, json: &Value) -> Result<R> {
    serde_json::from_value(json.clone()).map_err(|error| {
        Error::msg(format!(
            "the props of {} do not fit {}: {error}",
            cx.fqn,
            R::TYPE
        ))
    })
}

fn attrs<R: Resource>(cx: &Context<'_>, json: &Value) -> Result<R::Attrs> {
    serde_json::from_value(json.clone()).map_err(|error| {
        Error::msg(format!(
            "the attributes of {} in state do not fit {}: {error}",
            cx.fqn,
            R::TYPE
        ))
    })
}

fn bindings<R: Resource>(cx: &Context<'_>, json: &[Value]) -> Result<Vec<R::Binding>> {
    json.iter()
        .map(|binding| {
            serde_json::from_value(binding.clone()).map_err(|error| {
                Error::msg(format!(
                    "a binding on {} does not fit {}: {error}",
                    cx.fqn,
                    R::TYPE
                ))
            })
        })
        .collect()
}

impl<R: Resource> ErasedProvider for Typed<R> {
    fn reconcile<'a>(
        &'a self,
        cx: Context<'a>,
        news: &'a Value,
        olds: Option<&'a Value>,
        output: Option<&'a Value>,
        binding_values: &'a [Value],
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let news: R = props(&cx, news)?;
            // Old props and attributes written by an earlier version of the
            // provider may no longer parse. Reconcile observes the cloud
            // itself, so it can do without them.
            let olds: Option<R> = olds.and_then(|olds| props(&cx, olds).ok());
            let output: Option<R::Attrs> = output.and_then(|output| attrs::<R>(&cx, output).ok());
            let bindings = bindings::<R>(&cx, binding_values)?;
            let attributes = self
                .provider
                .reconcile(Reconcile {
                    cx,
                    news: &news,
                    olds: olds.as_ref(),
                    output: output.as_ref(),
                    bindings: &bindings,
                })
                .await?;
            Ok(serde_json::to_value(attributes)?)
        })
    }

    fn delete<'a>(
        &'a self,
        cx: Context<'a>,
        olds: Option<&'a Value>,
        output: &'a Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let olds: Option<R> = olds.and_then(|olds| props(&cx, olds).ok());
            let output = attrs::<R>(&cx, output)?;
            self.provider
                .delete(Delete {
                    cx,
                    olds: olds.as_ref(),
                    output: &output,
                })
                .await
        })
    }

    fn diff<'a>(
        &'a self,
        cx: Context<'a>,
        news: &'a Value,
        olds: &'a Value,
        output: &'a Value,
        binding_values: &'a [Value],
    ) -> BoxFuture<'a, Result<Option<Diff>>> {
        Box::pin(async move {
            let news: R = props(&cx, news)?;
            // Without readable old props or attributes the provider cannot
            // compare; fall back to the default.
            let (Ok(olds), Ok(output)) = (props::<R>(&cx, olds), attrs::<R>(&cx, output)) else {
                return Ok(None);
            };
            let bindings = bindings::<R>(&cx, binding_values)?;
            self.provider
                .diff(DiffRequest {
                    cx,
                    news: &news,
                    olds: &olds,
                    output: &output,
                    bindings: &bindings,
                })
                .await
        })
    }

    fn read<'a>(
        &'a self,
        cx: Context<'a>,
        news: &'a Value,
        output: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<Option<Found<Value>>>> {
        Box::pin(async move {
            let news: R = props(&cx, news)?;
            let output: Option<R::Attrs> = output.and_then(|output| attrs::<R>(&cx, output).ok());
            let found = self
                .provider
                .read(Read {
                    cx,
                    news: &news,
                    output: output.as_ref(),
                })
                .await?;
            Ok(match found {
                None => None,
                Some(Found::Owned(attributes)) => {
                    Some(Found::Owned(serde_json::to_value(attributes)?))
                }
                Some(Found::Unowned(attributes)) => {
                    Some(Found::Unowned(serde_json::to_value(attributes)?))
                }
            })
        })
    }
}

/// `Self` holds a `C`: the stack's providers include this one.
///
/// A resource can be declared on a stack only if the stack's providers
/// implement `Has<R::Provider>`. A provider holds itself, which
/// [`provider_set!`](crate::provider_set) states for it. Several providers
/// are combined with [`providers!`](crate::providers).
#[diagnostic::on_unimplemented(
    message = "this stack has no provider for `{C}`",
    label = "`{Self}` does not include `{C}`",
    note = "pass it to `Stack::providers`; to use several providers, combine them with `spelter::providers!`"
)]
pub trait Has<C> {
    /// The provider.
    fn get(&self) -> &C;
}

/// The providers of a stack: one provider, or several combined with
/// [`providers!`](crate::providers).
///
/// It lists the resource types it manages by name. The engine needs the
/// list to delete resources that are in state but no longer declared, when
/// no declaration is left to name their type. Implement it with
/// [`provider_set!`](crate::provider_set).
pub trait ProviderSet: Send + Sync + 'static {
    /// Add the provider of every resource type this manages.
    fn register(&self, providers: &mut Providers);
}

impl ProviderSet for () {
    fn register(&self, _: &mut Providers) {}
}

/// Say which resource types a provider manages. This also makes the
/// provider usable on its own as the providers of a stack.
///
/// ```ignore
/// spelter::provider_set!(Files: File, Directory);
/// ```
#[macro_export]
macro_rules! provider_set {
    ($provider:ty: $($resource:ty),+ $(,)?) => {
        impl $crate::ProviderSet for $provider {
            fn register(&self, providers: &mut $crate::Providers) {
                $(providers.insert::<$resource>(::core::clone::Clone::clone(self));)+
            }
        }

        impl $crate::Has<$provider> for $provider {
            fn get(&self) -> &$provider {
                self
            }
        }
    };
}

/// Combine several providers into the providers of one stack.
///
/// ```ignore
/// spelter::providers! {
///     /// Everything this app deploys to.
///     pub struct Clouds {
///         pub aws: Aws,
///         pub stripe: Stripe,
///     }
/// }
///
/// Stack::new("app").providers(Clouds { aws: Aws::from_env(), stripe: Stripe::from_env() })
/// ```
#[macro_export]
macro_rules! providers {
    ($(#[$meta:meta])* $vis:vis struct $name:ident { $($(#[$field_meta:meta])* $field_vis:vis $field:ident : $provider:ty),+ $(,)? }) => {
        $(#[$meta])*
        $vis struct $name {
            $($(#[$field_meta])* $field_vis $field: $provider,)+
        }

        $(
            impl $crate::Has<$provider> for $name {
                fn get(&self) -> &$provider {
                    &self.$field
                }
            }
        )+

        impl $crate::ProviderSet for $name {
            fn register(&self, providers: &mut $crate::Providers) {
                $($crate::ProviderSet::register(&self.$field, providers);)+
            }
        }
    };
}

/// Providers by resource type name: the untyped registry the engine works
/// with. Programs do not build one; it is filled from the stack's
/// [`ProviderSet`] and from what the program declares.
#[derive(Clone, Default)]
pub struct Providers {
    by_type: HashMap<&'static str, Arc<dyn ErasedProvider>>,
}

impl Providers {
    /// No providers.
    pub fn new() -> Self {
        Providers::default()
    }

    /// Add the provider of one resource type, replacing any earlier one.
    pub fn insert<R: Resource>(&mut self, provider: R::Provider) {
        self.by_type.insert(
            R::TYPE,
            Arc::new(Typed::<R> {
                provider,
                resource: PhantomData,
            }),
        );
    }

    /// True if a provider for this resource type is registered.
    pub fn contains(&self, resource_type: &str) -> bool {
        self.by_type.contains_key(resource_type)
    }

    /// Add every provider in `other` for a type this does not have yet.
    pub(crate) fn fill_from(&mut self, other: Providers) {
        for (resource_type, provider) in other.by_type {
            self.by_type.entry(resource_type).or_insert(provider);
        }
    }

    /// The resource types that have a provider, sorted.
    pub fn types(&self) -> Vec<&'static str> {
        let mut types: Vec<_> = self.by_type.keys().copied().collect();
        types.sort_unstable();
        types
    }

    pub(crate) fn get(&self, resource_type: &str) -> Result<&dyn ErasedProvider> {
        self.by_type
            .get(resource_type)
            .map(|provider| &**provider)
            .ok_or_else(|| {
                Error::msg(format!(
                    "state holds a {resource_type}, but none of this stack's providers manages that type any more; put its provider back in `Stack::providers` to change or delete it"
                ))
            })
    }
}
