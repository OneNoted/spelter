//! Resources: named things in a cloud that spelter manages.

use std::fmt;
use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};

use crate::error::Result;
use crate::output::Output;
use crate::provider::{Has, Provider};
use crate::scope::Scope;

/// What every resource declaration carries besides its props.
#[derive(Clone, Debug, Default)]
pub struct Meta {
    /// The logical ID: the name of the resource within its stack.
    pub id: String,
    /// Keep the cloud object when the resource leaves the stack.
    pub retain: bool,
}

impl Meta {
    /// Metadata for a resource with this logical ID.
    pub fn new(id: impl Into<String>) -> Self {
        Meta {
            id: id.into(),
            retain: false,
        }
    }
}

/// A kind of resource: its type name, its input props (the struct itself),
/// its output attributes, and what manages it.
///
/// Implement it with [`#[spelter::resource]`](crate::resource), which also
/// generates the constructor and a setter per prop.
pub trait Resource: Serialize + DeserializeOwned + Clone + Send + Sync + 'static {
    /// The type name, for example `AWS.S3.Bucket`. It is recorded in state.
    const TYPE: &'static str;

    /// What the resource reports back once deployed.
    type Attrs: Attrs;

    /// The data other resources may attach to this one through
    /// [bindings](crate::Bindings): environment variables and IAM
    /// statements on a function, for example. [`NoBinding`] for resources
    /// that accept none.
    type Binding: Serialize + DeserializeOwned + Clone + Send + Sync + 'static;

    /// What manages this kind of resource. A resource can only be declared
    /// on a stack that holds its provider, and the compiler checks that.
    type Provider: Provider<Self> + Clone;

    /// The declaration's metadata.
    fn meta(&self) -> &Meta;

    /// The declaration's metadata, mutably.
    fn meta_mut(&mut self) -> &mut Meta;

    /// Props that cannot change in place: a change to any of them replaces
    /// the resource unless the provider's `diff` says otherwise.
    fn immutable_props() -> &'static [&'static str] {
        &[]
    }

    /// The code a resource carries, for resources that run code.
    #[doc(hidden)]
    fn hooks(&self) -> Hooks {
        Hooks::default()
    }
}

/// Options every resource declaration accepts.
pub trait ResourceExt: Resource {
    /// The logical ID.
    fn id(&self) -> &str {
        &self.meta().id
    }

    /// Keep the cloud object when this resource is removed from the stack or
    /// the stack is destroyed. spelter forgets it either way.
    fn retain(self) -> Self {
        self.retain_if(true)
    }

    /// [`ResourceExt::retain`] under a condition, for example only in `prod`.
    fn retain_if(mut self, retain: bool) -> Self {
        self.meta_mut().retain = retain;
        self
    }
}

impl<R: Resource> ResourceExt for R {}

/// The output attributes of a resource.
///
/// Implement it with [`#[spelter::attrs]`](crate::attrs), which generates
/// the `Outputs` struct: the same fields, each an [`Output`].
pub trait Attrs: Serialize + DeserializeOwned + Clone + Send + Sync + 'static {
    /// The same fields as the attributes, each an [`Output`].
    type Outputs: Send + Sync + 'static;

    /// Split an output of the whole attributes into one output per field.
    fn outputs(attrs: &Output<Self>) -> Self::Outputs;
}

/// The binding type of a resource that accepts no bindings.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum NoBinding {}

/// The stack and stage a program is running for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackInfo {
    /// The name of the stack.
    pub name: String,
    /// The stage, for example `prod` or `dev_sam`.
    pub stage: String,
}

/// Something that can be declared on a stack whose providers are `P`.
///
/// Every [`Resource`] is one, provided `P` holds its provider. So is a type
/// declared with [`declare!`](crate::declare), and so is a function with a
/// handler, provided `P` also holds the provider of everything the handler
/// binds. [`Scope::add`] accepts nothing else, which is what turns a
/// missing provider into a compile error.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be declared on this stack",
    label = "not declarable on a stack whose providers are `{P}`",
    note = "the stack must hold the provider of every resource this declares; pass it to `Stack::providers`, or combine several with `spelter::providers!`",
    note = "a function must also be given a handler before it can be declared"
)]
pub trait Declaration<P> {
    /// The resource this declares.
    type Resource: Resource;

    /// The resource to register.
    fn into_resource(self, cx: &Scope<P>) -> Self::Resource;

    /// The provider that manages it, taken from the stack's providers.
    fn provider(providers: &P) -> <Self::Resource as Resource>::Provider;
}

impl<R: Resource, P: Has<R::Provider>> Declaration<P> for R {
    type Resource = R;

    fn into_resource(self, _: &Scope<P>) -> R {
        self
    }

    fn provider(providers: &P) -> R::Provider {
        providers.get().clone()
    }
}

/// A resource declared as a type, so that other types can name it.
///
/// A binding such as `s3::GetObject<Notes>` says in its type which bucket
/// it reads. That needs the bucket to be a type. Declare one with
/// [`declare!`](crate::declare):
///
/// ```ignore
/// spelter::declare! {
///     /// Where notes are stored.
///     pub Notes: s3::Bucket = s3::Bucket::new("Notes");
/// }
/// ```
pub trait Declare: 'static {
    /// The kind of resource this is.
    type Resource: Resource;

    /// The declaration: the logical ID and the props.
    fn declare(stack: &StackInfo) -> Self::Resource;
}

