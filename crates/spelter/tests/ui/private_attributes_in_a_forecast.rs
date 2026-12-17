//! Planning sees the public subset of generated attributes.

use spelter::{Apply, Delete, Found, Observe, Planning, Provider, Result, Secret};

#[spelter::attrs]
struct Issued {
    id: String,
    password: Secret,
}

#[spelter::resource("Test.Token", attrs = Issued, provider = Issuer)]
struct Token {
    label: String,
}

#[derive(Default, Clone)]
struct Issuer;

spelter::manages!(Issuer: Token);

impl Provider<Token> for Issuer {
    async fn observe(&self, _: Observe<'_, Token>) -> Result<Option<Found<PublicIssued>>> {
        Ok(None)
    }

    async fn apply(&self, _: Apply<'_, Token>) -> Result<Issued> {
        unreachable!()
    }

    async fn delete(&self, _: Delete<'_, Token>) -> Result<()> {
        Ok(())
    }
}

fn inspect(plan: Planning<'_, Token>) {
    if let Some(prior) = plan.prior {
        let _ = &prior.attrs.id;
        let _ = &prior.attrs.password;
    }
}

fn main() {
    let _ = inspect;
}
