use spelter::{
    BindingContract, Bindings, Grant, Input, Scope, Secret, SecretSource, SecretValue, Var,
    Variable,
};

use crate::binding::Allow;
use crate::worker::{Env, Worker};

pub(crate) const SECRET_TEXT: &str = "secret_text";

/// A plain text binding named after the declaration. The plan shows its text.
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

/// A secret binding named after the declaration, uploaded with the Worker. The
/// plan and state hold only its name.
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
