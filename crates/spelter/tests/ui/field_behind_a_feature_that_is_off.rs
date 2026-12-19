use spelter::Bindings;

#[cfg(any())]
pub mod sqs {
    pub struct Send<Q>(Q);
}

#[derive(Bindings)]
pub struct PublishDeps {
    pub jobs: sqs::Send<u32>,
}

fn main() {}
