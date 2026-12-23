//! Hyperdrive, how a Worker [reaches a Postgres database](https://developers.cloudflare.com/hyperdrive/):
//! Cloudflare keeps the connection pool near the database and caches what
//! it may.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::hyperdrive::{self, Caching, Origin};
//! use spelter_cloudflare::worker::{Request, Response, Worker};
//!
//! spelter::secret! {
//!     pub DbPassword = "NOTES_DB_PASSWORD";
//! }
//!
//! declare! {
//!     pub Notes: hyperdrive::Config = hyperdrive::Config::new(
//!         "Notes",
//!         Origin::postgres("db.example.com", "notes", "app"),
//!         DbPassword,
//!     )
//!     .caching(Caching::max_age(60));
//!     pub Api: Worker<ApiDeps> = Worker::new("Api").handler(read);
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     db: hyperdrive::Postgres<Notes>,
//! }
//!
//! async fn read(deps: &ApiDeps, _: Request) -> Result<Response> {
//!     let db = deps.db.connect().await?;
//!     let row = db.query_one("SELECT title FROM notes WHERE id = $1", &[&1i32]).await?;
//!     Ok(Response::ok(row.get::<_, String>(0)))
//! }
//! ```
//!
//! The password is a secret input: never in a plan, state or what
//! Cloudflare answers. Cloudflare connects to the database when a
//! configuration is made or changed, so the origin must be reachable then.
//!
//! In local development a Worker connects to the declared origin directly,
//! without TLS, as [local Wrangler does](https://developers.cloudflare.com/hyperdrive/configuration/local-development/).

#[cfg(feature = "postgres")]
use std::marker::PhantomData;

use serde::{Deserialize, Serialize};
#[cfg(any(feature = "postgres", not(spelter_function)))]
use spelter::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scheme {
    Postgres,
}

/// The database Hyperdrive connects to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// A public hostname or address. Cloudflare gives none for a private
    /// database.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(default, skip_serializing_if = "none")]
    pub port: u16,
    /// Of the [`private::Postgres`](crate::private::Postgres) that reaches a
    /// private database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    pub database: String,
    pub user: String,
    scheme: Scheme,
}

fn none(port: &u16) -> bool {
    *port == 0
}

impl Origin {
    /// A database on a private network:
    ///
    /// ```
    /// use spelter::prelude::*;
    /// use spelter_cloudflare::hyperdrive::{Config, Origin};
    /// use spelter_cloudflare::private::Postgres;
    /// use spelter_cloudflare::tunnel::Tunnel;
    ///
    /// spelter::secret! {
    ///     pub DbPassword = "NOTES_DB_PASSWORD";
    /// }
    ///
    /// declare! {
    ///     pub Office: Tunnel = Tunnel::new("Office");
    ///     pub Db: Postgres = |cx: &Scope| {
    ///         Postgres::new("Db", "db.internal", &cx.resolve::<Office>().id)
    ///     };
    ///     pub Notes: Config = |cx: &Scope| {
    ///         let origin = Origin::private(&cx.resolve::<Db>(), "notes", "app");
    ///         Config::new("Notes", origin, DbPassword)
    ///     };
    /// }
    /// ```
    ///
    /// Cloudflare connects to it when the configuration is made, so the
    /// tunnel's connector has to run by then.
    pub fn private(
        database: &crate::private::PostgresAttrsOutputs,
        name: impl Into<String>,
        user: impl Into<String>,
    ) -> spelter::Input<Origin> {
        use spelter::Input;
        Input::fields([
            ("service_id", Input::from(&database.service_id).erase()),
            ("host", Input::from(&database.address).erase()),
            ("port", Input::from(&database.tcp_port).erase()),
            ("database", Input::from(name.into()).erase()),
            ("user", Input::from(user.into()).erase()),
            ("scheme", Input::from(Scheme::Postgres).erase()),
        ])
    }

    /// On port 5432.
    pub fn postgres(
        host: impl Into<String>,
        database: impl Into<String>,
        user: impl Into<String>,
    ) -> Self {
        Origin {
            host: host.into(),
            port: 5432,
            service_id: None,
            database: database.into(),
            user: user.into(),
            scheme: Scheme::Postgres,
        }
    }

    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }
}

/// What Hyperdrive [caches](https://developers.cloudflare.com/hyperdrive/concepts/query-caching/).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caching {
    disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_age: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stale_while_revalidate: Option<u32>,
}

