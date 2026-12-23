use spelter::prelude::*;
use spelter_cloudflare::flags::{App, Flag, Read, Who};
use spelter_cloudflare::worker::{Request, Response, Worker};

declare! {
    pub Flags: App = App::new("Flags");
    pub NewCheckout: Flag<bool, Flags> = |cx: &Scope| Flag::new(cx, "NewCheckout", false);
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(checkout);
}

#[derive(Bindings)]
pub struct ApiDeps {
    new_checkout: Read<NewCheckout>,
}

async fn checkout(deps: &ApiDeps, request: Request) -> Result<Response> {
    let user = request.path().trim_start_matches('/');
    let who = Who::new(user).with("country", "SE");
    Ok(Response::ok(match deps.new_checkout.get(&who).await? {
        true => "the new checkout",
        false => "the old checkout",
    }))
}

fn main() {}
