use spelter::prelude::*;
use spelter_cloudflare::worker::{self, Request, Response, Worker};

#[derive(Bindings)]
pub struct ApiDeps {}

pub struct Accounts;

#[worker::entrypoint]
impl worker::Entrypoint for Accounts {
    const NAME: &'static str = "Accounts";
    type Given = ();

    #[call]
    pub async fn balance(_: &(), account: String) -> Result<u64> {
        Ok(account.len() as u64)
    }
}

async fn api(_: &ApiDeps, _: Request) -> Result<Response> {
    Ok(Response::ok(""))
}

declare! {
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(api).answers::<Accounts>();
}

fn main() {}
