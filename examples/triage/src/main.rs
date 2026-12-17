#[cfg(not(target_arch = "wasm32"))]
fn main() -> spelter_cloudflare::Website {
    use spelter_cloudflare::Website;
    use spelter_worker::Ai;
    use triage::Inbox;

    Website::private(env!("CARGO_PKG_NAME"), Inbox { ai: Ai })
}

#[cfg(target_arch = "wasm32")]
fn main() {}
