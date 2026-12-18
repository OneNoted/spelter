use spelter::SecretValue;

/// A type that was never declared with `spelter::secret!`.
pub struct WriteToken;

pub struct ApiDeps {
    pub token: SecretValue<WriteToken>,
}

fn main() {}
