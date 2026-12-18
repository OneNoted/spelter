//! A capability configured out, as one behind a feature that is off is:
//! the one error is that it is missing, and the derive adds none that point
//! elsewhere.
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
