use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Objects, On, State};
use spelter_cloudflare::worker::{self, Calls, Request, Response, Service, Worker};

declare! {
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(api).answers::<Desk>();
    pub Billing: Worker<BillingDeps> = Worker::new("Billing").handler(bill).hosts::<Account>();
}

#[derive(Bindings)]
pub struct ApiDeps {
    billing: Service<Billing>,
    accounts: Objects<Account, On<Billing>>,
}

#[derive(Bindings)]
pub struct BillingDeps {
    api: Service<Api>,
    desk: Calls<Desk, On<Api>>,
}

async fn api(deps: &ApiDeps, request: Request) -> Result<Response> {
    deps.accounts.named("ada")?.open().await?;
    deps.billing.fetch(request).await
}

async fn bill(deps: &BillingDeps, request: Request) -> Result<Response> {
    deps.desk.paid(4).await?;
    deps.api.fetch(request).await
}

pub struct Desk;

#[worker::entrypoint]
impl worker::Entrypoint for Desk {
    const NAME: &'static str = "Desk";
    type Given = ApiDeps;

    #[call]
    pub async fn paid(_: &ApiDeps, _seat: u32) -> Result<()> {
        Ok(())
    }
}

pub struct Account(State);

#[durable::object]
impl durable::Object for Account {
    const CLASS: &'static str = "Account";
    type Given = BillingDeps;

    async fn start(state: State, _: &BillingDeps) -> Result<Self> {
        Ok(Account(state))
    }

    #[call]
    pub async fn open(&self, _: &BillingDeps) -> Result<()> {
        self.0.kv().put("open", &true)
    }
}

fn main() {}
