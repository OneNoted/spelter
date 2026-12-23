use spelter::prelude::*;
use spelter_cloudflare::private::{Client, Service};
use spelter_cloudflare::tunnel::Tunnel;
use spelter_cloudflare::worker::{Request, Response, Worker};

declare! {
    pub Office: Tunnel = Tunnel::new("Office").name("office");
    pub Wiki: Service = |cx: &Scope| {
        Service::http("Wiki", "wiki.internal", &cx.resolve::<Office>().id).port(8080)
    };
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(read);
}

#[derive(Bindings)]
pub struct ApiDeps {
    wiki: Client<Wiki>,
}

async fn read(deps: &ApiDeps, request: Request) -> Result<Response> {
    let page = format!("/pages{}", request.path());
    deps.wiki.fetch(Request::get(&page)).await
}

fn main() {}
