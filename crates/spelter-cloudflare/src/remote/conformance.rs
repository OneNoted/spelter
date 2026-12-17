//! The provider conformance suite, for every resource the Cloudflare
//! provider creates, against the simulated account. Each fixture checks
//! the account directly, never through the provider.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use spelter::Result;
use spelter::testing::{ProviderFixture, Revision, check_approvals, check_provider};

use super::Cloudflare;
use super::simulator::{self, ACCOUNT, Account};
use crate::{d1, kv, queues, r2, vectorize};

#[derive(Clone)]
struct Fixture {
    base: String,
    account: Arc<Mutex<Account>>,
}

impl Fixture {
    async fn new() -> (wiremock::MockServer, Self) {
        let (server, account) = simulator::account().await;
        let fixture = Fixture {
            base: server.uri(),
            account,
        };
        (server, fixture)
    }

    fn cloud(&self) -> Cloudflare {
        Cloudflare::mock(self.base.clone()).account(ACCOUNT)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Account> {
        self.account.lock().unwrap()
    }
}

macro_rules! fixture {
    ($name:ident) => {
        #[derive(Clone)]
        struct $name(Fixture);
    };
}

fixture!(Namespaces);
fixture!(Queues);
fixture!(Buckets);
fixture!(Databases);
fixture!(Indexes);

fn title(revision: Revision) -> &'static str {
    match revision {
        Revision::Initial => "conformance-notes",
        Revision::Updated => "conformance-notes-renamed",
        Revision::Replaced => "conformance-notes-eu",
    }
}

impl ProviderFixture for Namespaces {
    type Resource = kv::Namespace;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> kv::Namespace {
        let namespace = kv::Namespace::new("Notes").title(title(revision));
        match revision {
            Revision::Replaced => namespace.jurisdiction("eu"),
            _ => namespace,
        }
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let account = self.0.lock();
        let found: Vec<_> = account.kv.values().cloned().collect();
        let want: Vec<_> = expected
            .map(|revision| simulator::Kv {
                title: title(revision).to_owned(),
                jurisdiction: (revision == Revision::Replaced).then(|| "eu".to_owned()),
            })
            .into_iter()
            .collect();
        assert_eq!(found, want);
        Ok(())
    }

    async fn drift(&self) -> Result<()> {
        let mut account = self.0.lock();
        account.kv.values_mut().next().unwrap().title = "edited".into();
        Ok(())
    }

    async fn remove(&self, revision: Revision) -> Result<()> {
        let mut account = self.0.lock();
        let before = account.kv.len();
        account.kv.retain(|_, ns| ns.title != title(revision));
        assert_eq!(account.kv.len(), before - 1);
        Ok(())
    }

    async fn create_foreign(&self) -> Result<()> {
        let mut account = self.0.lock();
        account.kv.insert(
            "f".repeat(32),
            simulator::Kv {
                title: title(Revision::Initial).into(),
                jurisdiction: None,
            },
        );
        Ok(())
    }

    async fn check_foreign_and_remove(&self) -> Result<()> {
        let foreign = self.0.lock().kv.remove(&"f".repeat(32)).unwrap();
        assert_eq!(foreign.title, title(Revision::Initial));
        Ok(())
    }
}

fn queue_name(revision: Revision) -> &'static str {
    match revision {
        Revision::Replaced => "conformance-jobs-2",
        _ => "conformance-jobs",
    }
}

impl ProviderFixture for Queues {
    type Resource = queues::Queue<String>;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> queues::Queue<String> {
        let queue = queues::Queue::new("Jobs").name(queue_name(revision));
        match revision {
            Revision::Initial => queue,
            _ => queue.delivery_delay(5u32),
        }
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let found: Vec<_> = self.0.lock().queues.values().cloned().collect();
        let want: Vec<_> = expected
            .map(|revision| simulator::Queue {
                name: queue_name(revision).into(),
                delivery_delay: (revision != Revision::Initial).then_some(5),
                message_retention_period: None,
            })
            .into_iter()
            .collect();
        assert_eq!(found, want);
        Ok(())
    }

    async fn drift(&self) -> Result<()> {
        self.0
            .lock()
            .queues
            .values_mut()
            .next()
            .unwrap()
            .delivery_delay = Some(9);
        Ok(())
    }

    async fn remove(&self, revision: Revision) -> Result<()> {
        let mut account = self.0.lock();
        let before = account.queues.len();
        account.queues.retain(|_, q| q.name != queue_name(revision));
        assert_eq!(account.queues.len(), before - 1);
        Ok(())
    }

