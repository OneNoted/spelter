use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;

use futures::future::LocalBoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value as Json;
use spelter_core::{Data, Result, Tree};

use crate::binding::Given;
#[cfg(not(spelter_function))]
use crate::provider::Provider;
#[cfg(not(spelter_function))]
use crate::registry::Manages;
use crate::scope::Scope;
use crate::value::{Input, Output, Pending, Value};

/// What happens to an object when it leaves the stack or is replaced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemovalPolicy {
    #[default]
    Destroy,
    /// Forget the object and leave it in place.
    Retain,
    /// Refuse the removal or replacement.
    Protect,
}

/// A resource's ID and props. Resource types hold one and fill it through their
/// setters.
///
/// Two are equal when the same was declared: every prop, by what it refers to
/// where its value is not known yet, what is given to its code, and every
/// choice such as the removal policy. What cannot be shown to be equal, such as
/// two closures, is different.
#[derive(Clone, Default, PartialEq)]
pub struct Declaration {
    pub(crate) id: String,
    pub(crate) removal: Option<RemovalPolicy>,
    pub(crate) destroys: bool,
    pub(crate) retains: bool,
    pub(crate) adopt: Option<bool>,
    pub(crate) former: Vec<String>,
    pub(crate) lookup: bool,
    pub(crate) local: Option<bool>,
    pub(crate) provider: Option<String>,
    pub(crate) props: BTreeMap<String, Pending>,
    given: Given,
}

impl Declaration {
    pub fn new(id: impl Into<String>) -> Self {
        Declaration {
            id: id.into(),
            ..Self::default()
        }
    }

    /// Attach bindings when a host expands into several resources. The default
    /// [`Resource::given`] supplies them.
    pub fn bind(&mut self, given: Given) {
        self.given = given;
    }

    pub fn set<T>(&mut self, name: &str, value: impl Into<Input<T>>) {
        self.props.insert(name.to_string(), value.into().pending);
    }

    /// The text at this path of props, if the program wrote it plainly.
    #[doc(hidden)]
    pub fn text(&self, path: &[&str]) -> Option<&str> {
        let (prop, inside) = path.split_first()?;
        let mut value = self.props.get(*prop)?;
        for &name in inside {
            let Tree::Map(fields) = value else {
                return None;
            };
            value = fields.get(name)?;
        }
        match value {
            Tree::String(text) => Some(text),
            _ => None,
        }
    }

    /// The name of the resource within its scope.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The policy chosen on this resource itself, if any. Otherwise the scope's
    /// policy and [`default_removal`](Resource::default_removal) decide.
    pub fn removal(&self) -> Option<RemovalPolicy> {
        self.removal
    }
}

impl fmt::Debug for Declaration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct(&self.id);
        for (name, value) in &self.props {
            debug.field(name, &Input::<Json>::from_pending(value.clone()));
        }
        debug.finish()
    }
}

