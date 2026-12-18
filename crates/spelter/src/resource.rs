//! Resources: named things in a cloud that spelter manages.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;

use futures::future::LocalBoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value as Json;
use spelter_core::{Data, Result};

use crate::binding::Given;
#[cfg(not(spelter_function))]
use crate::provider::Provider;
#[cfg(not(spelter_function))]
use crate::registry::Manages;
use crate::scope::Scope;
use crate::value::{Input, Output, Pending, Value};

/// How to handle an object when it leaves the stack or is replaced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemovalPolicy {
    /// Delete the physical object.
    #[default]
    Destroy,
    /// Forget the object and leave it in place.
    Retain,
    /// Refuse the removal or replacement.
    Protect,
}

/// What a program says about one resource: its ID and its props.
///
/// Resource types hold one and fill it in through their setters. Programs
/// do not use it directly.
#[derive(Clone, Default)]
pub struct Declaration {
    pub(crate) id: String,
    pub(crate) removal: Option<RemovalPolicy>,
    /// The program said [`Destroy`](RemovalPolicy::Destroy) on this
    /// resource itself, or on the resource it goes with: it may be deleted
    /// with whatever it holds. A scope's policy or a type's default is not
    /// that word, and a declaration keeps this once those are applied.
    pub(crate) destroys: bool,
    /// The program said [`Retain`](RemovalPolicy::Retain) on this resource
    /// itself, or on the resource it goes with: it keeps the object, even
    /// in a dev session, which deletes everything else it declares.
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
    /// A declaration with this ID and no props.
    pub fn new(id: impl Into<String>) -> Self {
        Declaration {
            id: id.into(),
            ..Self::default()
        }
    }

    /// Attach bindings when a host expands into several ordinary resources.
    /// The default implementation of [`Resource::given`] supplies these grants.
    pub fn bind(&mut self, given: Given) {
        self.given = given;
    }

    /// Set one prop.
    pub fn set<T>(&mut self, name: &str, value: impl Into<Input<T>>) {
        self.props.insert(name.to_string(), value.into().pending);
    }

    /// The ID: the name of the resource within its scope.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The removal policy the program chose on this resource itself, if it
    /// chose one. Where it did not, the scope's policy and the type's
    /// [`default_removal`](Resource::default_removal) decide when it is
    /// added.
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
/// Implement it with [`#[spelter::resource]`](crate::resource), which
/// turns a struct of props into three things: the declaration a program
/// writes (`Bucket::new("Photos").force_destroy(true)`), the props a
/// provider reads (`BucketProps`), and, if any prop is a secret, the
/// secrets a provider is handed while applying (`BucketSecrets`).
pub trait Resource: Sized + 'static {
    /// The type name, for example `AWS.S3.Bucket`. It is recorded in state.
    const TYPE: &'static str;

    /// The package the type comes from. It is recorded in state, so that
    /// an error about a type the program no longer knows can say what to
    /// add back.
    const ORIGIN: &'static str;

    /// The props as a provider reads them: every value filled in. It never
    /// holds a secret, so it can be rebuilt from state.
    type Props: DeserializeOwned + Send + Sync + 'static;

    /// The props that are secrets. A provider is handed them only while
    /// applying. `()` for a resource without any.
    type Secrets: Send + Sync + 'static;

    /// What the resource reports back once deployed.
    type Attrs: Attrs;

    /// What manages this kind of resource. A stack builds one with
    /// `Default` the first time such a resource is declared, unless the
    /// program handed it one with `Stack::provide`.
    #[cfg(not(spelter_function))]
    type Provider: Provider<Self> + Manages;

    /// What manages this kind of resource. A program built to run as a
    /// function names the type and never uses it.
    #[cfg(spelter_function)]
    type Provider;

    /// What the program declared.
    fn declaration(&self) -> &Declaration;

    /// What the program declared, mutably.
    fn declaration_mut(&mut self) -> &mut Declaration;

    /// Pick the secret props out of the filled-in props.
    fn secrets(props: Data) -> Result<Self::Secrets>;

