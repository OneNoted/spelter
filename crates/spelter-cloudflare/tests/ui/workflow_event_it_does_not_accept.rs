use std::time::Duration;

use spelter::prelude::*;
use spelter_cloudflare::workflows::{self, Event, Instance, Step};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Paid;

impl workflows::Signal for Paid {
    const TYPE: &'static str = "paid";
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Shipped;

impl workflows::Signal for Shipped {
    const TYPE: &'static str = "shipped";
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Cancelled;

impl workflows::Signal for Cancelled {
    const TYPE: &'static str = "cancelled";
}

pub struct Checkout;

impl workflows::Accepts<Paid> for Checkout {}
impl workflows::Accepts<Shipped> for Checkout {}

impl workflows::Workflow for Checkout {
    const NAME: &'static str = "Checkout";
    type Given = ();
    type Params = ();
    type Output = ();

    async fn run(_: &(), _: Event<()>, step: &Step<Self>) -> Result<()> {
        let _: Paid = step.wait("payment", Duration::from_secs(60)).await?;
        let _: Shipped = step.wait("shipping", Duration::from_secs(60)).await?;
        let _: Cancelled = step.wait("cancel", Duration::from_secs(60)).await?;
        Ok(())
    }
}

pub async fn caller(instance: &Instance<Checkout>) -> Result<()> {
    instance.send(&Paid).await?;
    instance.send(&Shipped).await?;
    instance.send(&Cancelled).await
}

fn main() {}
