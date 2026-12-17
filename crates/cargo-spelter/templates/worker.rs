use spelter_worker::Worker;

#[derive(Worker)]
pub struct Site {}

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Fetch for Site {
    async fn fetch(
        &self,
        _: worker::Request,
        _: worker::Context,
    ) -> worker::Result<worker::Response> {
        worker::Response::ok("Hello from Rust")
    }
}
