use spelter::{Bindings, Grant, Host, Result, Scope, SecretValue};

/// A host whose provider delivers variables only: no secret reaches it.
pub struct Site;

impl Host for Site {
    type Allow = String;
    type Env = ();
}

spelter::secret! {
    pub WriteToken = "WRITE_TOKEN";
}

/// What only this host can be given.
pub struct Title(String);

impl Bindings<Site> for Title {
    type Wiring = String;

    fn grant(_: &Scope) -> Result<Grant<Site, String>> {
        Ok(Grant::new("Site.Title", "title"))
    }

    async fn connect(title: String, _: &()) -> Result<Self> {
        Ok(Title(title))
    }
}

#[derive(Bindings)]
pub struct SiteDeps {
    pub title: Title,
    pub token: SecretValue<WriteToken>,
}

fn require<B: Bindings<Site>>() {}

fn main() {
    require::<SiteDeps>();
}
