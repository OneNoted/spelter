//! What starts a function, chosen by the event its handler takes.

use std::future::Future;
use std::sync::Arc;

use lambda_http::{Body, Request, RequestExt, Response};
use lambda_runtime::{Context, Diagnostic, LambdaEvent};
use serde::Serialize;
use serde::de::DeserializeOwned;
use spelter::futures::future::{BoxFuture, LocalBoxFuture};
use spelter::prelude::*;
use spelter::{Bindings, Given};

use super::function::{Function, NoHandler, NoReply, serve_failed};

/// How the runtime reaches a handler: borrow what the function is given,
/// hand it one event, and get back what Lambda sends to the caller.
///
/// [`Trigger::serve`] is handed one and passes it to [`serve_events`].
pub type Respond<B, E, O> = Arc<
    dyn for<'a> Fn(&'a B, E) -> BoxFuture<'a, std::result::Result<O, Diagnostic>> + Send + Sync,
>;

/// What starts a function: the type of its handler's second argument.
///
/// `R` is what the function returns to a caller that invokes it directly.
/// A function started by a URL or a queue has no such caller, and leaves
/// it out.
///
/// - [`Request`]: HTTP, through a function URL, API Gateway or a load
///   balancer. Only such a function has [`url`](Function::url).
/// - [`sqs::Batch<Q>`](crate::sqs::Batch): messages from the queue `Q`.
/// - Any other `T: DeserializeOwned`: an invocation with `T` as JSON. The
///   function answers with `R`, and
///   [`lambda::Invoke`](crate::lambda) calls it with those types.
///
/// # A trigger of your own
///
/// A new kind of event is one implementation of this trait, beside the
/// type, in any crate, and an [`Answer`] for what its handler returns. It
/// can ask the function's role for what Lambda needs to deliver the event
/// ([`grant`](Trigger::grant)), declare what delivers it beside the
/// function ([`companions`](Trigger::companions)), and keep settings that
/// methods on the function set ([`Options`](Trigger::Options), changed
/// through [`Function::options_mut`] from an extension trait).
///
/// Every event Lambda delivers arrives as JSON, so
/// [`serve`](Trigger::serve) hands [`serve_events`] a function from that
/// JSON to the event. [`context`] then works inside the handler, and a
/// handler's error reaches the caller as [`diagnose`] names it.
///
/// The event type itself must not implement `Deserialize`. Any type that
/// does is already an event, one a caller invokes the function with (the
/// implementation for `T: DeserializeOwned` below), so implementing this
/// trait for it fails with E0119. Deserialize a private type and turn it
/// into the event in `serve`, as [`sqs::Batch`](crate::sqs::Batch) does:
///
/// ```
/// use serde::Deserialize;
/// use spelter::futures::future::LocalBoxFuture;
/// use spelter_aws::lambda::{self, Answer, Diagnostic, Respond, Trigger};
///
/// /// The time a schedule fired.
/// pub struct Tick {
///     pub time: String,
/// }
///
/// /// How a tick arrives.
/// #[derive(Deserialize)]
/// struct Scheduled {
///     time: String,
/// }
///
/// impl Trigger for Tick {
///     type Out = ();
///     type Options = ();
///
///     fn serve<B: Send + Sync + 'static>(
///         given: B,
///         respond: Respond<B, Self, ()>,
///     ) -> LocalBoxFuture<'static, spelter::Result<()>> {
///         lambda::serve_events(given, |event: Scheduled| Tick { time: event.time }, respond)
///     }
/// }
///
/// impl Answer<Tick> for spelter::Result<()> {
///     async fn answer(self) -> spelter::Result<(), Diagnostic> {
///         self.map_err(lambda::diagnose)
///     }
/// }
///
/// async fn tick(_deps: &(), tick: Tick) -> spelter::Result<()> {
///     println!("ticked at {}", tick.time);
///     Ok(())
/// }
///
/// let clock: lambda::Function<(), Tick> = lambda::Function::new("Clock").handler(tick);
/// # let _ = clock;
/// ```
///
/// # What every host follows
///
/// Lambda is the first host built this way, and others copy its shape.
/// These are the rules, for this trait and for a host's own:
///
/// 1. **Companions follow their parent.** What delivers an event is
///    declared in [`companions`](Trigger::companions), and is declared as
///    the function is: its removal policy, protection, adoption, provider,
///    local mode and renames. Its ID begins with the function's.
/// 2. **A trigger's grant goes under a reserved field.** What the role
///    needs for the event to arrive is placed beside the handler's
///    bindings under `@event`. A binding field cannot start with `@`, and
///    the running code drops those fields before it connects the
///    handler's bindings.
/// 3. **Handlers are found by the same rule at deploy and run time.** The
///    running artifact runs the program, settles the types it names as
///    the deployer does, and runs the resource whose ID the platform gives
///    it. A function the program only names is declared by both.
/// 4. **One handler per event type.** A function's code is a plain
///    function of its bindings and one event, and the event's type chooses
///    the trigger. Lambda takes one handler; a host with several takes one
///    for each type of event.
#[diagnostic::on_unimplemented(
    message = "a function whose handler takes `{Self}` cannot answer with `{R}`",
    label = "not an event a Lambda function can be started with",
    note = "an HTTP handler takes `lambda::Request`, and a queue consumer takes `sqs::Batch<Q>`",
    note = "a function invoked with JSON takes a type that implements `Deserialize`, and its reply type, which implements `Serialize`, is the third parameter of `lambda::Function`"
)]
pub trait Trigger<R = NoReply>: Sized + Send + 'static {
    /// What Lambda sends back for one event: what [`Answer::answer`]
    /// gives [`serve`](Trigger::serve). `()` for an event nothing waits on.
    type Out: Send + 'static;

    /// What a program can say about how this event reaches the function,
    /// beside the function's own props: for a queue, how messages are
    /// batched and what its subscription was called before. Methods on
    /// [`Function`] for this event set it. `()` for most events.
    type Options: Default + 'static;

    /// What the function's role must allow for Lambda to deliver this
    /// event. Most events need nothing.
    fn grant(cx: &Scope) -> Result<Given> {
        let _ = cx;
        Ok(Given::default())
    }

    /// Declare what delivers the event, beside the function. What is
    /// declared here follows the function: its policies, provider, local
    /// mode and renames (see [`Resource::companions`](spelter::Resource::companions)).
    /// Name it with the function's ID followed by what it is, as in
    /// `ConsumeSubscription`. Most events need nothing.
    fn companions<B>(cx: &Scope, function: &Handle<Function<B, Self, R>>, options: &Self::Options)
    where
        B: Bindings<Function> + Send + Sync,
        R: 'static,
    {
        let _ = (cx, function, options);
    }

    /// Run the Lambda runtime with this handler until the process ends.
    /// Pass `given` and `respond` to [`serve_events`] with a function from
    /// the event's JSON to the event.
    fn serve<B: Send + Sync + 'static>(
        given: B,
        respond: Respond<B, Self, Self::Out>,
    ) -> LocalBoxFuture<'static, Result<()>>;
}