    /// Props that cannot change in place: a known change to any of them
    /// replaces the resource unless the provider's `plan` says otherwise.
    fn immutable_props() -> &'static [&'static str] {
        &[]
    }

    /// The removal policy this resource has when the program chooses none
    /// for it. A resource whose contents cannot be recreated, such as a
    /// volume, answers [`Retain`](RemovalPolicy::Retain), and is then kept
    /// when it is removed, replaced or its stage is destroyed.
    ///
    /// A scope's policy only makes it stronger: a scope that protects
    /// protects it, and a scope that destroys does not destroy it. To
    /// delete such a resource, say so on the resource itself, with
    /// [`ResourceExt::destroy`].
    fn default_removal(&self) -> RemovalPolicy {
        RemovalPolicy::Destroy
    }

    /// What the resource's code is given. Only resources that run code
    /// have anything to say; they answer with [`Given::of`].
    fn given(&self, cx: &Scope) -> Result<Given> {
        let _ = cx;
        Ok(self.declaration().given.clone())
    }

    /// Run as this resource inside the deployed process. Only resources
    /// that run code do.
    fn run(self) -> Option<Run> {
        None
    }

    /// Declare the resources that go with this one, on `cx`. `this` is its
    /// handle.
    ///
    /// [`Scope::add`] calls this after declaring the resource itself. A
    /// Lambda function that consumes a queue declares its event source
    /// mapping here. Most resources have none.
    ///
    /// A companion follows the resource it goes with, its parent, as the
    /// parent was declared once its scope's policies were applied:
    ///
    /// - It has the parent's removal policy, protection, adoption and local
    ///   mode, and, when the same kind of provider manages both, the
    ///   parent's provider configuration. A retained function keeps its
    ///   mapping, and a function in another account or in local mode has
    ///   its mapping there too. A companion may not choose any of these
    ///   for itself: setting one to something else is an error.
    /// - Its ID begins with the parent's ID, and the rest of it names the
    ///   companion, as in `ConsumeSubscription` for `Consume`. Each former
    ///   ID of the parent gives the companion the former ID with the same
    ///   rest, so renaming the parent renames the companion and keeps its
    ///   history. A companion may add former IDs of its own, for when only
    ///   its own name changed.
    ///
    /// `cx` is otherwise the scope the parent was added to: a capability
    /// that a companion names by type is settled from there, as the
    /// parent's own capabilities are.
    ///
    /// # What every host that runs code follows
    ///
    /// Lambda is the first host built this way (`spelter_aws::lambda::Trigger`),
    /// and the others copy its shape. A resource that runs code follows four
    /// rules:
    ///
    /// 1. **Companions follow their parent.** What delivers an event to the
    ///    code, such as an event source mapping, is declared here and never
    ///    beside the resource by hand, and follows it as described above.
    /// 2. **A trigger's grant goes under a reserved field.** What the host
    ///    needs for an event to reach the code is joined to the handler's
    ///    bindings in [`given`](Resource::given) with [`Given::nest`] under
    ///    a field that starts with `@`. [`Grant::field`](crate::Grant::field)
    ///    refuses such names, so the running code can drop those fields
    ///    before it connects the handler's bindings and lose nothing.
    /// 3. **Handlers are found by the same rule at deploy and run time.** The
    ///    running artifact evaluates the program with
    ///    [`App::serve`](crate::App::serve), which settles the declared types
    ///    the program names as the deployer does, and runs the resource whose
    ///    ID the platform gives it through [`run`](Resource::run). A host
    ///    finds its handler no other way, so a function the program only
    ///    names is found as it was deployed.
    /// 4. **One handler per event type.** Code is given as plain functions
    ///    of the bindings and one event, and the event's type chooses what
    ///    starts it. A resource takes at most one handler for each type of
    ///    event.
    fn companions(&self, cx: &Scope, this: &Handle<Self>) {
        let _ = (cx, this);
    }
}

/// The ID in the stack that `old`, a former ID given to the resource
/// `id`, names: relative to the resource's scope, or from the root of the
/// stack after a leading slash.
pub(crate) fn former_id(id: &str, old: &str) -> String {
    if let Some(absolute) = old.strip_prefix('/') {
        absolute.to_string()
    } else if let Some((parent, _)) = id.rsplit_once('/') {
        format!("{parent}/{old}")
    } else {
        old.to_string()
    }
}

/// A resource's code, ready to run inside the deployed process until it
/// ends.
pub type Run = Box<dyn FnOnce() -> LocalBoxFuture<'static, Result<()>> + Send>;

/// Options every resource declaration accepts.
pub trait ResourceExt: Resource {
    /// The ID: the name of the resource within its scope.
    fn id(&self) -> &str {
        &self.declaration().id
    }

    /// Select a configuration registered with `Stack::provide_as`.
    fn provider(mut self, name: impl Into<String>) -> Self {
        self.declaration_mut().provider = Some(name.into());
        self
    }

    /// Deploy this resource through the local provider registered on the stack.
    fn local(mut self) -> Self {
        self.declaration_mut().local = Some(true);
        self
    }

    /// Use the normal provider, even in a local scope.
    fn remote(mut self) -> Self {
        self.declaration_mut().local = Some(false);
        self
    }

    /// Claim state under a previous ID relative to the current scope.
    /// Call repeatedly with the most recent ID first. A leading slash
    /// starts from the stack root, as in `/legacy/Logs`.
    fn renamed_from(mut self, previous: impl Into<String>) -> Self {
        self.declaration_mut().former.push(previous.into());
        self
    }

    /// Take over an existing object at this resource's physical address.
    fn adopt(self) -> Self {
        self.adopt_if(true)
    }

    /// Set adoption for this resource. Passing false refuses to take over
    /// an object this stack did not create, even if the deploy uses
    /// `--adopt`. An object that an earlier deploy or destroy of this stack
    /// and stage kept, as its provider can tell, is still taken back with
    /// `--adopt`. Omit this call to inherit the deploy flag.
    fn adopt_if(mut self, adopt: bool) -> Self {
        self.declaration_mut().adopt = Some(adopt);
        self
    }

    /// Refuse deletion or replacement. To remove a protected object,
    /// first deploy the same resource without protection.
    fn protect(self) -> Self {
        self.protect_if(true)
    }

