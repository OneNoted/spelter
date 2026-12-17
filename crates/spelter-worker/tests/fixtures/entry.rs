#[cfg(not(target_arch = "wasm32"))]
fn main() -> spelter_cloudflare::Website {
    use spelter_worker::{Ai, AiSearch, Vectorize};
    use worker_app::Inbox;

    let inbox = Inbox {
        ai: Ai,
        docs: Vectorize::new("support"),
        help: AiSearch::new("help-center"),
    };
    spelter_cloudflare::Website::private(env!("CARGO_PKG_NAME"), inbox).assets("public")
}

#[cfg(target_arch = "wasm32")]
fn main() {}
