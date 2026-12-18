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

// Every revision but one is named by Spelter: a name generated for the
// instance is how the provider knows its own object when the reply to its
// creation was lost, and nothing outside the engine can know it, so the
// suite places no foreign object there. The foreign object of each fixture
// sits at a name the program fixes by hand, where Spelter claims nothing
// it cannot show.

/// True when `name` is one Spelter generated for the resource `id` of the
/// conformance stack: `conformance-{id}-test-` and the instance's suffix.
fn generated(id: &str, name: &str) -> bool {
    name.strip_prefix(&format!("conformance-{id}-test-"))
        .is_some_and(|suffix| !suffix.is_empty())
}

const KV_RENAMED: &str = "conformance-notes-renamed";
const KV_FOREIGN: &str = "conformance-notes";

impl ProviderFixture for Namespaces {
    type Resource = kv::Namespace;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> kv::Namespace {
        let namespace = kv::Namespace::new("Notes");
        match revision {
            Revision::Initial => namespace,
            // A rename keeps the namespace: it is found by its ID.
            Revision::Updated => namespace.title(KV_RENAMED),
            Revision::Replaced => namespace.jurisdiction("eu"),
        }
    }

    fn foreign_target(&self) -> Option<kv::Namespace> {
        Some(kv::Namespace::new("Notes").title(KV_FOREIGN))
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let account = self.0.lock();
        let found: Vec<_> = account.kv.values().cloned().collect();
        match expected {
            None => assert!(found.is_empty(), "{found:?}"),
            Some(revision) => {
                let [ns] = found.as_slice() else {
                    panic!("expected one namespace, found {found:?}");
                };
                match revision {
                    Revision::Updated => assert_eq!(ns.title, KV_RENAMED),
                    _ => assert!(generated("notes", &ns.title), "{}", ns.title),
                }
                assert_eq!(
                    ns.jurisdiction.as_deref(),
                    (revision == Revision::Replaced).then_some("eu")
                );
            }
        }
        Ok(())
    }

    async fn drift(&self) -> Result<()> {
        let mut account = self.0.lock();
        account.kv.values_mut().next().unwrap().title = "edited".into();
        Ok(())
    }

    async fn remove(&self, _: Revision) -> Result<()> {
        let mut account = self.0.lock();
        assert_eq!(account.kv.len(), 1);
        account.kv.clear();
        Ok(())
    }

    async fn create_foreign_target(&self) -> Result<()> {
        let mut account = self.0.lock();
        account.kv.insert(
            "f".repeat(32),
            simulator::Kv {
                title: KV_FOREIGN.into(),
                jurisdiction: None,
            },
        );
        Ok(())
    }

    async fn check_foreign_target_and_remove(&self) -> Result<()> {
        let foreign = self.0.lock().kv.remove(&"f".repeat(32)).unwrap();
        assert_eq!(foreign.title, KV_FOREIGN);
        Ok(())
    }
}

/// A queue is replaced only when its name changes, so its replacement has
/// a name fixed by hand.
const QUEUE_REPLACED: &str = "conformance-jobs-2";
const QUEUE_FOREIGN: &str = "conformance-jobs";

impl ProviderFixture for Queues {
    type Resource = queues::Queue<String>;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> queues::Queue<String> {
        let queue = queues::Queue::new("Jobs");
        match revision {
            Revision::Initial => queue,
            Revision::Updated => queue.delivery_delay(5u32),
            Revision::Replaced => queue.name(QUEUE_REPLACED).delivery_delay(5u32),
        }
    }

    fn foreign_target(&self) -> Option<queues::Queue<String>> {
        Some(queues::Queue::new("Jobs").name(QUEUE_FOREIGN))
    }

