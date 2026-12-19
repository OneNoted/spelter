use spelter::{
    BindingContract, Bindings, Grant, Input, Scope, Secret, SecretSource, SecretValue, Var,
    Variable,
};

use crate::binding::Allow;
use crate::worker::{Env, Worker};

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
