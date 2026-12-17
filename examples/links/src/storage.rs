use redis::{IntoConnectionInfo, RedisConnectionInfo, aio::MultiplexedConnection};
use spelter::{Bindings, Connected, Connector, Result};
use spelter_kubernetes::{Deployment, Endpoint, SecretKey, Service, generated_key};

generated_key!(pub CacheUser, "cache-auth", "cache");
generated_key!(pub Publisher, "events-publisher", "publish");
generated_key!(pub Consumer, "events-consumer", "consume");

const IMAGE: &str = "docker.io/library/redis:7@sha256:b6b6e3dc0c0952737748e55d5d885272840c7e42ba41ab1d5489f693419882f5";

/// Redis in pod storage. It reads its configuration from stdin, so secret
/// values never occur in the declaration or process arguments, and each
/// client authenticates as its key.
fn redis(id: &str) -> Deployment {
    Deployment::new(id)
        .image(IMAGE)
        .port(6379)
        .recreate()
        .run_as(999)
        .writable_root()
}

spelter::declare! {
    /// Short links the redirect service has looked up.
    pub CacheServer: Deployment = redis("cache")
        .secret::<CacheUser>("CACHE_PASSWORD")
        .command([
            "sh",
            "-eu",
            "-c",
            r#"exec redis-server - <<EOF
dir /tmp
save ""
user default off
user cache on >$CACHE_PASSWORD ~link:* +get +setex
EOF"#,
        ]);
    /// The stream of clicks, from the redirect service to analytics.
    pub EventStream: Deployment = redis("events")
        .secret::<Publisher>("PUBLISH_PASSWORD")
        .secret::<Consumer>("CONSUME_PASSWORD")
        .command([
            "sh",
            "-eu",
            "-c",
            r#"exec redis-server - <<EOF
dir /tmp
save ""
user default off
user publish on >$PUBLISH_PASSWORD ~clicks +xadd
user consume on >$CONSUME_PASSWORD ~clicks +xgroup|create +xreadgroup +xack +xdel +multi +exec
EOF"#,
        ]);
}

pub type Cache = Connected<Redis<Service<CacheServer>, CacheUser>>;
pub type ClickSender = Connected<Redis<Service<EventStream>, Publisher>>;
pub type ClickConsumer = Connected<Redis<Service<EventStream>, Consumer>>;

#[derive(Bindings)]
pub struct Redis<S, K> {
    server: S,
    password: K,
}

impl<S: Endpoint, K: SecretKey> Connector for Redis<S, K> {
    type Client = MultiplexedConnection;

    async fn open(self) -> Result<Self::Client> {
        let endpoint = self.server.address();
        let address = format!("redis://{endpoint}/")
            .into_connection_info()?
            .set_redis_settings(
                RedisConnectionInfo::default()
                    .set_username(K::KEY)
                    .set_password(self.password.expose())
                    .set_skip_set_lib_name(),
            );
        Ok(redis::Client::open(address)?
            .get_multiplexed_async_connection()
            .await?)
    }
}