    fn named_by_hand(&self, revision: Revision) -> bool {
        revision == Revision::Replaced
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let found: Vec<_> = self.0.lock().queues.values().cloned().collect();
        match expected {
            None => assert!(found.is_empty(), "{found:?}"),
            Some(revision) => {
                let [queue] = found.as_slice() else {
                    panic!("expected one queue, found {found:?}");
                };
                match revision {
                    Revision::Replaced => assert_eq!(queue.name, QUEUE_REPLACED),
                    _ => assert!(generated("jobs", &queue.name), "{}", queue.name),
                }
                assert_eq!(
                    queue.delivery_delay,
                    (revision != Revision::Initial).then_some(5)
                );
                assert_eq!(queue.message_retention_period, None);
            }
        }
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

    async fn remove(&self, _: Revision) -> Result<()> {
        let mut account = self.0.lock();
        assert_eq!(account.queues.len(), 1);
        account.queues.clear();
        Ok(())
    }

    async fn create_foreign_target(&self) -> Result<()> {
        self.0.lock().queues.insert(
            "f".repeat(32),
            simulator::Queue {
                name: QUEUE_FOREIGN.into(),
                delivery_delay: None,
                message_retention_period: Some(60),
            },
        );
        Ok(())
    }

    async fn check_foreign_target_and_remove(&self) -> Result<()> {
        let foreign = self.0.lock().queues.remove(&"f".repeat(32)).unwrap();
        assert_eq!(foreign.message_retention_period, Some(60));
        Ok(())
    }
}

const BUCKET_FOREIGN: &str = "conformance-files";

impl ProviderFixture for Buckets {
    type Resource = r2::Bucket;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> r2::Bucket {
        let bucket = r2::Bucket::new("Files");
        match revision {
            Revision::Initial => bucket,
            Revision::Updated => bucket.storage_class(r2::StorageClass::InfrequentAccess),
            Revision::Replaced => bucket
                .storage_class(r2::StorageClass::InfrequentAccess)
                .location("weur"),
        }
    }

    fn foreign_target(&self) -> Option<r2::Bucket> {
        Some(r2::Bucket::new("Files").name(BUCKET_FOREIGN))
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let found: Vec<_> = self
            .0
            .lock()
            .buckets
            .iter()
            .map(|(name, b)| (name.clone(), b.clone()))
            .collect();
        match expected {
            None => assert!(found.is_empty(), "{found:?}"),
            Some(revision) => {
                let [(name, bucket)] = found.as_slice() else {
                    panic!("expected one bucket, found {found:?}");
                };
                assert!(generated("files", name), "{name}");
                let class = if revision == Revision::Initial {
                    "Standard"
                } else {
                    "InfrequentAccess"
                };
                assert_eq!(bucket.storage_class, class);
                assert_eq!(
                    bucket.location.as_deref(),
                    (revision == Revision::Replaced).then_some("weur")
                );
            }
        }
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

    async fn remove(&self, _: Revision) -> Result<()> {
        let mut account = self.0.lock();
        assert_eq!(account.buckets.len(), 1);
        account.buckets.clear();
        Ok(())
    }

    async fn create_foreign_target(&self) -> Result<()> {
        self.0.lock().buckets.insert(
            BUCKET_FOREIGN.into(),
            simulator::Bucket {
                storage_class: "Standard".into(),
                location: Some("weur".into()),
                objects: 3,
                created: simulator::created_at(0),
            },
        );
        Ok(())
    }

    async fn check_foreign_target_and_remove(&self) -> Result<()> {
        let foreign = self.0.lock().buckets.remove(BUCKET_FOREIGN).unwrap();
        assert_eq!(foreign.location.as_deref(), Some("weur"));
        assert_eq!(foreign.objects, 3);
        Ok(())
    }
}

const DATABASE_FOREIGN: &str = "conformance-db";
const DATABASE_FOREIGN_ID: &str = "ffffffff-0000-4000-8000-ffffffffffff";

impl ProviderFixture for Databases {
    type Resource = d1::Database;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> d1::Database {
        let database = d1::Database::new("Orders");
        match revision {
            Revision::Initial => database,
            Revision::Updated => database.read_replication(true),
            Revision::Replaced => database.read_replication(true).location("weur"),
        }
    }

    fn foreign_target(&self) -> Option<d1::Database> {
        Some(d1::Database::new("Orders").name(DATABASE_FOREIGN))
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let found: Vec<_> = self.0.lock().databases.values().cloned().collect();
        match expected {
            None => assert!(found.is_empty(), "{found:?}"),
            Some(revision) => {
                let [db] = found.as_slice() else {
                    panic!("expected one database, found {found:?}");
                };
                assert!(generated("orders", &db.name), "{}", db.name);
                assert_eq!(db.read_replication, revision != Revision::Initial);
                assert_eq!(
                    db.location.as_deref(),
                    (revision == Revision::Replaced).then_some("weur")
                );
            }
        }
        Ok(())
    }

    async fn drift(&self) -> Result<()> {
        self.0
            .lock()
            .databases
            .values_mut()
            .next()
            .unwrap()
            .read_replication = false;
        Ok(())
    }

    async fn remove(&self, _: Revision) -> Result<()> {
        let mut account = self.0.lock();
        assert_eq!(account.databases.len(), 1);
        account.databases.clear();
        Ok(())
    }