impl Caching {
    /// Results for this many seconds, at most 3600, and stale ones for 15
    /// more while they are fetched again.
    pub fn max_age(seconds: u32) -> Self {
        Caching {
            disabled: false,
            max_age: Some(seconds),
            stale_while_revalidate: Some(15),
        }
    }

    pub fn stale_while_revalidate(mut self, seconds: u32) -> Self {
        self.stale_while_revalidate = Some(seconds);
        self
    }

    pub fn disabled() -> Self {
        Caching {
            disabled: true,
            max_age: None,
            stale_while_revalidate: None,
        }
    }
}

#[spelter::attrs]
pub struct ConfigAttrs {
    pub id: String,
    pub name: String,
    /// Without the password.
    pub origin: Origin,
    pub caching: Option<Caching>,
    pub origin_connection_limit: Option<u32>,
    /// `None` in local development.
    pub account_id: Option<String>,
}

/// A Hyperdrive configuration: the database a Worker reaches through
/// [`Postgres`].
#[spelter::resource("Cloudflare.Hyperdrive.Config", attrs = ConfigAttrs, provider = crate::Cloudflare)]
pub struct Config {
    #[prop(required)]
    pub origin: Origin,
    #[prop(required)]
    pub password: spelter::Secret<String>,
    /// Generated from the stack, stage and ID if omitted.
    pub name: Option<String>,
    /// Results for 60 seconds if omitted.
    pub caching: Option<Caching>,
    /// From 5 to 1500; Cloudflare's default for the account's plan if never
    /// set. Cloudflare keeps the last one it was given, so once set it can be
    /// changed but not left out.
    pub origin_connection_limit: Option<u32>,
}

#[cfg(not(spelter_function))]
impl crate::remote::plain::Plain for Config {
    const KIND: &'static str = "hyperdrive";
    const PATH: &'static str = "hyperdrive/configs";
    const ID: &'static str = "id";
    const LONGEST: usize = 64;
    const UPDATE: crate::remote::plain::Update = crate::remote::plain::Update::Patch;
    const WRITE_ONLY: &'static [&'static str] = &["password"];
    const MISSING: Option<(u16, u64)> = Some((404, 2006));
    const KEPT: &'static [&'static str] = &["origin_connection_limit"];

    fn absent() -> serde_json::Map<String, serde_json::Value> {
        let caching = serde_json::to_value(Caching::max_age(60)).unwrap_or_default();
        serde_json::Map::from_iter([("caching".to_owned(), caching)])
    }

    fn secret_body(secrets: &ConfigSecrets) -> serde_json::Map<String, serde_json::Value> {
        let password = secrets.password.expose().clone();
        serde_json::Map::from_iter([("password".to_owned(), password.into())])
    }

    // https://developers.cloudflare.com/hyperdrive/observability/troubleshooting/
    fn refusal(code: u64, said: &str) -> Option<String> {
        let why = match code {
            2008 => "Cloudflare cannot find the database's host in public DNS",
            2009 => {
                "the database's host is not a public address, and Hyperdrive reaches only public ones"
            }
            2010 => "Cloudflare cannot connect to the database's host and port",
            2011 => "the database refused the connection; let the public internet reach its port",
            2012 => "the database does not offer TLS, which Hyperdrive requires",
            2013 => "the database refused the user and password",
            2014 => "the database named in the origin does not exist on that server",
            2015 => return Some(unconnected(said)),
            2016 => "the user cannot run Hyperdrive's test query; give it read and write access",
            2017 => "another Hyperdrive configuration on the account has that name",
            _ => return None,
        };
        Some(why.to_owned())
    }

    fn passes(code: u64, said: &str) -> bool {
        code == 2015 && last_word(said) == NOT_YET
    }

    fn read_back(body: &mut serde_json::Map<String, serde_json::Value>) {
        if let Some(serde_json::Value::Object(origin)) = body.get_mut("origin") {
            private(origin);
        }
        let Some(caching) = body.get_mut("caching").and_then(|c| c.as_object_mut()) else {
            return;
        };
        if caching.get("disabled") == Some(&true.into()) {
            caching.retain(|field, _| field == "disabled");
        }
        caching.retain(|field, value| match field.as_str() {
            "max_age" => *value != 60,
            "stale_while_revalidate" => *value != 15,
            _ => true,
        });
    }

    fn shaped(body: &mut serde_json::Map<String, serde_json::Value>) {
        if let Some(serde_json::Value::Object(origin)) = body.get_mut("origin") {
            private(origin);
        }
        if let Some(password) = body.remove("password") {
            let origin = body
                .entry("origin")
                .or_insert_with(|| serde_json::json!({}));
            origin["password"] = password;
        }
    }

    fn kept_locally(request: &spelter::Apply<'_, Self>, attrs: &ConfigAttrs) -> Result<()> {
        let password = request.secrets.password.expose();
        if let Some(prior) = &request.prior {
            let before = crate::remote::plain::local::<Self>(request.identity, prior.props)?;
            if before.id != attrs.id {
                crate::local::forget_connection(&before.id)?;
            }
        }
        crate::local::keep_connection(&attrs.id, &connection(&request.props.origin, password)?)
    }

    fn forgotten_locally(attrs: &ConfigAttrs) -> Result<()> {
        crate::local::forget_connection(&attrs.id)
    }
}

