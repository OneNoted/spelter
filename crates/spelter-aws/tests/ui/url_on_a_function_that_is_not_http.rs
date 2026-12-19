use spelter_aws::lambda;

async fn shout(_: &(), text: String) -> spelter::Result<String> {
    Ok(text.to_uppercase())
}

fn main() {
    let _ = lambda::Function::new("Shout").handler(shout).url(true);
}
