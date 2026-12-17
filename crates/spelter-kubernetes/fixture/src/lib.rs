//! Typed processes for the cluster tests in `spelter-kubernetes`. The tests
//! declare these types and build this package's binary into the image.
use std::time::Duration;

use spelter::{Bindings, Connected, Connector, Result, bail};
use spelter_kubernetes::{Process, service};

service!(pub Queue, "queue", 6379);

/// A client that retries an unreachable service for a while, as real
/// database and queue clients do, and then gives up.
#[derive(Bindings)]
pub struct Link {
    queue: Queue,
}

impl Connector for Link {
    type Client = tokio::net::TcpStream;

    async fn open(self) -> Result<Self::Client> {
        for _ in 0..16 {
            if let Ok(stream) = tokio::net::TcpStream::connect(self.queue.address()).await {
                return Ok(stream);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        bail!("queue unreachable at {}", self.queue.address())
    }
}

/// A worker whose binding never connects.
#[derive(Bindings)]
pub struct Consumer {
    _queue: Connected<Link>,
}

impl Process for Consumer {
    const NAME: &'static str = "consumer";

    async fn run(self) -> Result<()> {
        spelter_kubernetes::shutdown().await;
        Ok(())
    }
}

/// A worker with no bindings that runs until it is stopped.
#[derive(Bindings)]
pub struct Idle {}

impl Process for Idle {
    const NAME: &'static str = "idle";

    async fn run(self) -> Result<()> {
        println!("idle and running");
        spelter_kubernetes::shutdown().await;
        Ok(())
    }
}
