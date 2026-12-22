use spelter::prelude::*;
use spelter_cloudflare::worker::{self, Calls, On, Worker};

declare! {
    pub Api: Worker<()> = Worker::new("Api").answers::<Accounts>();
}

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

pub async fn caller(accounts: &Calls<Accounts, On<Api>>) -> Result<()> {
    accounts.close("ada".to_owned()).await?;
    let balance: String = accounts.balance(5).await?;
    Ok(())
}

fn main() {}
