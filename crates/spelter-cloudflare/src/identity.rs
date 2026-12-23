//! A Worker's identity: the ID Cloudflare gives it, by which another cloud can
//! trust it before it has any code.
//!
//! Cloudflare signs requests for a Worker that has a
//! [federated credential](https://developers.cloudflare.com/workers/configuration/federated-credentials/),
//! and the other side trusts the ID the Worker has. A binding that needs the ID
//! asks for it with [`of`]. The Worker then comes with an [`Identity`], which
//! makes it without code first, so what trusts it can be there before the code.
//! What trusts it is declared with [`beside`].

use std::cell::RefCell;

use spelter::{Handle, Resource, Scope};

#[spelter::attrs]
pub struct IdentityAttrs {
    /// Cloudflare's own, 32 hexadecimal digits. A Worker that is deleted and
    /// made again has another.
    pub id: String,
    pub name: String,
    /// `None` in local Wrangler.
    pub account_id: Option<String>,
    /// Who signs for the account's Workers, without `https://`. Local Wrangler
    /// signs nothing.
    pub issuer: String,
    /// What the issuer calls the Worker, made from its ID.
    pub subject: String,
}

impl IdentityAttrs {
    // https://developers.cloudflare.com/workers/configuration/federated-credentials/
    #[cfg(not(spelter_function))]
    pub(crate) fn new(id: String, name: String, account_id: Option<String>) -> Self {
        IdentityAttrs {
            issuer: issuer(account_id.as_deref().unwrap_or("local")),
            subject: format!("worker:{id}"),
            id,
            name,
            account_id,
        }
    }
}

#[cfg(not(spelter_function))]
pub(crate) fn issuer(account_id: &str) -> String {
    format!("oidc.cloudflare.com/accounts/{account_id}/federated")
}

/// The Worker itself, under its own name and with its own tags, before it has
/// code. It finds a Worker that is there already and changes nothing on it.
/// Deleting the Worker is the Worker's own.
#[spelter::resource("Cloudflare.Worker.Identity", attrs = IdentityAttrs, provider = crate::Cloudflare)]
pub struct Identity {
    /// The Worker's ID in the program.
    #[prop(required)]
    pub worker: String,
    /// The name of its script.
    #[prop(required, immutable)]
    pub name: String,
    /// The tag that marks the script as this Worker's.
    #[prop(required)]
    pub owner: String,
}

#[cfg(not(spelter_function))]
pub(crate) struct Declared {
    id: String,
    written: String,
    pub(crate) declare: Box<dyn FnOnce(&Scope) + Send>,
}

struct Asking {
    worker: String,
    #[cfg(not(spelter_function))]
    beside: Vec<Declared>,
}

thread_local! {
    static ASKING: RefCell<Option<Asking>> = const { RefCell::new(None) };
}

/// The identity of the Worker whose binding this is called from, in
/// [`Bindings::grant`](spelter::Bindings::grant).
pub fn of(cx: &Scope) -> spelter::Result<Handle<Identity>> {
    let worker = asking(|asking| asking.worker.clone())?;
    let worker = cx.reference::<crate::worker::Worker<()>>(&worker);
    beside(cx, "Identity", |id| {
        Identity::new(id, worker.id(), &worker.name, &worker.owner)
    })
}

/// Declares a resource beside the Worker whose binding this is called from, in
/// [`Bindings::grant`](spelter::Bindings::grant), such as the role it takes in
/// another cloud.
///
/// `declare` is given the ID, which is the Worker's followed by `name`. It
/// follows the Worker's removal policy, protection and renames. Bindings that
/// declare the same thing under one name share it, and a different thing under
/// that name gets a number after it.
pub fn beside<R: Resource + Send>(
    cx: &Scope,
    name: &str,
    #[cfg_attr(spelter_function, allow(unused_variables))] declare: impl Fn(&str) -> R,
) -> spelter::Result<Handle<R>> {
    #[cfg(not(spelter_function))]
    let id = asking(|asking| asking.declare(name, declare))?;
    #[cfg(spelter_function)]
    let id = asking(|asking| format!("{}{name}", asking.worker))?;
    Ok(cx.reference(&id))
}

#[cfg(not(spelter_function))]
impl Asking {
    fn declare<R: Resource + Send>(&mut self, name: &str, declare: impl Fn(&str) -> R) -> String {
        let mut id = format!("{}{name}", self.worker);
        let mut number = 1;
        loop {
            let resource = declare(&id);
            let written = format!("{} {:?}", R::TYPE, resource.declaration());
            let Some(there) = self.beside.iter().find(|there| there.id == id) else {
                self.beside.push(Declared {
                    id: id.clone(),
                    written,
                    declare: Box::new(move |cx| drop(cx.add(resource))),
                });
                return id;
            };
            if there.written == written {
                return id;
            }
            number += 1;
            id = format!("{}{name}{number}", self.worker);
        }
    }
}

fn asking<T>(ask: impl FnOnce(&mut Asking) -> T) -> spelter::Result<T> {
    ASKING.with_borrow_mut(|asking| {
        asking.as_mut().map(ask).ok_or_else(|| {
            spelter::Error::invalid(
                "a Worker's identity is asked for by one of its bindings, while the Worker is declared",
            )
        })
    })
}

#[cfg(not(spelter_function))]
pub(crate) fn asked_by<T>(worker: &str, given: impl FnOnce() -> T) -> (T, Vec<Declared>) {
    let before = ASKING.replace(Some(Asking {
        worker: worker.to_owned(),
        beside: Vec::new(),
    }));
    let given = given();
    let asked = ASKING.replace(before);
    (given, asked.map(|asked| asked.beside).unwrap_or_default())
}

#[cfg(spelter_function)]
pub(crate) fn asked_by<T>(worker: &str, given: impl FnOnce() -> T) -> T {
    let worker = worker.to_owned();
    let before = ASKING.replace(Some(Asking { worker }));
    let given = given();
    ASKING.replace(before);
    given
}