    async fn create_foreign(&self) -> Result<()> {
        self.0.lock().queues.insert(
            "f".repeat(32),
            simulator::Queue {
                name: queue_name(Revision::Initial).into(),
                delivery_delay: None,
                message_retention_period: Some(60),
            },
        );
        Ok(())
    }

    async fn check_foreign_and_remove(&self) -> Result<()> {
        let foreign = self.0.lock().queues.remove(&"f".repeat(32)).unwrap();
        assert_eq!(foreign.message_retention_period, Some(60));
        Ok(())
    }
}

fn bucket_name(revision: Revision) -> &'static str {
    match revision {
        Revision::Replaced => "conformance-files-2",
        _ => "conformance-files",
    }
}

impl ProviderFixture for Buckets {
    type Resource = r2::Bucket;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> r2::Bucket {
        let bucket = r2::Bucket::new("Files").name(bucket_name(revision));
        match revision {
            Revision::Initial => bucket,
            _ => bucket.storage_class(r2::StorageClass::InfrequentAccess),
        }
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let found: Vec<_> = self
            .0
            .lock()
            .buckets
            .iter()
            .map(|(name, b)| (name.clone(), b.storage_class.clone()))
            .collect();
        let want: Vec<_> = expected
            .map(|revision| {
                let class = if revision == Revision::Initial {
                    "Standard"
                } else {
                    "InfrequentAccess"
                };
                (bucket_name(revision).to_owned(), class.to_owned())
            })
            .into_iter()
            .collect();
        assert_eq!(found, want);
        Ok(())
    }

    async fn drift(&self) -> Result<()> {
        self.0
            .lock()
            .buckets
            .values_mut()
            .next()
            .unwrap()
            .storage_class = "Standard".into();
        Ok(())
    }

    async fn remove(&self, revision: Revision) -> Result<()> {
        assert!(
            self.0
                .lock()
                .buckets
                .remove(bucket_name(revision))
                .is_some()
        );
        Ok(())
    }

    async fn create_foreign(&self) -> Result<()> {
        self.0.lock().buckets.insert(
            bucket_name(Revision::Initial).into(),
            simulator::Bucket {
                storage_class: "Standard".into(),
                location: Some("weur".into()),
            },
        );
        Ok(())
    }

    async fn check_foreign_and_remove(&self) -> Result<()> {
        let foreign = self
            .0
            .lock()
            .buckets
            .remove(bucket_name(Revision::Initial))
            .unwrap();
        assert_eq!(foreign.location.as_deref(), Some("weur"));
        Ok(())
    }
}

fn database_name(revision: Revision) -> &'static str {
    match revision {
        Revision::Replaced => "conformance-db-2",
        _ => "conformance-db",
    }
}

impl ProviderFixture for Databases {
    type Resource = d1::Database;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> d1::Database {
        let database = d1::Database::new("Orders").name(database_name(revision));
        match revision {
            Revision::Initial => database,
            _ => database.read_replication(true),
        }
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let account = self.0.lock();
        let found: Vec<_> = account.user_databases().map(|(_, db)| db.clone()).collect();
        let want: Vec<_> = expected
            .map(|revision| simulator::Database {
                name: database_name(revision).into(),
                read_replication: revision != Revision::Initial,
            })
            .into_iter()
            .collect();
        assert_eq!(found, want);
        Ok(())
    }

    async fn drift(&self) -> Result<()> {
        let mut account = self.0.lock();
        let db = account
            .databases
            .values_mut()
            .find(|db| db.name == database_name(Revision::Replaced))
            .unwrap();
        db.read_replication = false;
        Ok(())
    }

    async fn remove(&self, revision: Revision) -> Result<()> {
        let mut account = self.0.lock();
        let before = account.databases.len();
        account
            .databases
            .retain(|_, db| db.name != database_name(revision));
        assert_eq!(account.databases.len(), before - 1);
        Ok(())
    }

    async fn create_foreign(&self) -> Result<()> {
        self.0.lock().databases.insert(
            "ffffffff-0000-4000-8000-ffffffffffff".into(),
            simulator::Database {
                name: database_name(Revision::Initial).into(),
                read_replication: true,
            },
        );
        Ok(())
    }

    async fn check_foreign_and_remove(&self) -> Result<()> {
        let foreign = self
            .0
            .lock()
            .databases
            .remove("ffffffff-0000-4000-8000-ffffffffffff")
            .unwrap();
        assert!(foreign.read_replication);
        Ok(())
    }
}

fn index_name(revision: Revision) -> &'static str {
    match revision {
        Revision::Replaced => "conformance-docs-two",
        _ => "conformance-docs",
    }
}

