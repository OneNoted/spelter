#[cfg(not(target_arch = "wasm32"))]
fn main() -> spelter_cloudflare::Website {
    use spelter_cloudflare::Website;
    use worker_app::Site;

    Website::private(env!("CARGO_PKG_NAME"), Site {})
}

#[cfg(target_arch = "wasm32")]
fn main() {}
