use spelter_aws::lambda;

/// A handler returns `spelter::Result`, as on every host.
async fn shout(_deps: &(), text: String) -> Result<String, std::io::Error> {
    Ok(text.to_uppercase())
}

fn main() {
    let _: lambda::Function<(), String, String> = lambda::Function::new("Shout").handler(shout);
}
