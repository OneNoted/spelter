//! Bindings connect a resource to the function that uses it.
//!
//! What a function may touch is a type. Each field is one capability on one
//! resource:
//!
//! ```ignore
//! #[derive(Bindings)]
//! struct Api {
//!     read: s3::GetObject<Notes>,
//!     write: s3::PutObject<Notes>,
//! }
//!
//! async fn serve(api: &Api, request: Request) -> Result<Response<Body>, lambda::Error> {
//!     let note = api.read.get("shopping").await?;
//!     // ...
//! }
//! ```
//!
//! That struct is used twice. While the stack is planned, spelter walks its
//! fields to learn what the function needs: the bucket to create, the IAM
//! statements, the environment variables. Inside the deployed function it
//! builds the struct, with a real client per field, and hands it to the
//! handler.
//!
//! Three things follow from the types alone:
//!
//! - A client only has the operations its field was granted.
//!   `api.read.put(...)` does not compile.
//! - Clients exist only inside the deployed function. Nothing can call AWS
//!   through one while the stack is being planned, because at that point
//!   there is no value of the struct.
//! - Declaring the function requires the stack to hold the provider of
//!   every resource the struct names.

use std::future::Future;
use std::sync::Mutex;

use crate::error::Result;
use crate::provider::Has;
use crate::resource::{Captured, Declaration, Declare, Handle, Resource, StackInfo};
use crate::scope::Scope;

/// A resource that runs code: a Lambda function, a Worker, a container.
pub trait Host: Resource {
    /// What the platform hands the running code, for example its
    /// environment variables and credentials.
    type Env: 'static;
}

/// The plan-time side of a binding: declare what is needed and record what
/// the host must be given.
pub struct Attach<'a, H: Host, P> {
    scope: &'a Scope<P>,
    bindings: &'a Mutex<Vec<H::Binding>>,
}

impl<H: Host, P> Attach<'_, H, P> {
    /// The stack and stage being planned.
    pub fn stack(&self) -> &StackInfo {
        self.scope.info()
    }

    /// Declare a resource the host needs. See [`Scope::add`].
    pub fn add<D: Declaration<P>>(&self, declaration: D) -> Handle<D::Resource> {
        self.scope.add(declaration)
    }

    /// Declare the resource a type stands for, and get its handle.
    pub fn declare<D: Declare>(&self) -> Handle<D::Resource>
    where
        P: Has<<D::Resource as Resource>::Provider>,
    {
        self.scope.add(D::declare(self.scope.info()))
    }

    /// Record something the host must be given: environment variables,
    /// IAM statements, whatever the host's binding type holds.
    pub fn attach(&self, binding: H::Binding) {
        self.bindings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(binding);
    }
}

/// The runtime side of a binding: what the platform handed the running
/// code.
pub struct Connect<'a, H: Host> {
    stack: &'a StackInfo,
    env: &'a H::Env,
}

impl<H: Host> Connect<'_, H> {
    /// The stack and stage this code was deployed for.
    pub fn stack(&self) -> &StackInfo {
        self.stack
    }

    /// What the platform handed the running code.
    pub fn env(&self) -> &H::Env {
        self.env
    }

    /// The logical ID of the resource a type stands for. Bindings derive
    /// names from it in both phases, which is how the deployed code finds
    /// what the deploy gave it without any shared state.
    pub fn id_of<D: Declare>(&self) -> String {
        D::declare(self.stack).meta().id.clone()
    }
}

/// What a function is given: one capability, or a struct or tuple of them.
///
/// `H` is the kind of function that can hold it and `P` the providers of
/// the stack it is declared on. A binding for Lambda functions cannot be
/// held by a Worker, and a binding that declares an S3 bucket cannot be
/// used on a stack without the AWS provider. Both are compile errors.
///
/// Derive it for a struct whose fields are bindings with
/// `#[derive(Bindings)]`. Implement it by hand to give a function state
/// that is not a binding, such as a connection pool built at cold start.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not something a `{H}` can be given on this stack",
    label = "not a binding a `{H}` can hold with providers `{P}`",
    note = "every field must be a binding for this kind of function, and the stack must hold the provider of each resource the bindings name",
    note = "for a struct of bindings, add `#[derive(Bindings)]`"
)]
pub trait Bindings<H: Host, P>: Sized + 'static {
    /// While the stack is planned: declare the resources this needs and
    /// [`attach`](Attach::attach) what the host must be given.
    fn attach(cx: &Attach<'_, H, P>) -> Result<()>;

    /// Inside the deployed host: build the value from what the platform
    /// handed the code.
    fn connect(cx: &Connect<'_, H>) -> impl Future<Output = Result<Self>>;
}

impl<H: Host, P> Bindings<H, P> for () {
    fn attach(_: &Attach<'_, H, P>) -> Result<()> {
        Ok(())
    }

    async fn connect(_: &Connect<'_, H>) -> Result<Self> {
        Ok(())
    }
}

macro_rules! tuple_bindings {
    ($($name:ident),+) => {
        impl<H: Host, P, $($name: Bindings<H, P>),+> Bindings<H, P> for ($($name,)+) {
            fn attach(cx: &Attach<'_, H, P>) -> Result<()> {
                $($name::attach(cx)?;)+
                Ok(())
            }

            async fn connect(cx: &Connect<'_, H>) -> Result<Self> {
                Ok(($($name::connect(cx).await?,)+))
            }
        }
    };
}

tuple_bindings!(A);
tuple_bindings!(A, B);
tuple_bindings!(A, B, C);
tuple_bindings!(A, B, C, D);
tuple_bindings!(A, B, C, D, E);
tuple_bindings!(A, B, C, D, E, F);
tuple_bindings!(A, B, C, D, E, F, G);
tuple_bindings!(A, B, C, D, E, F, G, I);

/// Work out what `B` needs, for the plan-time half of a host's
/// [`Hooks`](crate::Hooks): declare its resources on `scope` and return
/// what it attached, serialized.
#[doc(hidden)]
pub fn plan_bindings<H: Host, P, B: Bindings<H, P>>(scope: &Scope<P>) -> Result<Vec<Captured>> {
    let bindings = Mutex::new(Vec::new());
    // Types that name a resource are declared at the root of the stack, so
    // the name a binding derives does not depend on where the function is.
    let root = scope.root();
    B::attach(&Attach {
        scope: &root,
        bindings: &bindings,
    })?;
    let bindings = bindings
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    bindings.iter().map(Captured::capture).collect()
}

/// Build `B` inside the deployed host, for the runtime half of a host's
/// [`Hooks`](crate::Hooks).
#[doc(hidden)]
pub async fn connect_bindings<H: Host, P, B: Bindings<H, P>>(
    scope: &Scope<P>,
    env: &H::Env,
) -> Result<B> {
    B::connect(&Connect {
        stack: scope.info(),
        env,
    })
    .await
}
