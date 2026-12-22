use spelter_cloudflare::worker;

pub struct NotAsync;

#[worker::entrypoint]
impl worker::Entrypoint for NotAsync {
    const NAME: &'static str = "NotAsync";
    type Given = ();

    #[call]
    pub fn balance(_: &(), account: String) -> spelter::Result<u64> {
        Ok(account.len() as u64)
    }
}

pub struct WithSelf;

#[worker::entrypoint]
impl worker::Entrypoint for WithSelf {
    const NAME: &'static str = "WithSelf";
    type Given = ();

    #[call]
    pub async fn balance(&self, _: &()) -> spelter::Result<u64> {
        Ok(1)
    }
}

pub struct NoGiven;

#[worker::entrypoint]
impl worker::Entrypoint for NoGiven {
    const NAME: &'static str = "NoGiven";
    type Given = ();

    #[call]
    pub async fn balance(account: String) -> spelter::Result<u64> {
        Ok(account.len() as u64)
    }
}

pub struct BorrowedArgument;

#[worker::entrypoint]
impl worker::Entrypoint for BorrowedArgument {
    const NAME: &'static str = "BorrowedArgument";
    type Given = ();

    #[call]
    pub async fn balance(_: &(), account: &str) -> spelter::Result<u64> {
        Ok(account.len() as u64)
    }
}

pub struct NoResult;

#[worker::entrypoint]
impl worker::Entrypoint for NoResult {
    const NAME: &'static str = "NoResult";
    type Given = ();

    #[call]
    pub async fn balance(_: &()) -> u64 {
        1
    }
}

pub struct Mixed;

#[worker::entrypoint]
impl worker::Entrypoint for Mixed {
    const NAME: &'static str = "Mixed";
    type Given = ();

    #[call]
    pub async fn balance(_: &()) -> spelter::Result<u64> {
        Ok(1)
    }

    #[call]
    async fn total(_: &()) -> spelter::Result<u64> {
        Ok(1)
    }
}

pub struct Silent;

#[worker::entrypoint]
impl worker::Entrypoint for Silent {
    const NAME: &'static str = "Silent";
    type Given = ();
}

pub struct Inherent;

#[worker::entrypoint]
impl Inherent {
    #[call]
    pub async fn balance(_: &()) -> spelter::Result<u64> {
        Ok(1)
    }
}

pub struct Named;

#[worker::entrypoint(trait = NamedApi)]
impl worker::Entrypoint for Named {
    const NAME: &'static str = "Named";
    type Given = ();

    #[call]
    pub async fn balance(_: &()) -> spelter::Result<u64> {
        Ok(1)
    }
}

fn main() {}
