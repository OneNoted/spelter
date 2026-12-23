use spelter_cloudflare::workflows::{Change, Subscription};

fn main() {
    Subscription::new("Failed", "shop", "Refund", vec![Change::Errored]);
}
