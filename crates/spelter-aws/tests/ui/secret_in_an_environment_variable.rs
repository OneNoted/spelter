use spelter::prelude::*;
use spelter_aws::lambda;

spelter::secret! {
    pub Token = "API_TOKEN";
}

async fn serve(_: &(), _: lambda::Request) -> spelter::Result<String> {
    Ok(String::new())
}

fn main() {
    let token = Input::<Secret<String>>::named::<Token>();
    let header = interpolate!("Bearer {}", token);
    let _ = lambda::Function::new("Api")
        .handler(serve)
        .env([("AUTHORIZATION", header)]);
}