/// A kind of resource.
///
/// Implement it with [`#[spelter::resource]`](crate::resource), which turns a
/// struct of props into the declaration a program writes
/// (`Bucket::new("Photos").force_destroy(true)`), the props a provider reads
/// (`BucketProps`) and, if any prop is secret, the secrets handed over while
/// applying (`BucketSecrets`).
pub trait Resource: Sized + 'static {
    /// For example `AWS.S3.Bucket`. Recorded in state.
    const TYPE: &'static str;

    /// The package the type comes from. Recorded in state so an error about an
    /// unknown type can say what to add back.
    const ORIGIN: &'static str;

    /// Every value filled in, never a secret, so it can be rebuilt from state.
    type Props: DeserializeOwned + Send + Sync + 'static;

    /// Handed to the provider only while applying. `()` without any.
    type Secrets: Send + Sync + 'static;

    type Attrs: Attrs;

    /// Built with `Default` the first time such a resource is declared, unless
    /// the program passed one to `Stack::provide`.
    #[cfg(not(spelter_function))]
    type Provider: Provider<Self> + Manages;

    #[cfg(spelter_function)]
    type Provider;

    fn declaration(&self) -> &Declaration;

    fn declaration_mut(&mut self) -> &mut Declaration;

    fn secrets(props: Data) -> Result<Self::Secrets>;

    /// A known change to any of these replaces the resource unless the
    /// provider's `plan` says otherwise.
    fn immutable_props() -> &'static [&'static str] {
        &[]
    }

    /// The policy when the program chooses none. A resource whose contents
    /// cannot be recreated, such as a volume, answers
    /// [`Retain`](RemovalPolicy::Retain) and is kept when removed, replaced or
    /// its stage destroyed.
    ///
    /// A scope can only strengthen it: a protecting scope protects it, a
    /// destroying scope does not destroy it. To delete it, call
    /// [`ResourceExt::destroy`] on the resource itself.
    fn default_removal(&self) -> RemovalPolicy {
        RemovalPolicy::Destroy
    }

    /// Only resources that run code have anything to say. They answer with
    /// [`Given::of`].
    fn given(&self, cx: &Scope) -> Result<Given> {
        let _ = cx;
        Ok(self.declaration().given.clone())
    }

    /// Only resources that run code do.
    fn run(self) -> Option<Run> {
        None
    }

    /// Declare the resources that go with this one on `cx`, such as a Lambda
    /// function's event source mapping. [`Scope::add`] calls this after
    /// declaring the resource.
    ///
    /// A companion follows its parent as declared after scope policies apply:
    ///
    /// - It takes the parent's removal policy, protection, adoption and local
    ///   mode, and its provider configuration when the same kind of provider
    ///   manages both. Setting any of these to something else is an error,
    ///   except that a companion may be [retained](ResourceExt::retain) where
    ///   its parent is destroyed, when others share it.
    /// - Its ID starts with the parent's ID, as `ConsumeSubscription` for
    ///   `Consume`. Each former ID of the parent gives it a matching former ID,
    ///   so renaming the parent renames it. It may add former IDs of its own,
    ///   and those that start with the parent's ID follow the parent too.
    ///
    /// `cx` is otherwise the scope the parent was added to.
    ///
    /// # What every host that runs code follows
    ///
    /// Lambda (`spelter_aws::lambda::Trigger`) set the shape the other hosts
    /// copy:
    ///
    /// 1. **Companions follow their parent.** What delivers an event to the
    ///    code is declared here, never beside the resource by hand.
    /// 2. **A trigger's grant goes under a reserved field.** It joins the
    ///    handler's bindings in [`given`](Resource::given) with [`Given::nest`]
    ///    under a field starting with `@`.
    ///    [`Grant::field`](crate::Grant::field) refuses such names, so the
    ///    running code drops them before connecting the handler and loses
    ///    nothing.
    /// 3. **Handlers are found by the same rule at deploy and run time.** The
    ///    artifact evaluates the program with [`App::serve`](crate::App::serve)
    ///    and runs the resource whose ID the platform gives through
    ///    [`run`](Resource::run).
    /// 4. **One handler per event type.** The event's type chooses what starts
    ///    the code.
    fn companions(&self, cx: &Scope, this: &Handle<Self>) {
        let _ = (cx, this);
    }
}

pub(crate) fn former_id(id: &str, old: &str) -> String {
    if let Some(absolute) = old.strip_prefix('/') {
        absolute.to_string()
    } else if let Some((parent, _)) = id.rsplit_once('/') {
        format!("{parent}/{old}")
    } else {
        old.to_string()
    }
}

/// A resource's code, ready to run in the deployed process until it ends.
pub type Run = Box<dyn FnOnce() -> LocalBoxFuture<'static, Result<()>> + Send>;

/// Options every resource declaration accepts.
pub trait ResourceExt: Resource {
    /// The name of the resource within its scope.
    fn id(&self) -> &str {
        &self.declaration().id
    }

    /// Select a configuration registered with `Stack::provide_as`.
    fn provider(mut self, name: impl Into<String>) -> Self {
        self.declaration_mut().provider = Some(name.into());
        self
    }

    /// Deploy through the local provider registered on the stack.
    fn local(mut self) -> Self {
        self.declaration_mut().local = Some(true);
        self
    }

    /// Use the normal provider, even in a local scope.
    fn remote(mut self) -> Self {
        self.declaration_mut().local = Some(false);
        self
    }

    /// Claim state under a previous ID relative to the current scope. Call
    /// repeatedly, most recent first. A leading slash starts at the stack root,
    /// as in `/legacy/Logs`.
    fn renamed_from(mut self, previous: impl Into<String>) -> Self {
        self.declaration_mut().former.push(previous.into());
        self
    }

    /// Take over an existing object at this resource's physical address.
    fn adopt(self) -> Self {
        self.adopt_if(true)
    }

    /// `false` refuses objects this stack did not create, even with `--adopt`.
    /// An object an earlier deploy or destroy of this stack and stage kept is
    /// still taken back with `--adopt`. Without this call the deploy flag
    /// decides.
    fn adopt_if(mut self, adopt: bool) -> Self {
        self.declaration_mut().adopt = Some(adopt);
        self
    }

    /// Refuse deletion or replacement. To remove a protected object, first
    /// deploy it without protection.
    fn protect(self) -> Self {
        self.protect_if(true)
    }

