use spelter::prelude::*;
use spelter_cloudflare::d1;

declare! {
    pub Orders: d1::Database = d1::Database::new("Orders");
}

async fn cancel(orders: &d1::Sql<Orders>, id: &str) -> Result<u64> {
    orders.execute(&*format!("DELETE FROM orders WHERE id = '{id}'"), &[]).await
}

fn main() {}
