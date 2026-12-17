//! A secret built into an environment variable. Anyone who can read the
//! function's configuration could read it, so text built from a secret is
//! a secret, and an environment variable does not take one.

use spelter::prelude::*;
use spelter_aws::lambda;

spelter::secret! {
    pub Token = "API_TOKEN";
}

async fn serve(_: &(), _: lambda::Request) -> Result<String, lambda::Error> {
    Ok(String::new())
}

fn main() {
    let token = Input::<Secret<String>>::named::<Token>();
    let header = interpolate!("Bearer {}", token);
    let _ = lambda::Function::new("Api")
        .handler(serve)
        .env([("AUTHORIZATION", header)]);
}