/// What a handler of the event `E` returns: [`spelter::Result`], as on
/// every host. An error reaches a caller as [`diagnose`] names it.
///
/// - HTTP: `spelter::Result<T>`, where `T` is a response, a string, or
///   anything else `lambda_http` turns into one.
/// - A batch from a queue: `spelter::Result<()>`. See
///   [`sqs::Batch`](crate::sqs::Batch) for which messages are retried.
/// - JSON: `spelter::Result<R>`, where `R` is the function's reply.
#[diagnostic::on_unimplemented(
    message = "a handler of `{E}` cannot return `{Self}`",
    label = "not an answer to this event",
    note = "a handler returns `spelter::Result<T>`: an HTTP handler `spelter::Result<T>` where `T` is a response or a string, and a queue consumer `spelter::Result<()>`",
    note = "a function invoked with JSON returns `spelter::Result<R>`, and `R` is the third parameter of `lambda::Function`"
)]
pub trait Answer<E: Trigger<R>, R = NoReply>: Send + Sized {
    /// What Lambda sends back. Turn an error into what a caller is told
    /// with [`diagnose`].
    fn answer(self) -> impl Future<Output = std::result::Result<E::Out, Diagnostic>> + Send;
}

tokio::task_local! {
    static CONTEXT: Context;
}

/// The invocation the current handler is answering: its request ID, its
/// deadline, the function's ARN and the trace header. `None` outside a
/// handler.
///
/// ```no_run
/// # use spelter_aws::lambda;
/// async fn handle(_deps: &(), job: String) -> spelter::Result<String> {
///     let context = lambda::context().expect("inside a handler");
///     Ok(format!("{job} in {}", context.request_id))
/// }
/// ```
pub fn context() -> Option<Context> {
    CONTEXT.try_with(Clone::clone).ok()
}

async fn within<T>(context: Option<Context>, work: impl Future<Output = T>) -> T {
    match context {
        Some(context) => CONTEXT.scope(context, work).await,
        None => work.await,
    }
}

/// Only so that declaring a function without a handler fails with one
/// error, the one that says so. It is never served: such a function is not
/// a resource.
#[doc(hidden)]
impl Trigger for NoHandler {
    type Out = ();
    type Options = ();

    fn serve<B: Send + Sync + 'static>(
        _: B,
        _: Respond<B, Self, ()>,
    ) -> LocalBoxFuture<'static, Result<()>> {
        Box::pin(async { Err(spelter::Error::invalid("a function needs a handler")) })
    }
}

impl Trigger for Request {
    type Out = Response<Body>;
    type Options = ();

    fn serve<B: Send + Sync + 'static>(
        given: B,
        respond: Respond<B, Self, Self::Out>,
    ) -> LocalBoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let given = Arc::new(given);
            let service = lambda_http::service_fn(move |request: Request| {
                let (given, respond) = (given.clone(), respond.clone());
                let context = request.lambda_context_ref().cloned();
                async move { within(context, respond(&given, request)).await }
            });
            lambda_http::run(service).await.map_err(serve_failed)
        })
    }
}

