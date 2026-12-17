use redis::{IntoConnectionInfo, RedisConnectionInfo, aio::MultiplexedConnection};
use spelter::{Bindings, Connected, Connector, Result};
use spelter_kubernetes::{Endpoint, SecretKey, generated_key, service};

service!(pub CacheService, "cache", 6379);
service!(pub EventService, "events", 6379);
generated_key!(pub CacheUser, "cache-auth", "cache");
generated_key!(pub Publisher, "events-publisher", "publish");
generated_key!(pub Consumer, "events-consumer", "consume");

pub type Cache = Connected<Redis<CacheService, CacheUser>>;
pub type ClickSender = Connected<Redis<EventService, Publisher>>;
pub type ClickConsumer = Connected<Redis<EventService, Consumer>>;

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

#[cfg(feature = "deploy")]
pub fn deploy(ns: &spelter_kubernetes::Namespace) -> Result<()> {
    use spelter_kubernetes::Deployment;

    const IMAGE: &str = "docker.io/library/redis:7@sha256:b6b6e3dc0c0952737748e55d5d885272840c7e42ba41ab1d5489f693419882f5";

    fn server<S: Endpoint>() -> Deployment {
        Deployment::service::<S>(IMAGE)
            .recreate()
            .run_as(999)
            .writable_root()
    }

    // Redis reads config from stdin. Secret values never occur in the
    // declaration or process arguments. Each client authenticates as its key.
    ns.deploy(
        server::<CacheService>()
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
            ]),
    )?;
    ns.deploy(
        server::<EventService>()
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
            ]),
    )?;
    Ok(())
}
