use spelter::prelude::*;
use spelter_cloudflare::Website;
use spelter_cloudflare::worker::{Request, Response, Worker};

spelter::secret! {
    pub Token = "SITE_TOKEN";
}

vars! {
    pub Greeting: String = "hello";
}

/// A release of a site carries plain variables and Workers AI only, so a
/// secret cannot be given to a site's Worker.
#[derive(Bindings)]
pub struct SiteDeps {
    greeting: Var<Greeting>,
    token: SecretValue<Token>,
}

async fn serve(deps: &SiteDeps, _: Request) -> Result<Response> {
    Ok(Response::ok(format!("{} {}", *deps.greeting, deps.token.expose().len())))
}

fn main() {
    let _ = Website::private("demo", Worker::new("Site").handler(serve));
}
