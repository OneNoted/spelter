use spelter::SecretValue;

pub struct WriteToken;

pub struct ApiDeps {
    pub token: SecretValue<WriteToken>,
}

fn main() {}