/// While Cloudflare does not reach a private service it just made.
#[cfg(not(spelter_function))]
const NOT_YET: &str = "http_request_error";

/// Cloudflare ends its answer with a word for what happened, and gives no list
/// of them.
#[cfg(not(spelter_function))]
fn last_word(said: &str) -> &str {
    let word = said.rsplit(": ").next().unwrap_or_default().trim();
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
    match word.chars().all(plain) {
        true => word,
        false => "",
    }
}

#[cfg(not(spelter_function))]
fn unconnected(said: &str) -> String {
    let again = "Then deploy again, which goes on from here";
    match last_word(said) {
        "destination_unavailable" => format!(
            "nothing connects the database's tunnel to Cloudflare. Run `wrangler tunnel run` with the tunnel's name on a machine in that network. {again}"
        ),
        "connection_timeout" => format!(
            "the database does not answer at its host and port. Start it, or correct them. {again}"
        ),
        "dns_error" => format!(
            "the tunnel's network does not know the database's host name. Start the database, or correct the host. {again}"
        ),
        NOT_YET => format!(
            "Cloudflare did not reach the database's private service for half a minute ({NOT_YET}). One that was just made takes a few seconds. Deploy again in a moment, which goes on from here"
        ),
        "" => "Cloudflare could not connect to the database and does not say why".to_owned(),
        word => format!("Cloudflare could not connect to the database, and says only {word}"),
    }
}

/// The service knows where a private database is.
#[cfg(not(spelter_function))]
fn private(origin: &mut serde_json::Map<String, serde_json::Value>) {
    if origin.get("service_id").is_some_and(|id| !id.is_null()) {
        origin.retain(|field, _| !["host", "port"].contains(&field.as_str()));
    }
}

#[cfg(not(spelter_function))]
fn connection(origin: &Origin, password: &str) -> Result<String> {
    let host = &origin.host;
    let odd = |c: char| c.is_control() || c.is_whitespace() || "/?#@[]".contains(c);
    if host.is_empty() || host.chars().any(odd) {
        return Err(spelter::Error::invalid(format!(
            "the Hyperdrive origin's host {host:?} is not a host name or address"
        )));
    }
    let host = match host.contains(':') {
        true => format!("[{host}]"),
        false => host.clone(),
    };
    let escaped = |text: &str| -> String {
        text.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    Ok(format!(
        "postgres://{}:{}@{host}:{}/{}",
        escaped(&origin.user),
        escaped(password),
        origin.port,
        escaped(&origin.database)
    ))
}

/// The capability to reach the database of the Hyperdrive configuration
/// `H`, with [`Postgres::connect`].
#[cfg(feature = "postgres")]
pub struct Postgres<H> {
    hyperdrive: ::worker::Hyperdrive,
    declared: PhantomData<fn() -> H>,
}

#[cfg(feature = "postgres")]
impl<H> spelter::Bindings<crate::worker::Worker> for Postgres<H>
where
    H: Declare<Resource = Config> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<spelter::Grant<crate::worker::Worker, String>> {
        let name = crate::binding::binding_name_of::<H>();
        let config = cx.resolve::<H>();
        Ok(
            spelter::Grant::new("Cloudflare.Hyperdrive.Connect", name.clone())
                .may("connect", &config)
                .allow(crate::binding::Allow::binding(
                    &name,
                    "hyperdrive",
                    [("id", spelter::Input::from(&config.id).erase())],
                )),
        )
    }

    async fn connect(name: String, env: &crate::worker::Env) -> spelter::Result<Self> {
        Ok(Postgres {
            hyperdrive: env.hyperdrive(&name).map_err(|error| {
                spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
            })?,
            declared: PhantomData,
        })
    }
}