    /// `false` leaves the existing or inherited policy in effect.
    fn protect_if(mut self, protect: bool) -> Self {
        if protect {
            self.declaration_mut().removal = Some(RemovalPolicy::Protect);
        }
        self
    }

    /// Keep the cloud object when the resource leaves the stack or the stack is
    /// destroyed. Spelter forgets it either way.
    fn retain(self) -> Self {
        self.retain_if(true)
    }

    /// Retain when true, [`destroy`](Self::destroy) when false.
    fn retain_if(mut self, retain: bool) -> Self {
        self.declaration_mut().removal = Some(if retain {
            RemovalPolicy::Retain
        } else {
            RemovalPolicy::Destroy
        });
        self
    }

    /// Delete the cloud object when the resource leaves the stack or the stack
    /// is destroyed, together with whatever the service deletes with it,
    /// including what the stack never declared, such as a Kubernetes
    /// namespace's contents. Overrides a retention default. Without it, a plan
    /// that would delete undeclared objects is refused. State records it, so
    /// deploy it before destroying the stage.
    fn destroy(self) -> Self {
        self.retain_if(false)
    }
}

impl<R: Resource> ResourceExt for R {}

/// The output attributes of a resource.
///
/// Implement it with [`#[spelter::attrs]`](crate::attrs), which generates the
/// `Outputs` struct: the same fields, each an [`Output`].
pub trait Attrs: Serialize + DeserializeOwned + Clone + Send + Sync + 'static {
    type Outputs: Send + Sync + 'static;

    /// The fields a provider can inspect without recovering generated
    /// credentials. `Self` unless the struct has `Secret` fields.
    type Public: Serialize + DeserializeOwned + Clone + Send + Sync + 'static;

    /// Top-level attributes. Omitted forecasts stay unknown until apply.
    const FIELDS: &'static [&'static str] = &[];

    /// Generated fields that need authenticated storage.
    const PRIVATE: &'static [&'static str] = &[];

    /// Keeps secret markings when reporting generated attributes.
    fn into_data(self) -> Result<Data> {
        Ok(Data::from(serde_json::to_value(self)?))
    }

    /// One output per field.
    fn outputs(attrs: &Output<Self>) -> Self::Outputs;
}

/// The stack and stage a program is running for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackInfo {
    pub name: String,
    /// For example `prod` or `dev_sam`.
    pub stage: String,
}

/// Something that declares a resource.
///
/// Every resource declares itself, so `cx.add(s3::Bucket::new("Logs"))`
/// works. A type of your own can declare one too, and then other types can
/// name it: a binding such as `s3::GetObject<Notes>` says in its type which
/// bucket it reads.
///
/// ```ignore
/// /// Where notes are stored.
/// #[derive(Default)]
/// pub struct Notes;
///
/// impl Declare for Notes {
///     type Resource = s3::Bucket;
///
///     fn declare(self, _: &StackInfo) -> s3::Bucket {
///         s3::Bucket::new("Notes")
///     }
/// }
/// ```
///
/// A type that bindings name must also be `Default`: they have the type
/// and need a value.
pub trait Declare {
    /// The kind of resource this declares.
    type Resource: Resource;

    /// The name the program gave the declaration: `Notes` for `declare! { pub
    /// Notes: ... }`. Empty for a resource declared inline.
    const NAME: &'static str = "";

    /// `stack` gives the stack and stage, to vary props by stage.
    fn declare(self, stack: &StackInfo) -> Self::Resource;

    /// In the scope it is added in, so a prop can name another declared
    /// resource's output through [`Scope::resolve`](crate::Scope::resolve).
    fn declare_in(self, cx: &crate::Scope) -> Self::Resource
    where
        Self: Sized,
    {
        self.declare(cx.info())
    }
}

impl<R: Resource> Declare for R {
    type Resource = R;

    fn declare(self, _: &StackInfo) -> R {
        self
    }
}

