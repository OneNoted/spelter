//! What the engine asks of a provider, and of the program.
//!
//! These are contracts, kept apart from the engine that calls them: a
//! program built to run as a function knows them and does not carry the
//! engine.
//!
//! Everything here is data in and data out, so a provider or a program in
//! another language can answer the same questions over a wire.

use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

use crate::data::{Data, Hidden};
use crate::document::Inputs;
use crate::error::Result;
use crate::expr::SecretRef;
use crate::naming::{NameOptions, physical_name};
use crate::seal::{Opaque, Partial, Seal, Sealed};

/// A future an object-safe trait can return.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Which instance of which resource a request is about.
#[derive(Clone, Copy, Debug)]
pub struct Identity<'a> {
    /// The name of the stack.
    pub stack: &'a str,
    /// The stage.
    pub stage: &'a str,
    /// The resource's ID.
    pub id: &'a str,
    /// Identifies the instance. It is the same on every call until the
    /// resource is replaced, and the replacement gets a new one.
    pub instance: &'a str,
    /// ID that generated this object's physical name before any logical moves.
    pub naming_id: Option<&'a str>,
}

impl Identity<'_> {
    /// A name for the cloud object: `{stack}-{id}-{stage}-{suffix}`. It is
    /// the same on every call for one instance, so a retried create finds
    /// what an earlier attempt made.
    pub fn physical_name(&self) -> String {
        self.physical_name_with(&NameOptions::default())
    }

    /// [`Identity::physical_name`] shaped for a service's naming rules.
    pub fn physical_name_with(&self, options: &NameOptions) -> String {
        physical_name(
            self.stack,
            self.stage,
            self.naming_id.unwrap_or(self.id),
            self.instance,
            options,
        )
    }
}

/// The last confirmed deploy of a resource.
#[derive(Clone, Copy, Debug)]
pub struct Prior<'a> {
    /// The inputs it was deployed with. Secrets are fingerprints.
    pub inputs: &'a Inputs<Seal>,
    /// The attributes the provider reported.
    pub attrs: &'a Value,
}

/// Find a resource in the cloud.
#[derive(Clone, Copy, Debug)]
pub struct Observe<'a> {
    /// Which resource.
    pub identity: Identity<'a>,
    /// Its props, with secrets as fingerprints.
    pub props: &'a Sealed,
    /// The attributes last reported for it, if any were. They may be out
    /// of date, and they are missing after a crash. Finding the resource
    /// must not depend on them.
    pub attrs: Option<&'a Value>,
}

/// What [`Provider::observe`] found.
#[derive(Clone, Debug)]
pub struct Observed {
    /// The resource's attributes as they are now.
    pub attrs: Value,
    /// True if this stack created it. The engine refuses to take over
    /// anything else unless adoption was asked for.
    pub owned: bool,
}

/// One value that differs from the last deploy.
#[derive(Clone, Debug, PartialEq)]
pub struct Difference {
    /// Where the value is: `props.size`, `given.read.allow`.
    pub path: String,
    /// False if the new value is not known yet, so it may or may not differ.
    pub known: bool,
}

/// Ask what applying new inputs would do.
#[derive(Clone, Copy, Debug)]
pub struct PlanRequest<'a> {
    /// Whether the declared policy guards destructive in-place updates.
    pub protected: bool,
    /// Which resource. For a create or a replacement, the new instance.
    pub identity: Identity<'a>,
    /// The last confirmed deploy. `None` when the resource is being
    /// created or replaced.
    pub prior: Option<Prior<'a>>,
    /// What it should have, as far as that is known.
    pub inputs: &'a Inputs<Opaque>,
    /// What differs from `prior`.
    pub differences: &'a [Difference],
}

/// What new inputs do to a deployed resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The cloud does not need to be touched.
    None,
    /// Update the resource in place.
    Update,
    /// Create a new resource and delete the old one.
    Replace {
        /// Delete the old resource before creating the new one, for
        /// resources that cannot exist twice.
        delete_first: bool,
    },
}

/// What [`Provider::plan`] answers.
#[derive(Clone, Debug)]
pub struct Planned {
    /// What the new inputs do. Ignored when there is no prior deploy.
    pub effect: Effect,
    /// What the attributes will be afterwards, as far as that is certain.
    /// Whatever is left unknown is shown as known after the deploy, and
    /// whatever depends on it is planned as "may change".
    pub attrs: Partial,
}