#[cfg(feature = "postgres")]
impl<H> Postgres<H> {
    /// A client over TLS, unless the binding's address says
    /// `sslmode=disable`, as local Wrangler's does; a server that declines
    /// TLS is refused. When its connection ends, its next query fails with
    /// "connection closed", and why is in the Worker's log.
    pub async fn connect(&self) -> spelter::Result<tokio_postgres::Client> {
        use ::worker::{SecureTransport, Socket, postgres_tls::PassthroughTls};
        let (config, tls) = transport(&self.hyperdrive.connection_string())?;
        let socket = Socket::builder()
            .secure_transport(match tls {
                true => SecureTransport::StartTls,
                false => SecureTransport::Off,
            })
            .connect(self.hyperdrive.host(), self.hyperdrive.port())?;
        let client = match tls {
            true => {
                let (client, connection) = (config.connect_raw(socket, PassthroughTls))
                    .await
                    .map_err(postgres)?;
                drive(connection);
                client
            }
            false => {
                let (client, connection) = (config.connect_raw(socket, tokio_postgres::NoTls))
                    .await
                    .map_err(postgres)?;
                drive(connection);
                client
            }
        };
        Ok(client)
    }
}

#[cfg(feature = "postgres")]
fn postgres(error: tokio_postgres::Error) -> spelter::Error {
    match std::error::Error::source(&error) {
        Some(cause) => spelter::Error::msg(format!("Postgres: {error}: {cause}")),
        None => spelter::Error::msg(format!("Postgres: {error}")),
    }
}

#[cfg(feature = "postgres")]
fn transport(address: &str) -> spelter::Result<(tokio_postgres::Config, bool)> {
    use tokio_postgres::config::SslMode;
    let mut config: tokio_postgres::Config = address.parse().map_err(postgres)?;
    if config.get_ssl_mode() == SslMode::Disable {
        return Ok((config, false));
    }
    config.ssl_mode(SslMode::Require);
    Ok((config, true))
}

#[cfg(feature = "postgres")]
fn drive(
    connection: impl std::future::Future<Output = Result<(), tokio_postgres::Error>> + 'static,
) {
    ::worker::wasm_bindgen_futures::spawn_local(async move {
        if let Err(error) = connection.await {
            ::worker::console_error!("the Postgres connection through Hyperdrive ended: {error}");
        }
    });
}

#[cfg(all(test, not(spelter_function)))]
mod tests {
    use serde_json::{Value, json};
    use spelter::testing::{Canary, SECRET_CANARY};
    use spelter::{Action, App, MemoryState, Options, Stack};

    use super::{Caching, Config, Origin};
    use crate::Cloudflare;
    use crate::remote::simulator::{self, ACCOUNT, Account};

    type Shared = std::sync::Arc<std::sync::Mutex<Account>>;

    struct Rotated;

    impl spelter::SecretSource for Rotated {
        const NAME: &'static str = "SPELTER_ROTATED_PASSWORD";

        fn read() -> spelter::Result<spelter::Secret<String>> {
            Ok(spelter::Secret::new("rotated p@ss/word".to_owned()))
        }
    }

    fn configs(account: &Shared) -> Vec<Value> {
        let account = account.lock().unwrap();
        account
            .plain
            .get("hyperdrive/configs")
            .cloned()
            .unwrap_or_default()
    }

    fn notes(host: &str) -> Origin {
        Origin::postgres(host, "notes", "app")
    }

