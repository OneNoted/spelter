/// The AWS account and region a stack deploys to. Code built for WebAssembly
/// names it and calls nothing.
#[derive(Clone, Default)]
pub struct Aws;

impl Aws {
    /// The standard AWS configuration chain.
    pub fn from_env() -> Self {
        Aws
    }
}
