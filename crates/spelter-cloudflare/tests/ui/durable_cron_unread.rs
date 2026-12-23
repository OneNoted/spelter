use spelter_cloudflare::durable::cron;

fn main() {
    let expression = "0 9 * * *";
    let _ = cron!(expression);
    let _ = cron!("0 9 * * *", "Europe/Stokholm");
}
