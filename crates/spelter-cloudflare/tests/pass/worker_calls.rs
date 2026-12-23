use spelter::prelude::*;
use spelter_cloudflare::worker::{Calls, On, Request, Response, Worker};

mod api {
    use spelter::prelude::*;
    use spelter_cloudflare::worker::{self, Request, Response, Worker};

    declare! {
        pub Api: Worker<()> = Worker::new("Api").answers::<Accounts>().handler(serve).answers::<Ledger>();
        pub Calling: Worker<()> = Worker::new("Calling").answers::<Ledger>();
    }

    async fn serve(_: &(), _: Request) -> Result<Response> {
        Ok(Response::ok(""))
    }

    pub struct Accounts;

    #[worker::entrypoint]
    impl worker::Entrypoint for Accounts {
        const NAME: &'static str = "Accounts";
        type Given = ();

        /// The balance of an account. Answers its length.
        #[call]
        pub async fn balance(_: &(), account: String) -> Result<u64> {
            Ok(account.len() as u64)
        }

        #[call]
        pub async fn opened(
            given: &(),
            n: u32,
            mut from: Option<u64>,
        ) -> Result<Result<Vec<String>, String>> {
            let _: &() = given;
            from.take();
            Ok(Ok(vec![n.to_string()]))
        }
    }

    pub struct Ledger;

    #[worker::entrypoint(calls = LedgerApi)]
    impl worker::Entrypoint for Ledger {
        const NAME: &'static str = "Ledger";
        type Given = ();

        #[call]
        pub async fn total(_: &()) -> Result<()> {
            Ok(())
        }

        #[call]
        pub async fn named(_: &(), given: String, _: u64, argument0: u64) -> Result<u64> {
            Ok(given.len() as u64 + argument0)
        }
    }
}

use api::{AccountsCalls, LedgerApi};

declare! {
    pub Front: Worker<FrontDeps> = Worker::new("Front").handler(front);
}

#[derive(Bindings)]
pub struct FrontDeps {
    accounts: Calls<api::Accounts, On<api::Api>>,
    ledger: Calls<api::Ledger, On<api::Calling>>,
}

async fn front(deps: &FrontDeps, _: Request) -> Result<Response> {
    let balance: u64 = deps.accounts.balance("ada".to_owned()).await?;
    let opened: Result<Vec<String>, String> = deps.accounts.opened(10, Some(balance)).await?;
    drop(opened);
    deps.ledger.total().await?;
    deps.ledger.named("given".to_owned(), 1, 2).await?;
    Ok(Response::ok(balance.to_string()))
}