impl ProviderFixture for Indexes {
    type Resource = vectorize::Index;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> vectorize::Index {
        let index = vectorize::Index::new("Docs", 2u32, vectorize::Metric::Cosine)
            .name(index_name(revision));
        match revision {
            Revision::Initial => index,
            _ => index.metadata_indexes(BTreeMap::from([(
                "slug".to_owned(),
                vectorize::MetadataType::String,
            )])),
        }
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let found: Vec<_> = self
            .0
            .lock()
            .indexes
            .iter()
            .map(|(name, i)| {
                (
                    name.clone(),
                    i.dimensions,
                    i.metric.clone(),
                    i.metadata.clone(),
                )
            })
            .collect();
        let want: Vec<_> = expected
            .map(|revision| {
                let metadata = match revision {
                    Revision::Initial => BTreeMap::new(),
                    _ => BTreeMap::from([("slug".to_owned(), "string".to_owned())]),
                };
                (
                    index_name(revision).to_owned(),
                    2,
                    "cosine".to_owned(),
                    metadata,
                )
            })
            .into_iter()
            .collect();
        assert_eq!(found, want);
        Ok(())
    }

    async fn drift(&self) -> Result<()> {
        self.0
            .lock()
            .indexes
            .values_mut()
            .next()
            .unwrap()
            .metadata
            .clear();
        Ok(())
    }

    async fn remove(&self, revision: Revision) -> Result<()> {
        assert!(self.0.lock().indexes.remove(index_name(revision)).is_some());
        Ok(())
    }

    async fn create_foreign(&self) -> Result<()> {
        self.0.lock().indexes.insert(
            index_name(Revision::Initial).into(),
            simulator::Index {
                dimensions: 768,
                metric: "euclidean".into(),
                description: None,
                metadata: BTreeMap::new(),
            },
        );
        Ok(())
    }

    async fn check_foreign_and_remove(&self) -> Result<()> {
        let foreign = self
            .0
            .lock()
            .indexes
            .remove(index_name(Revision::Initial))
            .unwrap();
        assert_eq!(foreign.dimensions, 768);
        Ok(())
    }
}

#[tokio::test]
async fn kv_namespaces_conform() -> Result<()> {
    let (_server, fixture) = Fixture::new().await;
    check_provider(Namespaces(fixture.clone())).await?;
    check_approvals(Namespaces(fixture)).await
}

#[tokio::test]
async fn queues_conform() -> Result<()> {
    let (_server, fixture) = Fixture::new().await;
    check_provider(Queues(fixture.clone())).await?;
    check_approvals(Queues(fixture)).await
}

#[tokio::test]
async fn r2_buckets_conform() -> Result<()> {
    let (_server, fixture) = Fixture::new().await;
    check_provider(Buckets(fixture.clone())).await?;
    check_approvals(Buckets(fixture)).await
}

#[tokio::test]
async fn d1_databases_conform() -> Result<()> {
    let (_server, fixture) = Fixture::new().await;
    check_provider(Databases(fixture.clone())).await?;
    check_approvals(Databases(fixture)).await
}

#[tokio::test]
async fn vectorize_indexes_conform() -> Result<()> {
    let (_server, fixture) = Fixture::new().await;
    check_provider(Indexes(fixture.clone())).await?;
    check_approvals(Indexes(fixture)).await
}

/// What a stack only looks up is read, never written, and never owned.
#[tokio::test]
async fn looked_up_resources_are_only_read() -> Result<()> {
    use spelter::prelude::*;
    use spelter::{MemoryState, Options};

    let (server, account) = simulator::account().await;
    {
        let mut account = account.lock().unwrap();
        account.search_instances.push("help-center".into());
        account
            .secrets
            .insert("b".repeat(32), vec!["stripe-key".into()]);
    }
    let app = |instance: &'static str| {
        let cloud = Cloudflare::mock(server.uri()).account(ACCOUNT);
        Stack::new("lookups")
            .provide(cloud)
            .state(MemoryState::new())
            .program(move |cx| {
                let help = cx.lookup(crate::ai::SearchInstance::new("Help", instance));
                let key = cx.lookup(crate::secrets::Secret::new(
                    "Key",
                    "b".repeat(32),
                    "stripe-key",
                ));
                async move { Ok(outputs! { help: help.name, key: key.name }) }
            })
    };
    let deployed = app("help-center").deploy(&Options::stage("test")).await?;
    assert_eq!(deployed.output::<String>("help")?, "help-center");
    assert_eq!(deployed.output::<String>("key")?, "stripe-key");
    assert!(app("missing").plan(&Options::stage("test")).await.is_err());
    assert!(account.lock().unwrap().writes.is_empty());
    Ok(())
}
