use spelter_worker::{Service, Worker};

#[derive(Worker)]
pub struct Gateway {
    #[binding(service = edge_api::Api)]
    pub api: Service,
}

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Fetch for Gateway {
    async fn fetch(
        &self,
        request: worker::Request,
        _: worker::Context,
    ) -> worker::Result<worker::Response> {
        self.api.fetch_request(request).await
    }
}