    async fn create_foreign_target(&self) -> Result<()> {
        self.0.lock().databases.insert(
            DATABASE_FOREIGN_ID.into(),
            simulator::Database {
                name: DATABASE_FOREIGN.into(),
                read_replication: true,
                location: None,
            },
        );
        Ok(())
    }

    async fn check_foreign_target_and_remove(&self) -> Result<()> {
        let foreign = self.0.lock().databases.remove(DATABASE_FOREIGN_ID).unwrap();
        assert!(foreign.read_replication);
        Ok(())
    }
}

const INDEX_FOREIGN: &str = "conformance-docs";

impl ProviderFixture for Indexes {
    type Resource = vectorize::Index;

    fn provider(&self) -> Cloudflare {
        self.0.cloud()
    }

    fn resource(&self, revision: Revision) -> vectorize::Index {
        let slug = BTreeMap::from([("slug".to_owned(), vectorize::MetadataType::String)]);
        match revision {
            Revision::Initial => vectorize::Index::new("Docs", 2u32, vectorize::Metric::Cosine),
            Revision::Updated => vectorize::Index::new("Docs", 2u32, vectorize::Metric::Cosine)
                .metadata_indexes(slug),
            Revision::Replaced => vectorize::Index::new("Docs", 3u32, vectorize::Metric::Cosine)
                .metadata_indexes(slug),
        }
    }

    fn foreign_target(&self) -> Option<vectorize::Index> {
        Some(vectorize::Index::new("Docs", 2u32, vectorize::Metric::Cosine).name(INDEX_FOREIGN))
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        let found: Vec<_> = self
            .0
            .lock()
            .indexes
            .iter()
            .map(|(name, i)| (name.clone(), i.clone()))
            .collect();
        match expected {
            None => assert!(found.is_empty(), "{found:?}"),
            Some(revision) => {
                let [(name, index)] = found.as_slice() else {
                    panic!("expected one index, found {found:?}");
                };
                assert!(generated("docs", name), "{name}");
                let metadata = match revision {
                    Revision::Initial => BTreeMap::new(),
                    _ => BTreeMap::from([("slug".to_owned(), "string".to_owned())]),
                };
                let dimensions = if revision == Revision::Replaced { 3 } else { 2 };
                assert_eq!(
                    (index.dimensions, index.metric.as_str(), &index.metadata),
                    (dimensions, "cosine", &metadata)
                );
            }
        }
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

    async fn remove(&self, _: Revision) -> Result<()> {
        let mut account = self.0.lock();
        assert_eq!(account.indexes.len(), 1);
        account.indexes.clear();
        Ok(())
    }

    async fn create_foreign_target(&self) -> Result<()> {
        self.0.lock().indexes.insert(
            INDEX_FOREIGN.into(),
            simulator::Index {
                dimensions: 768,
                metric: "euclidean".into(),
                description: None,
                metadata: BTreeMap::new(),
                created: simulator::created_at(0),
            },
        );
        Ok(())
    }

    async fn check_foreign_target_and_remove(&self) -> Result<()> {
        let foreign = self.0.lock().indexes.remove(INDEX_FOREIGN).unwrap();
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
                let key = cx.lookup(crate::secrets_store::Secret::new(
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

/// A fixture that says a generated name is fixed by hand, to be let off
/// recovering a lost create, is refused by the suite before it starts.
#[derive(Clone)]
struct Lenient<F>(F);

impl<F: ProviderFixture> ProviderFixture for Lenient<F> {
    type Resource = F::Resource;

    fn provider(&self) -> <F::Resource as spelter::Resource>::Provider {
        self.0.provider()
    }

    fn resource(&self, revision: Revision) -> F::Resource {
        self.0.resource(revision)
    }

    fn named_by_hand(&self, _: Revision) -> bool {
        true
    }

    async fn check(&self, expected: Option<Revision>) -> Result<()> {
        self.0.check(expected).await
    }

    async fn drift(&self) -> Result<()> {
        self.0.drift().await
    }

    async fn remove(&self, revision: Revision) -> Result<()> {
        self.0.remove(revision).await
    }
}

#[tokio::test]
async fn the_suite_refuses_a_generated_name_called_one_fixed_by_hand() {
    let (_server, fixture) = Fixture::new().await;
    let error = check_provider(Lenient(Namespaces(fixture.clone())))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(
            "the Initial revision is named by hand, but its address depends on the instance"
        ),
        "{error}"
    );
    assert!(fixture.lock().kv.is_empty());
}