impl<T> Answer<Request> for spelter::Result<T>
where
    T: lambda_http::IntoResponse + Send,
{
    async fn answer(self) -> std::result::Result<Response<Body>, Diagnostic> {
        match self {
            Ok(response) => Ok(response.into_response().await),
            Err(error) => Err(diagnose(error)),
        }
    }
}

impl<T, R> Trigger<R> for T
where
    T: DeserializeOwned + Send + 'static,
    R: Serialize + Send + 'static,
{
    type Out = R;
    type Options = ();

    fn serve<B: Send + Sync + 'static>(
        given: B,
        respond: Respond<B, Self, Self::Out>,
    ) -> LocalBoxFuture<'static, Result<()>> {
        serve_events(given, |event: T| event, respond)
    }
}

impl<E, R> Answer<E, R> for spelter::Result<R>
where
    E: Trigger<R, Out = R>,
    R: Serialize + Send,
{
    async fn answer(self) -> std::result::Result<R, Diagnostic> {
        self.map_err(diagnose)
    }
}

/// The type a caller is told a handler's error has when its kind is
/// [`ErrorKind::Other`](spelter::ErrorKind::Other), as for `bail!`.
pub const HANDLER_ERROR: &str = "HandlerError";

/// The error type Lambda reports for a handler's error of this kind. A
/// caller reads it back into the same kind, so a handler that returns
/// `Error::not_found(..)` gives its caller a `NotFound` error.
pub(crate) fn error_type(kind: spelter::ErrorKind) -> &'static str {
    use spelter::ErrorKind;
    match kind {
        ErrorKind::NotFound => "NotFound",
        ErrorKind::Conflict => "Conflict",
        ErrorKind::NotReady => "NotReady",
        ErrorKind::Invalid => "Invalid",
        _ => HANDLER_ERROR,
    }
}

/// The kind of a handler's error, from the type Lambda reported.
#[cfg(feature = "invoke")]
pub(crate) fn error_kind(error_type: &str) -> spelter::ErrorKind {
    use spelter::ErrorKind;
    match error_type {
        "NotFound" => ErrorKind::NotFound,
        "Conflict" => ErrorKind::Conflict,
        "NotReady" => ErrorKind::NotReady,
        "Invalid" => ErrorKind::Invalid,
        _ => ErrorKind::Other,
    }
}

/// What Lambda tells a caller about a handler's error: its type names the
/// error's [`kind`](spelter::Error::kind) (`NotFound`, `Conflict`,
/// `NotReady`, `Invalid`, or [`HANDLER_ERROR`] for any other), and its
/// message is the error's, with its context.
/// [`lambda::InvokeError`](crate::lambda) reads both back.
pub fn diagnose(error: spelter::Error) -> Diagnostic {
    Diagnostic {
        error_type: error_type(error.kind()).to_string(),
        error_message: error.to_string(),
    }
}

/// Serve events that arrive as JSON of the type `A`, which `decode` turns
/// into what the handler takes, until the process ends.
///
/// This is how every [`Trigger`] serves: each event runs `respond` with
/// what the function is given, and inside it [`context`] is the
/// invocation's.
pub fn serve_events<A, B, E, O>(
    given: B,
    decode: fn(A) -> E,
    respond: Respond<B, E, O>,
) -> LocalBoxFuture<'static, Result<()>>
where
    A: DeserializeOwned + Send + 'static,
    B: Send + Sync + 'static,
    E: Send + 'static,
    O: Serialize + Send + 'static,
{
    Box::pin(async move {
        let given = Arc::new(given);
        let service = lambda_runtime::service_fn(move |event: LambdaEvent<A>| {
            let (given, respond) = (given.clone(), respond.clone());
            async move {
                let LambdaEvent { payload, context } = event;
                within(Some(context), respond(&given, decode(payload))).await
            }
        });
        // Keep the runtime and a deeply nested user future out of the
        // enclosing future's layout. Allocate once per service.
        let runtime: LocalBoxFuture<'_, _> = Box::pin(lambda_runtime::run(service));
        runtime.await.map_err(serve_failed)
    })
}

#[cfg(test)]
mod tests {
    use super::{Diagnostic, HANDLER_ERROR, diagnose};

    #[test]
    fn a_handler_error_is_named_by_its_kind() {
        for kind in [
            spelter::ErrorKind::NotFound,
            spelter::ErrorKind::Conflict,
            spelter::ErrorKind::NotReady,
            spelter::ErrorKind::Invalid,
            spelter::ErrorKind::Other,
        ] {
            let named = diagnose(spelter::Error::new(kind, "no")).error_type;
            assert_eq!(super::error_kind(&named), kind, "{named}");
        }
        assert_eq!(
            diagnose(spelter::Error::not_found("no such job")).error_type,
            "NotFound"
        );
    }

    #[test]
    fn a_handler_error_is_named_for_callers() {
        let error = spelter::Error::msg("the queue is full").context("publishing");
        assert_eq!(
            diagnose(error),
            Diagnostic {
                error_type: HANDLER_ERROR.into(),
                error_message: "publishing: the queue is full".into(),
            }
        );
    }
}