/// Declare resources as types.
///
/// Each entry defines a unit struct that implements [`Declare`] and can be
/// passed to [`Scope::add`]. The value may be a closure over the
/// [`StackInfo`] to vary props by stage.
///
/// ```ignore
/// spelter::declare! {
///     /// Where notes are stored.
///     pub Notes: s3::Bucket = s3::Bucket::new("Notes");
///
///     /// Kept when the stack is destroyed, but only in production.
///     pub Archive: s3::Bucket = |stack| s3::Bucket::new("Archive").retain_if(stack.stage == "prod");
/// }
/// ```
#[macro_export]
macro_rules! declare {
    () => {};
    ($(#[$meta:meta])* $vis:vis $name:ident : $resource:ty = |$stack:ident| $value:expr ; $($rest:tt)*) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default)]
        $vis struct $name;

        impl $crate::Declare for $name {
            type Resource = $resource;

            fn declare($stack: &$crate::StackInfo) -> $resource {
                $value
            }
        }

        impl<P> $crate::Declaration<P> for $name
        where
            P: $crate::Has<<$resource as $crate::Resource>::Provider>,
        {
            type Resource = $resource;

            fn into_resource(self, cx: &$crate::Scope<P>) -> $resource {
                <$name as $crate::Declare>::declare(cx.info())
            }

            fn provider(providers: &P) -> <$resource as $crate::Resource>::Provider {
                ::core::clone::Clone::clone($crate::Has::get(providers))
            }
        }

        $crate::declare! { $($rest)* }
    };
    ($(#[$meta:meta])* $vis:vis $name:ident : $resource:ty = $value:expr ; $($rest:tt)*) => {
        $crate::declare! {
            $(#[$meta])* $vis $name : $resource = |_stack| $value ;
            $($rest)*
        }
    };
}

/// A resource registered on a stack.
///
/// It dereferences to the resource's attributes as outputs, so
/// `bucket.name` is an `Output<String>` that can be passed to another
/// resource.
pub struct Handle<R: Resource> {
    fqn: Arc<str>,
    attrs: Output<R::Attrs>,
    outputs: Arc<<R::Attrs as Attrs>::Outputs>,
}

impl<R: Resource> Handle<R> {
    pub(crate) fn new(fqn: &str) -> Self {
        let attrs = Output::from_node(Arc::new(crate::output::Node::Resource(fqn.to_string())));
        Handle {
            fqn: Arc::from(fqn),
            outputs: Arc::new(R::Attrs::outputs(&attrs)),
            attrs,
        }
    }

    /// The fully qualified name: the namespace path and the logical ID.
    pub fn fqn(&self) -> &str {
        &self.fqn
    }

    /// All attributes as one output.
    pub fn attrs(&self) -> Output<R::Attrs> {
        self.attrs.clone()
    }
}

impl<R: Resource> Clone for Handle<R> {
    fn clone(&self) -> Self {
        Handle {
            fqn: self.fqn.clone(),
            attrs: self.attrs.clone(),
            outputs: self.outputs.clone(),
        }
    }
}

impl<R: Resource> Deref for Handle<R> {
    type Target = <R::Attrs as Attrs>::Outputs;

    fn deref(&self) -> &Self::Target {
        &self.outputs
    }
}

impl<R: Resource> fmt::Debug for Handle<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", R::TYPE, self.fqn)
    }
}

impl<R: Resource> Serialize for Handle<R> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.attrs.serialize(serializer)
    }
}

/// A future that need not be `Send`: the code a resource carries may hold
/// values that live on one thread.
pub type LocalBoxFuture<T> = Pin<Box<dyn Future<Output = T> + 'static>>;

/// Works out, while the stack is planned, what a resource's code needs:
/// the bindings it declares, serialized.
#[doc(hidden)]
pub type PlanHook = Box<dyn FnOnce() -> LocalBoxFuture<Result<Vec<Captured>>> + Send>;

/// Runs a resource's code inside the deployed process until it ends.
#[doc(hidden)]
pub type RuntimeHook = Box<dyn FnOnce() -> LocalBoxFuture<Result<()>> + Send>;

/// The code a resource carries, in both phases.
#[doc(hidden)]
#[derive(Default)]
pub struct Hooks {
    /// Runs at plan time to discover bindings.
    pub plan: Option<PlanHook>,
    /// Runs at cold start inside the deployed process.
    pub runtime: Option<RuntimeHook>,
}

/// A serialized binding with the outputs inside it recorded.
#[doc(hidden)]
pub struct Captured(pub(crate) crate::output::Template);

impl Captured {
    /// Serialize a binding, recording the outputs inside it. Resources that
    /// carry code use this to attach what their own plan hook computes, such
    /// as the hash of a built artifact.
    pub fn capture<T: Serialize + ?Sized>(binding: &T) -> Result<Captured> {
        crate::output::Template::capture(binding).map(Captured)
    }
}