    fn app(server: &wiremock::MockServer, state: &MemoryState, config: fn() -> Config) -> App {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(config());
                Ok(())
            })
    }

    #[tokio::test]
    async fn the_password_goes_inside_the_origin_and_nowhere_else() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let first = || Config::new("Notes", notes("db.example.com"), Canary);
        app(&server, &state, first).deploy(&options).await.unwrap();
        let made = configs(&account);
        assert_eq!(made[0]["origin"]["password"], SECRET_CANARY);
        assert_eq!(made[0]["origin"]["host"], "db.example.com");
        assert_eq!(made[0]["origin"]["scheme"], "postgres");
        assert_eq!(made[0]["caching"], json!({"disabled": false}));
        let plan = app(&server, &state, first).plan(&options).await.unwrap();
        assert_eq!(
            plan.change("Notes").unwrap().action,
            Action::Noop,
            "{}",
            plan.render(false)
        );
        let exported = app(&server, &state, first)
            .export_state(&options)
            .await
            .unwrap();
        assert!(
            !serde_json::to_string(&exported)
                .unwrap()
                .contains(SECRET_CANARY)
        );

        let id = made[0]["id"].as_str().unwrap().to_owned();
        let writes = account.lock().unwrap().writes.len();
        let rotated = || Config::new("Notes", notes("db.example.com"), Rotated);
        let plan = app(&server, &state, rotated).plan(&options).await.unwrap();
        assert_eq!(plan.change("Notes").unwrap().action, Action::Update);
        assert!(!plan.render(false).contains("rotated"));
        app(&server, &state, rotated)
            .deploy(&options)
            .await
            .unwrap();
        let now = configs(&account);
        assert_eq!(
            (&now[0]["origin"]["password"], &now[0]["origin"]["host"]),
            (&json!("rotated p@ss/word"), &json!("db.example.com"))
        );
        assert_eq!(
            account.lock().unwrap().writes[writes..],
            [format!("PATCH hyperdrive/configs/{id}")]
        );

        let cached =
            || Config::new("Notes", notes("db2.example.com"), Rotated).caching(Caching::disabled());
        app(&server, &state, cached).deploy(&options).await.unwrap();
        let now = configs(&account);
        assert_eq!(
            (&now[0]["origin"]["host"], &now[0]["caching"]["disabled"]),
            (&json!("db2.example.com"), &json!(true))
        );
        let plan = app(&server, &state, cached).plan(&options).await.unwrap();
        assert_eq!(
            plan.change("Notes").unwrap().action,
            Action::Noop,
            "{}",
            plan.render(false)
        );
    }

    #[tokio::test]
    async fn caching_at_its_defaults_is_no_drift_and_a_cleared_limit_is_sent() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let plain = || Config::new("Notes", notes("db.example.com"), Canary);
        app(&server, &state, plain).deploy(&options).await.unwrap();
        assert_eq!(configs(&account)[0]["caching"], json!({"disabled": false}));
        let plan = app(&server, &state, plain).plan(&options).await.unwrap();
        assert_eq!(
            plan.change("Notes").unwrap().action,
            Action::Noop,
            "{}",
            plan.render(false)
        );
        let drift = app(&server, &state, plain).drift(&options).await.unwrap();
        assert_eq!(
            drift.resources.get("Notes"),
            Some(&spelter::Drift::Unchanged)
        );

        let longer = || {
            Config::new("Notes", notes("db.example.com"), Canary)
                .caching(Caching::max_age(120).stale_while_revalidate(30))
        };
        app(&server, &state, longer).deploy(&options).await.unwrap();
        let held = json!({"disabled": false, "max_age": 120, "stale_while_revalidate": 30});
        assert_eq!(configs(&account)[0]["caching"], held);
        let drift = app(&server, &state, longer).drift(&options).await.unwrap();
        assert_eq!(
            drift.resources.get("Notes"),
            Some(&spelter::Drift::Unchanged)
        );
        account
            .lock()
            .unwrap()
            .plain
            .get_mut("hyperdrive/configs")
            .unwrap()[0]["caching"]["max_age"] = json!(300);
        let drift = app(&server, &state, longer).drift(&options).await.unwrap();
        assert_eq!(drift.resources.get("Notes"), Some(&spelter::Drift::Changed));

        let limited =
            || Config::new("Notes", notes("db.example.com"), Canary).origin_connection_limit(10u32);
        app(&server, &state, limited)
            .deploy(&options)
            .await
            .unwrap();
        assert_eq!(configs(&account)[0]["origin_connection_limit"], json!(10));
        let writes = account.lock().unwrap().writes.len();
        let refused = app(&server, &state, plain).plan(&options).await;
        let refused = refused.unwrap_err().to_string();
        assert!(
            refused.contains("no longer declares origin_connection_limit, and Cloudflare keeps the last one it was given, 10. Declare the origin_connection_limit you want"),
            "{refused}"
        );
        assert_eq!(account.lock().unwrap().writes.len(), writes);
        let raised =
            || Config::new("Notes", notes("db.example.com"), Canary).origin_connection_limit(60u32);
        app(&server, &state, raised).deploy(&options).await.unwrap();
        assert_eq!(configs(&account)[0]["origin_connection_limit"], json!(60));
    }

    struct Wrong;

    impl spelter::SecretSource for Wrong {
        const NAME: &'static str = "SPELTER_WRONG_PASSWORD";

        fn read() -> spelter::Result<spelter::Secret<String>> {
            Ok(spelter::Secret::new("wrong".to_owned()))
        }
    }

    #[tokio::test]
    async fn a_refused_origin_is_said_in_words_and_never_with_the_password() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let wrong = || Config::new("Notes", notes("db.example.com"), Wrong);
        let refused = app(&server, &state, wrong)
            .deploy(&options)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("the database refused the user and password (code 2013)"),
            "{refused}"
        );
        let nowhere = || Config::new("Notes", notes("nowhere.example.com"), Canary);
        let refused = app(&server, &state, nowhere)
            .deploy(&options)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused
                .contains("Cloudflare cannot find the database's host in public DNS (code 2008)"),
            "{refused}"
        );
        assert!(configs(&account).is_empty());

        let right = || Config::new("Notes", notes("db.example.com"), Canary);
        app(&server, &state, right).deploy(&options).await.unwrap();
        let refused = app(&server, &state, wrong)
            .deploy(&options)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("the database refused the user and password (code 2013)"),
            "{refused}"
        );
        assert!(
            !refused.contains("wrong") && !refused.contains(SECRET_CANARY),
            "{refused}"
        );
    }

    #[test]
    fn every_origin_refusal_has_words() {
        use crate::remote::plain::Plain;
        for code in [2008, 2009, 2010, 2011, 2012, 2013, 2014, 2016, 2017] {
            assert!(Config::refusal(code, "").is_some(), "{code}");
        }
        let said = |word: &str| {
            let said = format!(
                "Failed to connect to the provided database: Server connection attempt failed: {word}"
            );
            Config::refusal(2015, &said).unwrap()
        };
        assert!(said("destination_unavailable").contains("Run `wrangler tunnel run`"));
        assert!(said("connection_timeout").starts_with("the database does not answer"));
        assert!(said("dns_error").starts_with("the tunnel's network does not know"));
        assert!(said("tls_error").ends_with("and says only tls_error"));
        assert!(said("for user App with P@ss").ends_with("does not say why"));
    }

    #[tokio::test]
    async fn a_private_origin_is_refused_with_cloudflares_answer() {
        let (server, account) = simulator::account().await;
        let local = || Config::new("Notes", notes("localhost"), Canary);
        let refused = app(&server, &MemoryState::new(), local)
            .deploy(&Options::stage("prod"))
            .await;
        let refused = refused.unwrap_err().to_string();
        assert!(
            refused.contains("is not a public address") && refused.contains("(code 2009)"),
            "{refused}"
        );
        assert!(!refused.contains(SECRET_CANARY), "{refused}");
        assert!(configs(&account).is_empty());
    }

    #[tokio::test]
    async fn a_configuration_made_by_hand_is_adopted_with_the_declared_password() {
        let (server, account) = simulator::account().await;
        let theirs = json!({
            "id": "4ad0b1e0000000000000000000000001", "name": "notes",
            "origin": {"host": "db.example.com", "port": 5432, "database": "notes", "user": "app", "scheme": "postgres", "password": "by hand"},
            "caching": {"disabled": false, "max_age": 60, "stale_while_revalidate": 15},
        });
        account
            .lock()
            .unwrap()
            .plain
            .insert("hyperdrive/configs".to_owned(), vec![theirs]);
        let named = || Config::new("Notes", notes("db.example.com"), Canary).name("notes");
        let state = MemoryState::new();
        let refused = app(&server, &state, named)
            .plan(&Options::stage("prod"))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("--adopt"), "{refused}");
        let adopting = Options {
            adopt: true,
            ..Options::stage("prod")
        };
        app(&server, &state, named).deploy(&adopting).await.unwrap();
        assert_eq!(configs(&account)[0]["origin"]["password"], SECRET_CANARY);
    }

    #[test]
    fn a_local_connection_brackets_an_address_and_refuses_a_host_that_is_not_one() {
        let at = |host: &str| super::connection(&notes(host), "p@ss word");
        assert_eq!(
            at("::1").unwrap(),
            "postgres://app:p%40ss%20word@[::1]:5432/notes"
        );
        assert_eq!(
            at("db.example.com").unwrap(),
            "postgres://app:p%40ss%20word@db.example.com:5432/notes"
        );
        for bad in [
            "db.example.com\nEVIL=1",
            "db example.com",
            "db/x",
            "",
            "evil@db",
        ] {
            let refused = at(bad).unwrap_err().to_string();
            assert!(
                refused.contains("is not a host name or address") && !refused.contains("p@ss"),
                "{refused}"
            );
        }
    }

    async fn locally_alone(
        root: &std::path::Path,
        config: fn() -> Config,
    ) -> spelter::Result<spelter::Deployment> {
        let store = spelter::LocalState::new(root.join("state"));
        let app = Stack::new("web").program(move |cx| async move {
            cx.add(config());
            Ok(())
        });
        let deploy = app.deploy_dev("dev", Cloudflare::local(), &store);
        crate::local::ROOT.scope(root.to_path_buf(), deploy).await
    }

    #[tokio::test]
    async fn locally_a_renamed_configuration_leaves_no_password_behind() {
        let root = tempfile::tempdir().unwrap();
        let kept = root.path().join("local").join("hyperdrive-connections");
        let notes_named = || Config::new("Notes", notes("localhost"), Canary).name("notes");
        let archive_named = || Config::new("Notes", notes("localhost"), Canary).name("archive");
        locally_alone(root.path(), notes_named).await.unwrap();
        locally_alone(root.path(), archive_named).await.unwrap();
        assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let odd = || Config::new("Notes", notes("db\nEVIL=1"), Canary).name("archive");
        let refused = locally_alone(root.path(), odd)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("is not a host name or address"),
            "{refused}"
        );
    }

    #[cfg(feature = "postgres")]
    mod tls {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];

        async fn declining_server() -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut first = [0u8; 8];
                stream.read_exact(&mut first).await.unwrap();
                if first == SSL_REQUEST {
                    stream.write_all(b"N").await.unwrap();
                }
                let mut rest = Vec::new();
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(300),
                    stream.read_to_end(&mut rest),
                )
                .await;
                [first.to_vec(), rest].concat()
            });
            (port, seen)
        }

        #[tokio::test]
        async fn only_disable_connects_without_tls_and_a_server_that_declines_it_is_refused() {
            for mode in ["", "?sslmode=prefer", "?sslmode=require"] {
                let (port, seen) = declining_server().await;
                let address = format!("postgres://app:s3cret-pw@127.0.0.1:{port}/notes{mode}");
                let (config, tls) = super::super::transport(&address).unwrap();
                assert!(tls, "{mode}");
                let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                let refused = config
                    .connect_raw(stream, tokio_postgres::NoTls)
                    .await
                    .err()
                    .unwrap();
                assert!(
                    format!("{refused:?}").contains("does not support TLS"),
                    "{mode}: {refused}"
                );
                let seen = seen.await.unwrap();
                assert_eq!(seen, SSL_REQUEST, "{mode}");
            }
            let (port, seen) = declining_server().await;
            let address =
                format!("postgres://app:s3cret-pw@127.0.0.1:{port}/notes?sslmode=disable");
            let (config, tls) = super::super::transport(&address).unwrap();
            assert!(!tls);
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                config.connect_raw(stream, tokio_postgres::NoTls),
            )
            .await;
            assert_ne!(seen.await.unwrap()[..8], SSL_REQUEST);
        }
    }

    #[cfg(feature = "postgres")]
    mod binding {
        use super::*;
        use crate::hyperdrive::Postgres;
        use crate::worker::{Request, Response, Worker};

        spelter::declare! {
            pub Notes: Config = Config::new("Notes", Origin::postgres("db.example.com", "notes", "app"), Canary);
        }

        #[derive(spelter::Bindings)]
        pub struct Api {
            db: Postgres<Notes>,
        }

        async fn read(api: &Api, _: Request) -> spelter::Result<Response> {
            let _ = &api.db;
            Ok(Response::ok(""))
        }

        #[allow(dead_code)]
        #[derive(spelter::Bindings)]
        struct Both {
            api: Api,
            archive: other::Archive,
        }

        fn module(dir: &std::path::Path) -> spelter::Artifact {
            use spelter::Bindings;
            std::fs::write(dir.join("index.js"), "export default {}").unwrap();
            let evidence = crate::build::evidence(&<Both as Bindings<Worker>>::CONTRACT);
            std::fs::write(dir.join("index_bg.wasm"), evidence).unwrap();
            spelter::Artifact::from_path(dir).unwrap()
        }

        #[tokio::test]
        async fn a_worker_is_bound_to_the_configuration_by_its_id() {
            let (server, account) = simulator::account().await;
            account.lock().unwrap().subdomain = Some("team".into());
            let dir = tempfile::tempdir().unwrap();
            let app = Stack::new("web")
                .state_key(spelter::Secret::new([7; 32]))
                .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
                .state(MemoryState::new())
                .program(|cx| async move {
                    cx.add(Worker::new("Api").handler(read));
                    Ok(())
                });
            let options = Options::stage("prod");
            let deploy = app.deploy(&options);
            crate::build::PREBUILT
                .scope(module(dir.path()), deploy)
                .await
                .unwrap();
            let id = configs(&account)[0]["id"].clone();
            let account = account.lock().unwrap();
            let script = account.scripts.values().next().unwrap();
            let bound: Vec<&Value> = (script.metadata["bindings"].as_array().unwrap().iter())
                .filter(|binding| binding["type"] == "hyperdrive")
                .collect();
            assert_eq!(
                bound,
                [&json!({"name": "NOTES", "type": "hyperdrive", "id": id})]
            );
        }

        mod other {
            use super::*;

            spelter::declare! {
                pub Notes: Config = Config::new("ArchiveDb", Origin::postgres("localhost", "archive", "app"), Canary);
            }

            #[derive(spelter::Bindings)]
            pub struct Archive {
                db: Postgres<Notes>,
            }

            pub async fn read(archive: &Archive, _: Request) -> spelter::Result<Response> {
                let _ = &archive.db;
                Ok(Response::ok(""))
            }
        }

        async fn locally(
            root: &std::path::Path,
            both: bool,
            clash: bool,
        ) -> spelter::Result<spelter::Deployment> {
            locally_as(root, "dev", both, clash).await
        }

        async fn locally_as(
            root: &std::path::Path,
            stage: &str,
            both: bool,
            clash: bool,
        ) -> spelter::Result<spelter::Deployment> {
            let dir = root.join("module");
            std::fs::create_dir_all(&dir).unwrap();
            let module = module(&dir);
            let store = spelter::LocalState::new(root.join("state"));
            let app = Stack::new("web").program(move |cx| async move {
                cx.add(Worker::new("Api").handler(read));
                if both {
                    cx.add(Worker::new("Reports").handler(read));
                }
                if clash {
                    cx.add(Worker::new("Archive").handler(other::read));
                }
                Ok(())
            });
            let deploy = app.deploy_dev(stage, Cloudflare::local(), &store);
            crate::local::ROOT
                .scope(
                    root.to_path_buf(),
                    crate::build::PREBUILT.scope(module, deploy),
                )
                .await
        }

        #[tokio::test]
        async fn locally_two_stages_keep_apart_and_a_users_own_env_is_left_alone() {
            let root = tempfile::tempdir().unwrap();
            let dev = locally_as(root.path(), "dev", false, false).await.unwrap();
            locally_as(root.path(), "qa", false, false).await.unwrap();
            let workers = dev.resources_of::<Worker<()>>().unwrap();
            let config = std::path::PathBuf::from(workers["Api"].config.clone().unwrap());
            let env = config.with_file_name(".env");
            let held = std::fs::read_to_string(&env).unwrap();
            assert!(
                held.starts_with("CLOUDFLARE_HYPERDRIVE_LOCAL_CONNECTION_STRING_NOTES="),
                "{held}"
            );
            assert_eq!(held.lines().count(), 1, "{held}");

            std::fs::write(&env, "MY_VAR=1\n").unwrap();
            let refused = locally_as(root.path(), "dev", true, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains("holds lines Spelter did not write"),
                "{refused}"
            );
            assert_eq!(std::fs::read_to_string(&env).unwrap(), "MY_VAR=1\n");
        }

        #[tokio::test]
        async fn locally_every_worker_has_every_database_in_a_file_only_its_owner_reads() {
            let root = tempfile::tempdir().unwrap();
            let deployed = locally(root.path(), true, false).await.unwrap();
            let workers = deployed.resources_of::<Worker<()>>().unwrap();
            let config = std::path::PathBuf::from(workers["Api"].config.clone().unwrap());
            let written: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
            let id = &written["hyperdrive"][0]["id"];
            assert_eq!(
                written["hyperdrive"],
                json!([{"binding": "NOTES", "id": id}])
            );
            assert!(
                !String::from_utf8_lossy(&std::fs::read(&config).unwrap()).contains(SECRET_CANARY)
            );
            let expected = format!(
                "CLOUDFLARE_HYPERDRIVE_LOCAL_CONNECTION_STRING_NOTES=postgres://app:{SECRET_CANARY}@db.example.com:5432/notes\n"
            );
            for worker in ["Api", "Reports"] {
                let config = std::path::PathBuf::from(workers[worker].config.clone().unwrap());
                let env = config.with_file_name(".env");
                assert_eq!(std::fs::read_to_string(&env).unwrap(), expected, "{worker}");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(&env).unwrap().permissions().mode();
                    assert_eq!(mode & 0o777, 0o600);
                }
            }
            let state: Vec<u8> = std::fs::read_dir(root.path().join("state"))
                .unwrap()
                .flat_map(|entry| std::fs::read(entry.unwrap().path()).unwrap_or_default())
                .collect();
            assert!(!String::from_utf8_lossy(&state).contains(SECRET_CANARY));

            let refused = locally(root.path(), true, true)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains("bind NOTES to different Hyperdrive configurations"),
                "{refused}"
            );
        }
    }
}
