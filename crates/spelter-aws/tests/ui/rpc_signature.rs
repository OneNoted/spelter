use spelter_aws::lambda::{self, InvokeFunction};

lambda::rpc! {
    Echo: () = echo(String) -> String;
}

async fn echo(_: &(), event: lambda::Event<String>) -> Result<String, lambda::Error> {
    Ok(event.payload)
}

async fn wrong(client: &InvokeFunction<Echo>) {
    client.call(123).await.unwrap();
    let _: bool = client.call(String::new()).await.unwrap();
}

fn main() {}
