use std::time::Duration;

use redis::streams::StreamReadReply;
use spelter::{Bindings, Result, bail};
use spelter_kubernetes::Deployment;

use crate::{
    database::{Counter, Database},
    storage::ClickConsumer,
};

spelter::declare! {
    /// Counts clicks into the database, as one consumer of the stream.
    pub AnalyticsWorker: Deployment<Analytics> =
        Deployment::new("analytics").handler(count).recreate();
}

#[derive(Bindings)]
pub struct Analytics {
    database: Database<Counter>,
    events: ClickConsumer,
}

async fn count(analytics: Analytics) -> Result<()> {
    tokio::select! {
        result = analytics.consume() => result,
        () = spelter_kubernetes::shutdown() => Ok(()),
    }
}

impl Analytics {
    async fn consume(self) -> Result<()> {
        let db = self.database;
        let mut events = self.events.into_inner();
        events.set_response_timeout(Duration::from_secs(5));
        let group = redis::cmd("XGROUP")
            .arg("CREATE")
            .arg("clicks")
            .arg("analytics")
            .arg("0")
            .arg("MKSTREAM")
            .query_async::<()>(&mut events)
            .await;
        if let Err(error) = group
            && error.code() != Some("BUSYGROUP")
        {
            return Err(error.into());
        }
        // One logical consumer. Drain unacknowledged entries before new ones.
        // The stream ID is also the primary key, so retry after COMMIT is safe.
        let mut pending = true;
        println!("analytics ready");
        loop {
            let cursor = if pending { "0" } else { ">" };
            let batch: Option<StreamReadReply> = redis::cmd("XREADGROUP")
                .arg("GROUP")
                .arg("analytics")
                .arg("counter")
                .arg("COUNT")
                .arg(32)
                .arg("BLOCK")
                .arg(1000)
                .arg("STREAMS")
                .arg("clicks")
                .arg(cursor)
                .query_async(&mut events)
                .await?;
            let mut received = 0;
            for stream in batch.into_iter().flat_map(|batch| batch.keys) {
                for event in stream.ids {
                    let Some(slug) = event.get::<String>("slug") else {
                        bail!("missing slug on {}", event.id);
                    };
                    let inserted = db
                        .execute(
                            "INSERT INTO clicks(event, slug) VALUES ($1,$2) ON CONFLICT DO NOTHING",
                            &[&event.id, &slug],
                        )
                        .await?;
                    redis::pipe()
                        .atomic()
                        .cmd("XACK")
                        .arg("clicks")
                        .arg("analytics")
                        .arg(&event.id)
                        .ignore()
                        .cmd("XDEL")
                        .arg("clicks")
                        .arg(&event.id)
                        .ignore()
                        .query_async::<()>(&mut events)
                        .await?;
                    println!("click acknowledged {} inserted={inserted}", event.id);
                    received += 1;
                }
            }
            if received == 0 {
                pending = false;
            }
        }
    }
}