/// Make a resource match its inputs.
#[derive(Clone, Copy, Debug)]
pub struct Apply<'a> {
    /// Allow the provider to guard destructive in-place changes.
    pub protected: bool,
    /// Previously generated attributes restored during an in-place update.
    pub previous: Option<&'a Data>,
    /// Which resource.
    pub identity: Identity<'a>,
    /// What it should have. Nothing is unknown here.
    pub inputs: &'a Inputs<Hidden>,
    /// The last confirmed deploy, when this is an update.
    pub prior: Option<Prior<'a>>,
    /// The attributes last reported or observed for this instance, if any.
    pub attrs: Option<&'a Value>,
}

/// Delete a resource.
#[derive(Clone, Copy, Debug)]
pub struct Delete<'a> {
    /// Which resource.
    pub identity: Identity<'a>,
    /// The props it was deployed with, with secrets as fingerprints.
    pub props: &'a Sealed,
    /// The attributes last reported for it. Missing if the create was
    /// never confirmed, so deleting must not depend on them.
    pub attrs: Option<&'a Value>,
}

/// Manages one kind of resource.
///
/// Every method must be safe to call again after it failed or its answer
/// was lost. The engine retries a call that fails with
/// [`ErrorKind::NotReady`](crate::ErrorKind::NotReady).
pub trait Provider: Send + Sync + 'static {
    /// Enumerate all visible objects in the provider's ambient scope.
    /// Providers without a native listing API return an empty list.
    fn list(&self) -> BoxFuture<'_, Result<Vec<Value>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Whether this type returns private attributes requiring encrypted state.
    fn generates_secrets(&self) -> bool {
        false
    }
    /// Previously used type names that this provider can still reconcile.
    fn aliases(&self) -> &'static [&'static str] {
        &[]
    }
    /// Increment to reapply a resource once after a provider change.
    fn version(&self) -> u32 {
        0
    }

    /// Attributes that can be reserved without any side effects. These
    /// must remain equal when a binding cycle is reconciled.
    fn stable_identity(&self, _identity: Identity<'_>) -> Option<Value> {
        None
    }

    /// Which physical object would these inputs address? Two generations
    /// of the same logical resource with equal keys cannot coexist.
    /// Override this for providers whose names can be chosen by the user.
    /// This address is public in plans. Do not include credentials or secret fingerprints.
    fn physical_key(&self, identity: Identity<'_>, _props: &Sealed) -> Result<String> {
        Ok(identity.instance.to_owned())
    }

    /// Look for the resource in the cloud, from its identity and props.
    fn observe<'a>(&'a self, request: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>>;

    /// Say what applying new inputs would do, without doing it.
    fn plan<'a>(&'a self, request: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>>;

    /// Make the cloud match the inputs, whatever is there now, and report
    /// the attributes.
    fn apply<'a>(&'a self, request: Apply<'a>) -> BoxFuture<'a, Result<Data>>;

    /// Delete the resource. One that is already gone is a success, and so
    /// is failing with [`ErrorKind::NotFound`](crate::ErrorKind::NotFound).
    fn delete<'a>(&'a self, request: Delete<'a>) -> BoxFuture<'a, Result<()>>;
}

/// What the engine asks the program while it works.
///
/// A program in Rust answers with function calls. A program in another
/// language answers over a wire.
pub trait Program: Send + Sync {
    /// Check whether an action's last output is still usable, for example
    /// after a build directory was removed.
    fn action_valid(&self, _id: &str, _result: &Value) -> Result<bool> {
        Ok(true)
    }

    /// Execute an action during apply. The input is fully resolved.
    fn action<'a>(&'a self, id: &'a str, _input: Data) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            Err(crate::Error::invalid(format!(
                "the program has no action {id}"
            )))
        })
    }

    /// Apply one of the program's functions. The same arguments must give
    /// the same result: state stores the result, never the function.
    fn call<'a>(&'a self, closure: u32, args: Vec<Data>) -> BoxFuture<'a, Result<Data>>;

    /// The value of a secret the document names.
    fn secret<'a>(&'a self, secret: &'a SecretRef) -> BoxFuture<'a, Result<Value>>;
}