    /// Protect this resource conditionally, for example only in production.
    /// Passing false leaves the existing or inherited policy in effect.
    fn protect_if(mut self, protect: bool) -> Self {
        if protect {
            self.declaration_mut().removal = Some(RemovalPolicy::Protect);
        }
        self
    }

    /// Keep the cloud object when this resource is removed from the stack or
    /// the stack is destroyed. spelter forgets it either way.
    fn retain(self) -> Self {
        self.retain_if(true)
    }

    /// Retain when true, destroy when false, as [`destroy`](Self::destroy)
    /// says it.
    fn retain_if(mut self, retain: bool) -> Self {
        self.declaration_mut().removal = Some(if retain {
            RemovalPolicy::Retain
        } else {
            RemovalPolicy::Destroy
        });
        self
    }

    /// Delete the cloud object when this resource is removed from the
    /// stack or the stack is destroyed, overriding a retention default,
    /// together with whatever the service deletes along with it, including
    /// what the stack never declared, such as what is in a Kubernetes
    /// namespace. Without this word on the resource itself, a plan that
    /// would delete what the stack does not declare is refused. State
    /// records it, so deploy it before destroying the stage.
    fn destroy(self) -> Self {
        self.retain_if(false)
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

    /// The public fields a provider can inspect without recovering generated
    /// credentials. This is Self unless the struct contains Secret fields.
    type Public: Serialize + DeserializeOwned + Clone + Send + Sync + 'static;

    /// Top-level attributes. Omitted forecasts stay unknown until apply.
    const FIELDS: &'static [&'static str] = &[];

    /// Generated fields that need authenticated storage.
    const PRIVATE: &'static [&'static str] = &[];

    /// Preserve secret markings when reporting generated attributes.
    fn into_data(self) -> Result<Data> {
        Ok(Data::from(serde_json::to_value(self)?))
    }

    /// Split an output of the whole attributes into one output per field.
    fn outputs(attrs: &Output<Self>) -> Self::Outputs;
}

/// The stack and stage a program is running for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackInfo {
    /// The name of the stack.
    pub name: String,
    /// The stage, for example `prod` or `dev_sam`.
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

    /// The name the program gave the declaration: `Notes` for
    /// `declare! { pub Notes: ... }`. A host that names what its code is
    /// given after what it reaches, such as a Worker's binding, uses it.
    /// Empty for a resource declared inline.
    const NAME: &'static str = "";

    /// The declaration: the ID and the props. `stack` says which stack and
    /// stage it is for, to vary props by stage.
    fn declare(self, stack: &StackInfo) -> Self::Resource;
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
/// }
/// ```
#[macro_export]
macro_rules! declare {
    () => {};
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

            // A builder that is not yet the resource, such as a Worker
            // with its handlers, turns into it here.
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

/// A resource declared on a stack.
///
/// It dereferences to the resource's attributes as outputs, so
/// `bucket.name` is an `Output<String>` that can be passed to another
/// resource.
///
/// `S` says whether the program knows which resource it is yet. A handle
/// from [`Scope::add`](crate::Scope::add), [`Scope::lookup`](crate::Scope::lookup)
/// or [`Scope::reference`](crate::Scope::reference) is [`Settled`]: it has an
/// [`id`](Handle::id). A handle from [`Scope::resolve`](crate::Scope::resolve)
/// is [`Unsettled`]: which resource a declared type names is decided when the
/// program has finished, so it has the outputs and no ID. Its outputs point at
/// the right resource once that is decided.
pub struct Handle<R: Resource, S = Settled> {
    pub(crate) owner: Arc<()>,
    /// The ID, or for an unsettled handle the placeholder that stands for
    /// it until the program has finished.
    key: Arc<str>,
    /// What an unsettled handle names: the declared type.
    named: &'static str,
    attrs: Output<R::Attrs>,
    outputs: Arc<<R::Attrs as Attrs>::Outputs>,
    state: PhantomData<fn() -> S>,
}

/// A [`Handle`] whose resource is known: one the program added, looked up
/// or referenced by ID.
pub enum Settled {}

/// A [`Handle`] that a capability got by naming a declared type with
/// [`Scope::resolve`](crate::Scope::resolve). The resource is decided when
/// the program has finished, so the handle has outputs and no ID.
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

    /// The ID, or the placeholder that stands for it in what the program
    /// declares until the program has finished. Never shown to a user.
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    /// All attributes as one output.
    pub fn attrs(&self) -> Output<R::Attrs> {
        self.attrs.clone()
    }
}

impl<R: Resource> Handle<R> {
    pub(crate) fn new(id: &str, owner: &Arc<()>) -> Self {
        Self::with(id, "", owner)
    }

    /// The resource's ID within the stack: the scope path and the ID it
    /// was declared with.
    pub fn id(&self) -> &str {
        &self.key
    }
}

impl<R: Resource> Handle<R, Unsettled> {
    /// What the declared type `named` names, standing for it as
    /// `placeholder` until the program has finished.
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

/// An unsettled handle shows the type that names it: it has no ID yet.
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
