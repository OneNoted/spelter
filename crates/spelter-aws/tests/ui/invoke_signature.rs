//! Invoking a declared function with the wrong event, or reading the wrong
//! reply. The declaration fixes both: `Echo` takes a `String` and answers
//! with a `String`.

use spelter_aws::lambda;

spelter::declare! {
    Echo: lambda::Function<(), String, String> = lambda::Function::new("Echo").handler(echo);
}

async fn echo(_: &(), text: String) -> Result<String, lambda::Error> {
    Ok(text)
}

async fn wrong(client: &lambda::Invoke<Echo>) {
    client.invoke(&123).await.unwrap();
    let _: bool = client.invoke(&String::new()).await.unwrap();
}

fn main() {}
