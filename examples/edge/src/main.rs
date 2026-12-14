#[cfg(not(target_arch = "wasm32"))]
fn main() -> spelter::App {
    spelter_cloudflare::Wrangler::app::<edge_notes::Gateway>("edge-notes")
}

#[cfg(target_arch = "wasm32")]
fn main() {}
