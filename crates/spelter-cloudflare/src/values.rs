//! What a Worker gets for the values a program declares once: a variable,
//! as a plain text binding, and a secret, as a secret binding uploaded with
//! the Worker.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::worker::{Request, Response, Worker};
//!
//! vars! {
//!     /// The longest note, in bytes.
//!     pub MaxNoteBytes: usize = 4096;
//! }
//!
//! spelter::secret! {
//!     /// Whoever sends this token may write notes.
//!     pub WriteToken = "NOTES_WRITE_TOKEN";
//! }
//!
//! declare! {
//!     pub Api: Worker<ApiDeps> = Worker::new("Api").handler(fetch);
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     max_note_bytes: Var<MaxNoteBytes>,
//!     token: SecretValue<WriteToken>,
//! }
//!
//! async fn fetch(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     let sent = request.headers().get("authorization").and_then(|v| v.to_str().ok());
//!     if sent != Some(&format!("Bearer {}", deps.token.expose())) {
//!         return Ok(Response::error("writing needs the write token", 401));
//!     }
//!     let note = request.text().await?;
//!     if note.len() > *deps.max_note_bytes {
//!         return Ok(Response::error("too long", 413));
//!     }
//!     Ok(Response::ok("saved"))
//! }
//! ```
//!
//! The variable is the plain text binding `MAX_NOTE_BYTES`: the plan shows
//! its value, and so does the Worker's settings. The secret is the secret
//! binding `WRITE_TOKEN`. Its value is read from the deployer's environment
//! when the stack is deployed and travels only in the upload, as a
//! `secret_text` binding, the way `wrangler deploy --secrets-file` sends
//! one. Cloudflare keeps it encrypted and never returns it. The plan, state,
//! the digest of the upload and its annotation name the secret and never
//! hold its value. In local development it is written to a `.dev.vars`
//! file beside the Worker's generated configuration, readable by its owner
//! alone, which is where local Wrangler reads secrets.

use spelter::{
    BindingContract, Bindings, Grant, Input, Scope, Secret, SecretSource, SecretValue, Var,
    Variable,
};

use crate::binding::Allow;
use crate::worker::{Env, Worker};

/// The kind of upload binding that carries a secret.
pub(crate) const SECRET_TEXT: &str = "secret_text";

/// A variable is a plain text binding named after its declaration, whose
/// text the plan shows.
impl<V: Variable> Bindings<Worker> for Var<V> {
    const CONTRACT: BindingContract = BindingContract::Label(V::KIND);
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = Var::<V>::name();
        Ok(
            Grant::new("Cloudflare.Var", name.clone()).allow(Allow::binding(
                &name,
                "plain_text",
                [("text", Input::from(Var::<V>::text(cx.info())?).erase())],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let text = env
            .var(&name)
            .map_err(|error| {
                spelter::Error::invalid(format!("the variable {name} is missing: {error}"))
            })?
            .to_string();
        Var::parse(&text)
    }
}

/// A secret is a secret binding named after its declaration, uploaded
/// with the Worker. What the plan and state hold is the secret's name.
impl<S: SecretSource> Bindings<Worker> for SecretValue<S> {
    const CONTRACT: BindingContract = BindingContract::Label("secret");
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = SecretValue::<S>::name();
        Ok(
            Grant::new("Cloudflare.Secret", name.clone()).allow(Allow::binding(
                &name,
                SECRET_TEXT,
                [("text", Input::<Secret<String>>::named::<S>().erase())],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let value = env.secret(&name).map_err(|error| {
            spelter::Error::invalid(format!("the secret {name} is missing: {error}"))
        })?;
        Ok(SecretValue::new(value.to_string()))
    }
}