/// Declare resources as types. Short for writing the unit struct and its
/// [`Declare`] impl by hand.
///
/// ```ignore
/// spelter::declare! {
///     /// Where notes are stored.
///     pub Notes: s3::Bucket = s3::Bucket::new("Notes");
///
///     /// Kept when the stack is destroyed, but only in production.
///     pub Archive: s3::Bucket = |stack| s3::Bucket::new("Archive").retain_if(stack.stage == "prod");
///
///     /// Copies of the notes, named after the bucket they come from.
///     pub Copies: s3::Bucket = |cx: &Scope| s3::Bucket::new("Copies").tags([("from", cx.resolve::<Notes>().name.clone())]);
/// }
/// ```
#[macro_export]
macro_rules! declare {
    () => {};
    ($(#[$meta:meta])* $vis:vis $name:ident : $resource:ty = |$cx:ident : &Scope| $value:expr ; $($rest:tt)*) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default)]
        $vis struct $name;

        impl $crate::key::Keyed for $name {
            type Key = $crate::__declaration_key!($name);
        }

        impl $crate::Declare for $name {
            type Resource = $resource;
            const NAME: &'static str = ::core::stringify!($name);

            fn declare(self, stack: &$crate::StackInfo) -> $resource {
                self.declare_in(&$crate::Scope::detached(&stack.name, &stack.stage))
            }

            #[allow(clippy::useless_conversion)]
            fn declare_in(self, $cx: &$crate::Scope) -> $resource {
                ::core::convert::Into::into($value)
            }
        }

        $crate::declare! { $($rest)* }
    };
    ($(#[$meta:meta])* $vis:vis $name:ident : $resource:ty = |$stack:ident| $value:expr ; $($rest:tt)*) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default)]
        $vis struct $name;

        impl $crate::key::Keyed for $name {
            type Key = $crate::__declaration_key!($name);
        }

        impl $crate::Declare for $name {
            type Resource = $resource;
            const NAME: &'static str = ::core::stringify!($name);

            #[allow(clippy::useless_conversion)]
            fn declare(self, $stack: &$crate::StackInfo) -> $resource {
                ::core::convert::Into::into($value)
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

/// A resource declared on a stack. It dereferences to the resource's attributes
/// as outputs, so `bucket.name` is an `Output<String>`.
///
/// A handle from [`Scope::add`](crate::Scope::add),
/// [`Scope::lookup`](crate::Scope::lookup) or
/// [`Scope::reference`](crate::Scope::reference) is [`Settled`] and has an
/// [`id`](Handle::id). A handle from [`Scope::resolve`](crate::Scope::resolve)
/// is [`Unsettled`]: its resource is decided when the program finishes, so it
/// has outputs and no ID.
pub struct Handle<R: Resource, S = Settled> {
    pub(crate) owner: Arc<()>,
    key: Arc<str>,
    named: &'static str,
    attrs: Output<R::Attrs>,
    outputs: Arc<<R::Attrs as Attrs>::Outputs>,
    state: PhantomData<fn() -> S>,
}

/// One the program added, looked up or referenced by ID.
pub enum Settled {}

/// From [`Scope::resolve`](crate::Scope::resolve). The resource is decided when
/// the program finishes, so the handle has outputs and no ID.
pub enum Unsettled {}

impl<R: Resource, S> Handle<R, S> {
    fn with(key: &str, named: &'static str, owner: &Arc<()>) -> Self {
        let attrs = Output::reference(key);
        Handle {
            owner: owner.clone(),
            key: Arc::from(key),
            named,
            outputs: Arc::new(R::Attrs::outputs(&attrs)),
            attrs,
            state: PhantomData,
        }
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    /// All attributes as one output.
    pub fn attrs(&self) -> Output<R::Attrs> {
        self.attrs.clone()
    }

    /// The same resource as a `T`, which has to be of its kind: a provider whose
    /// resource has a type parameter can leave open which one it is.
    pub fn alike<T: Resource>(&self) -> Handle<T, S> {
        assert_eq!(R::TYPE, T::TYPE, "a handle keeps the kind of its resource");
        Handle::with(&self.key, self.named, &self.owner)
    }
}

impl<R: Resource> Handle<R> {
    pub(crate) fn new(id: &str, owner: &Arc<()>) -> Self {
        Self::with(id, "", owner)
    }

    /// The scope path and the ID it was declared with.
    pub fn id(&self) -> &str {
        &self.key
    }
}

impl<R: Resource> Handle<R, Unsettled> {
    pub(crate) fn named(placeholder: &str, named: &'static str, owner: &Arc<()>) -> Self {
        Self::with(placeholder, named, owner)
    }
}

impl<R: Resource, S> Clone for Handle<R, S> {
    fn clone(&self) -> Self {
        Handle {
            owner: self.owner.clone(),
            key: self.key.clone(),
            named: self.named,
            attrs: self.attrs.clone(),
            outputs: self.outputs.clone(),
            state: PhantomData,
        }
    }
}

impl<R: Resource, S> Deref for Handle<R, S> {
    type Target = <R::Attrs as Attrs>::Outputs;

    fn deref(&self) -> &Self::Target {
        &self.outputs
    }
}

impl<R: Resource> fmt::Debug for Handle<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", R::TYPE, self.key)
    }
}

impl<R: Resource> fmt::Debug for Handle<R, Unsettled> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}(named by {})", R::TYPE, self.named)
    }
}

impl<R: Resource, S> Value for Handle<R, S> {
    type Text = String;

    fn to_input(&self) -> Input<Json> {
        self.attrs.to_input()
    }
}
