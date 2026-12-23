//! Private services: an HTTP service or a database on a network of one's own,
//! which Cloudflare reaches [through a tunnel](https://developers.cloudflare.com/workers-vpc/)
//! and nobody else reaches through Cloudflare.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::private::{Client, Service};
//! use spelter_cloudflare::tunnel::Tunnel;
//! use spelter_cloudflare::worker::{Request, Response, Worker};
//!
//! declare! {
//!     pub Office: Tunnel = Tunnel::new("Office");
//!     pub Wiki: Service = |cx: &Scope| {
//!         Service::http("Wiki", "wiki.internal", &cx.resolve::<Office>().id)
//!     };
//!     pub Api: Worker<ApiDeps> = Worker::new("Api").handler(read);
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     wiki: Client<Wiki>,
//! }
//!
//! async fn read(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     deps.wiki.fetch(Request::get(request.path())).await
//! }
//! ```
//!
//! The tunnel's connector, `cloudflared`, runs on a machine in that network.
//! `wrangler tunnel run` starts one by the tunnel's name. Until it runs, a
//! request fails and says so.
//!
//! Cloudflare calls these [VPC services](https://developers.cloudflare.com/workers-vpc/configuration/vpc-services/)
//! and has them in beta.

use std::marker::PhantomData;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(not(spelter_function))]
use serde_json::{Map, json};
use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};
use wasm_bindgen::JsCast;

use crate::binding::{Allow, binding_name_of};
#[cfg(not(spelter_function))]
use crate::remote::plain::{Plain, Update, User};
use crate::worker::{Env, Request, Response, Target, Worker, unredirected};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    Http,
    Https,
}

/// What of the service's certificate [Cloudflare checks](https://developers.cloudflare.com/workers-vpc/configuration/vpc-services/#tls-certificate-verification-mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verify {
    /// That an authority it trusts issued it, for the service's host.
    #[serde(rename = "verify_full")]
    Full,
    /// That an authority it trusts issued it, for whatever host.
    #[serde(rename = "verify_ca")]
    Issuer,
    #[serde(rename = "disabled")]
    Nothing,
}

#[derive(Deserialize)]
struct Record {
    service_id: String,
    name: String,
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    host: Value,
    http_port: Option<u16>,
    https_port: Option<u16>,
    tcp_port: Option<u16>,
    app_protocol: Option<String>,
    tls_settings: Option<Value>,
    account_id: Option<String>,
}

fn without_nulls(value: Value) -> Value {
    match value {
        Value::Object(fields) => (fields.into_iter())
            .filter(|(_, value)| !value.is_null())
            .map(|(field, value)| (field, without_nulls(value)))
            .collect(),
        other => other,
    }
}

impl Record {
    fn address(&self) -> String {
        let named = |field: &str| self.host[field].as_str().map(str::to_owned);
        named("hostname")
            .or_else(|| named("ipv4"))
            .or_else(|| named("ipv6"))
            .unwrap_or_default()
    }

    fn url(&self) -> String {
        let address = self.address();
        let host = match address.parse() {
            Ok(IpAddr::V6(_)) => format!("[{address}]"),
            _ => address,
        };
        match (self.https_port, self.http_port) {
            (Some(443), _) => format!("https://{host}"),
            (Some(port), _) => format!("https://{host}:{port}"),
            (None, Some(80) | None) => format!("http://{host}"),
            (None, Some(port)) => format!("http://{host}:{port}"),
        }
    }
}

#[spelter::attrs]
#[serde(from = "Record")]
pub struct ServiceAttrs {
    pub service_id: String,
    pub name: String,
    /// Where it is on its network, such as `http://wiki.internal:8080`.
    pub url: String,
    #[doc(hidden)]
    pub r#type: String,
    /// As Cloudflare keeps it, with the tunnel that reaches it.
    pub host: Value,
    pub http_port: Option<u16>,
    pub https_port: Option<u16>,
    pub tls_settings: Option<Value>,
    /// `None` in local development.
    pub account_id: Option<String>,
}

impl From<Record> for ServiceAttrs {
    fn from(record: Record) -> Self {
        ServiceAttrs {
            url: record.url(),
            service_id: record.service_id,
            name: record.name,
            r#type: record.r#type,
            host: without_nulls(record.host),
            http_port: record.http_port,
            https_port: record.https_port,
            tls_settings: record.tls_settings.map(without_nulls),
            account_id: record.account_id,
        }
    }
}

/// An HTTP service on a private network, which a Worker reaches with
/// [`Client`]. Made with [`Service::http`] or [`Service::https`].
#[spelter::resource("Cloudflare.Private.Service", attrs = ServiceAttrs, provider = crate::Cloudflare)]
pub struct Service {
    #[prop(required)]
    pub scheme: Scheme,
    /// A host name the connector's machine resolves, or an address.
    #[prop(required)]
    pub host: String,
    /// The [`Tunnel`](crate::tunnel::Tunnel)'s ID.
    #[prop(required)]
    pub tunnel_id: String,
    /// 80 for `http` and 443 for `https` if omitted.
    pub port: Option<u16>,
    /// [`Verify::Full`] if omitted. For `https` only.
    pub verify: Option<Verify>,
    /// The ID of an [`mtls::Certificate`](crate::mtls::Certificate) declared
    /// with `.ca(true)`, to trust beside the public authorities. For `https`
    /// only.
    pub authority: Option<String>,
    /// Generated from the stack, stage and ID if omitted. Unique on the
    /// account.
    pub name: Option<String>,
}

impl Service {
    /// The connector reaches it without encryption, inside the network.
    /// Between Cloudflare and the connector everything is encrypted.
    pub fn http(
        id: impl Into<String>,
        host: impl Into<Input<String>>,
        tunnel_id: impl Into<Input<String>>,
    ) -> Self {
        Self::new(id, Scheme::Http, host, tunnel_id)
    }

    pub fn https(
        id: impl Into<String>,
        host: impl Into<Input<String>>,
        tunnel_id: impl Into<Input<String>>,
    ) -> Self {
        Self::new(id, Scheme::Https, host, tunnel_id)
    }
}

#[spelter::attrs]
#[serde(from = "Record")]
pub struct PostgresAttrs {
    pub service_id: String,
    pub name: String,
    /// The host as declared.
    pub address: String,
    #[doc(hidden)]
    pub r#type: String,
    #[doc(hidden)]
    pub app_protocol: Option<String>,
    /// As Cloudflare keeps it, with the tunnel that reaches it.
    pub host: Value,
    pub tcp_port: Option<u16>,
    pub tls_settings: Option<Value>,
    /// `None` in local development.
    pub account_id: Option<String>,
}

impl From<Record> for PostgresAttrs {
    fn from(record: Record) -> Self {
        PostgresAttrs {
            address: record.address(),
            service_id: record.service_id,
            name: record.name,
            r#type: record.r#type,
            app_protocol: record.app_protocol,
            host: without_nulls(record.host),
            tcp_port: record.tcp_port,
            tls_settings: record.tls_settings.map(without_nulls),
            account_id: record.account_id,
        }
    }
}

/// A Postgres database on a private network, which Hyperdrive reaches: see
/// [`Origin::private`](crate::hyperdrive::Origin::private). The database has
/// to offer TLS.
#[spelter::resource("Cloudflare.Private.Postgres", attrs = PostgresAttrs, provider = crate::Cloudflare)]
pub struct Postgres {
    /// A host name the connector's machine resolves, or an address.
    #[prop(required)]
    pub host: String,
    /// The [`Tunnel`](crate::tunnel::Tunnel)'s ID.
    #[prop(required)]
    pub tunnel_id: String,
    /// 5432 if omitted.
    pub port: Option<u16>,
    /// [`Verify::Full`] if omitted, which a database reached by its address
    /// rarely passes: its certificate names a host.
    pub verify: Option<Verify>,
    /// The ID of an [`mtls::Certificate`](crate::mtls::Certificate) declared
    /// with `.ca(true)`, to trust beside the public authorities.
    pub authority: Option<String>,
    /// Generated from the stack, stage and ID if omitted. Unique on the
    /// account.
    pub name: Option<String>,
}

#[cfg(not(spelter_function))]
fn shaped(body: &mut Map<String, Value>, ports: impl FnOnce(&Value) -> Value, tls: bool) {
    if let Some(Value::String(host)) = body.get("host") {
        let network = json!({"tunnel_id": body.get("tunnel_id")});
        let place = match host.parse() {
            Ok(IpAddr::V4(_)) => json!({"ipv4": host, "network": network}),
            Ok(IpAddr::V6(_)) => json!({"ipv6": host, "network": network}),
            Err(_) => json!({"hostname": host, "resolver_network": network}),
        };
        body.insert("host".to_owned(), place);
        let port = body.get("port").cloned().unwrap_or_default();
        if let Value::Object(ports) = ports(&port) {
            body.extend(ports);
        }
        let mut settings = json!({"cert_verification_mode": Verify::Full});
        if let Some(mode) = body.get("verify").filter(|mode| !mode.is_null()) {
            settings["cert_verification_mode"] = mode.clone();
        }
        if let Some(id) = body.get("authority").filter(|id| !id.is_null()) {
            settings["certificate_authority"] = id.clone();
        }
        let settings = if tls { settings } else { Value::Null };
        body.insert("tls_settings".to_owned(), settings);
    }
    for prop in ["tunnel_id", "scheme", "port", "verify", "authority"] {
        body.remove(prop);
    }
}

#[cfg(not(spelter_function))]
fn checked(host: &str, verify: Option<Verify>, authority: Option<&String>) -> Option<String> {
    let odd = |c: char| c.is_control() || c.is_whitespace() || "/?#@[]".contains(c);
    let port = host.contains(':') && host.parse::<IpAddr>().is_err();
    if host.is_empty() || port || host.chars().any(odd) {
        return Some(format!(
            "the host {host:?} is not a host name or an address: write it without a scheme or a path, and the port with .port()"
        ));
    }
    (verify == Some(Verify::Nothing) && authority.is_some()).then(|| {
        "it trusts an authority and checks no certificate, so the authority would count for nothing: remove .authority(), or the .verify()".to_owned()
    })
}

#[cfg(not(spelter_function))]
const PATH: &str = "connectivity/directory/services";

// https://developers.cloudflare.com/api/resources/connectivity/subresources/directory/subresources/services/
#[cfg(not(spelter_function))]
pub(crate) const REACHED_THROUGH: User = User {
    path: PATH,
    id: "service_id",
    kind: "private-services",
    noun: "private service",
    at: &[
        "/host/network/tunnel_id",
        "/host/resolver_network/tunnel_id",
    ],
};

#[cfg(not(spelter_function))]
fn taken(code: u64, said: &str) -> Option<String> {
    let why = match said.contains("already exists for port") {
        true => {
            "the tunnel already has a service for that host and port, and takes each once. Use that service, or remove it"
        }
        false if said.contains("Service name") => {
            "another private service on the account has that name"
        }
        false => return None,
    };
    (code == 5101).then(|| why.to_owned())
}

#[cfg(not(spelter_function))]
fn place(tunnel: &str, host: &str, port: u16) -> Option<String> {
    let host = host.to_ascii_lowercase();
    Some(format!("{tunnel}/{host}:{port}"))
}

#[cfg(not(spelter_function))]
impl Plain for Service {
    const KIND: &'static str = REACHED_THROUGH.kind;
    const PATH: &'static str = PATH;
    const ID: &'static str = "service_id";
    const LONGEST: usize = 64;
    const UPDATE: Update = Update::Put;
    const MISSING: Option<(u16, u64)> = Some((404, 5104));
    const UNSEEN_USERS: Option<(&'static str, &'static str)> = Some((
        "a Worker outside this stack that reaches it, whose requests then fail",
        "Cloudflare does not say which Workers use a private service",
    ));

    fn check(props: &ServiceProps) -> Option<String> {
        if props.scheme == Scheme::Http && (props.verify.is_some() || props.authority.is_some()) {
            return Some("it is declared with Service::http, where there is no certificate to check: declare it with Service::https, or remove .verify() and .authority()".to_owned());
        }
        checked(&props.host, props.verify, props.authority.as_ref())
    }

    fn shaped(body: &mut Map<String, Value>) {
        let tls = body.get("scheme") == Some(&json!(Scheme::Https));
        let or = |port: &Value, usual: u16| match port.is_null() {
            true => json!(usual),
            false => port.clone(),
        };
        let ports = |port: &Value| match tls {
            true => json!({"type": "http", "http_port": null, "https_port": or(port, 443)}),
            false => json!({"type": "http", "http_port": or(port, 80), "https_port": null}),
        };
        shaped(body, ports, tls);
    }

    fn claim(props: &ServiceProps) -> Option<String> {
        let usual = match props.scheme {
            Scheme::Http => 80,
            Scheme::Https => 443,
        };
        place(&props.tunnel_id, &props.host, props.port.unwrap_or(usual))
    }

    fn refusal(code: u64, said: &str) -> Option<String> {
        taken(code, said)
    }
}

#[cfg(not(spelter_function))]
impl Plain for Postgres {
    const KIND: &'static str = REACHED_THROUGH.kind;
    const PATH: &'static str = PATH;
    const ID: &'static str = "service_id";
    const LONGEST: usize = 64;
    const UPDATE: Update = Update::Put;
    const MISSING: Option<(u16, u64)> = Some((404, 5104));
    const USED_BY: &'static [User] = &[User {
        path: "hyperdrive/configs",
        id: "id",
        kind: "hyperdrive",
        noun: "Hyperdrive configuration",
        at: &["/origin/service_id"],
    }];

    fn check(props: &PostgresProps) -> Option<String> {
        checked(&props.host, props.verify, props.authority.as_ref())
    }

    fn shaped(body: &mut Map<String, Value>) {
        let ports = |port: &Value| {
            let port = if port.is_null() { &json!(5432) } else { port };
            json!({"type": "tcp", "tcp_port": port, "app_protocol": "postgresql"})
        };
        shaped(body, ports, true);
    }

    fn claim(props: &PostgresProps) -> Option<String> {
        place(&props.tunnel_id, &props.host, props.port.unwrap_or(5432))
    }

    fn refusal(code: u64, said: &str) -> Option<String> {
        taken(code, said)
    }
}

/// The capability to send requests to the private service `S`, and to nothing
/// else on its network. The binding is named after `S`, so `Client<Wiki>` is
/// `WIKI`, with the service's address beside it as `WIKI_URL`.
pub struct Client<S> {
    target: Target,
    name: String,
    url: String,
    service: PhantomData<fn() -> S>,
}

impl<S> Bindings<Worker> for Client<S>
where
    S: Declare<Resource = Service> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<S>();
        let service = cx.resolve::<S>();
        let id = [("service_id", Input::from(&service.service_id).erase())];
        let url = [("text", Input::from(&service.url).erase())];
        Ok(Grant::new("Cloudflare.Private.Fetch", name.clone())
            .may("send requests to", &service)
            .allow(Allow::binding(&name, "vpc_service", id))
            .allow(Allow::binding(&format!("{name}_URL"), "plain_text", url)))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let fetcher = crate::binding::object(env, &name, "a private service")?;
        let fetcher: ::worker::worker_sys::Fetcher = fetcher.unchecked_into();
        let url = env.var(&format!("{name}_URL")).map_err(|error| {
            spelter::Error::invalid(format!("the variable {name}_URL is missing: {error}"))
        })?;
        Ok(Client {
            target: Target::Live(fetcher.into()),
            name,
            url: url.to_string(),
            service: PhantomData,
        })
    }
}

impl<S: Declare> Client<S> {
    /// A client whose service is at `url` and answers each request with
    /// `answer`, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering<F, Fut>(url: &str, answer: F) -> Self
    where
        F: Fn(Request) -> Fut + 'static,
        Fut: std::future::Future<Output = spelter::Result<Response>> + 'static,
    {
        Client {
            target: Target::Answering(std::sync::Arc::new(move |request| {
                Box::pin(answer(request))
            })),
            name: binding_name_of::<S>(),
            url: url.to_owned(),
            service: PhantomData,
        }
    }
}

impl<S> Client<S> {
    /// Send `request` to the service. A path alone is enough. Cloudflare
    /// sends every request here to the service [whatever host its URL
    /// names](https://developers.cloudflare.com/workers-vpc/api/#vpc-service),
    /// so another host is an error, and a redirect comes back as the response.
    pub async fn fetch(&self, request: Request) -> spelter::Result<Response> {
        let request = self.addressed(request)?;
        let answered = match &self.target {
            Target::Live(fetcher) => unredirected(fetcher, request).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Target::Answering(_) => self.target.fetch(request).await,
        };
        answered.map_err(|error| self.unreached(error))
    }

    fn addressed(&self, mut request: Request) -> spelter::Result<Request> {
        let (name, url) = (&self.name, &self.url);
        let uri = request.uri();
        let path = uri.path_and_query().map_or("/", |path| path.as_str());
        let full = format!("{url}{path}");
        let same = |to: &http::Uri| {
            let port = |uri: &http::Uri| {
                let usual = if uri.scheme_str() == Some("https") {
                    443
                } else {
                    80
                };
                uri.port_u16().unwrap_or(usual)
            };
            uri.scheme() == to.scheme() && uri.host() == to.host() && port(uri) == port(to)
        };
        let to: http::Uri = full.parse().map_err(|_| {
            spelter::Error::invalid(format!("the variable {name}_URL is not a URL: {url:?}"))
        })?;
        if uri.scheme().is_some() && !same(&to) {
            return Err(spelter::Error::invalid(format!(
                "a request through {name} goes to {url} whatever its URL says, and this one names {uri}: give only a path, or that address"
            )));
        }
        *request.uri_mut() = to;
        Ok(request)
    }

    // https://developers.cloudflare.com/workers-vpc/reference/troubleshooting/#connection-error-codes
    fn unreached(&self, error: spelter::Error) -> spelter::Error {
        let (name, said) = (&self.name, error.to_string());
        if said.contains("destination_unavailable") {
            return spelter::Error::not_ready(format!(
                "the private service {name} cannot be reached: it is down, or nothing connects its tunnel to Cloudflare. To connect the tunnel, run `wrangler tunnel run` with its name on a machine in that network"
            ));
        }
        spelter::Error::msg(format!("the private service {name} did not answer: {said}"))
    }
}

#[cfg(all(test, feature = "testing", not(spelter_function)))]
mod requests {
    use super::*;
    use spelter::ErrorKind;

    spelter::declare! {
        pub Wiki: Service = Service::http("Wiki", "wiki.internal", "t");
    }

    fn echoing() -> Client<Wiki> {
        Client::answering("http://wiki.internal:8080", |request: Request| async move {
            Ok(Response::ok(request.uri().to_string()))
        })
    }

    #[tokio::test]
    async fn a_request_goes_to_the_services_own_address() {
        let wiki = echoing();
        for url in ["/a?b=c", "http://wiki.internal:8080/a?b=c"] {
            let sent = wiki.fetch(Request::get(url)).await.unwrap();
            assert_eq!(
                sent.text_body().await.unwrap(),
                "http://wiki.internal:8080/a?b=c"
            );
        }
        for url in [
            "http://billing.internal:8080/a",
            "http://wiki.internal/a",
            "https://wiki.internal:8080/a",
        ] {
            let refused = wiki.fetch(Request::get(url)).await.unwrap_err();
            assert_eq!(
                refused.to_string(),
                format!(
                    "a request through WIKI goes to http://wiki.internal:8080 whatever its URL says, and this one names {url}: give only a path, or that address"
                )
            );
        }
    }

    #[tokio::test]
    async fn a_service_no_connector_reaches_says_what_to_run() {
        let failing = |said: &'static str| {
            Client::<Wiki>::answering("http://wiki.internal", move |_| async move {
                Err(spelter::Error::msg(said))
            })
        };
        let down = failing("ProxyError: destination_unavailable");
        let down = down.fetch(Request::get("/")).await.unwrap_err();
        assert_eq!(down.kind(), ErrorKind::NotReady);
        assert!(
            down.to_string().contains("run `wrangler tunnel run`"),
            "{down}"
        );
        let other = failing("ProxyError: dns_error");
        let other = other.fetch(Request::get("/")).await.unwrap_err();
        assert_eq!(
            other.to_string(),
            "the private service WIKI did not answer: ProxyError: dns_error"
        );
    }
}

#[cfg(all(test, not(spelter_function)))]
mod tests {
    use serde_json::{Value, json};
    use spelter::prelude::*;
    use spelter::testing::Canary;
    use spelter::{Action, App, MemoryState, Options, Stack};

    use super::{Postgres, Service, Verify};
    use crate::Cloudflare;
    use crate::hyperdrive::{Config, Origin};
    use crate::remote::simulator::{self, ACCOUNT, Account};
    use crate::tunnel::Tunnel;

    type Shared = std::sync::Arc<std::sync::Mutex<Account>>;
    type Program = fn(&mut Scope);

    fn services(account: &Shared) -> Vec<Value> {
        let account = account.lock().unwrap();
        let services = account.plain.get("connectivity/directory/services");
        services.cloned().unwrap_or_default()
    }

    fn add_theirs(account: &Shared, collection: &str, name: &str, id: &str) {
        let mut account = account.lock().unwrap();
        let all = account.plain.get_mut(collection).unwrap();
        let mut theirs = all[0].clone();
        theirs["name"] = json!(name);
        theirs[id] = json!("theirs");
        all.push(theirs);
    }

    fn app(server: &wiremock::MockServer, state: &MemoryState, program: Program) -> App {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |mut cx| async move {
                program(&mut cx);
                Ok(())
            })
    }

    fn options() -> Options {
        Options::stage("prod")
    }

    fn deleted(account: &Shared) -> Vec<String> {
        let account = account.lock().unwrap();
        let deletes = account.writes.iter().filter(|w| w.starts_with("DELETE"));
        deletes
            .map(|write| {
                write
                    .trim_start_matches("DELETE ")
                    .rsplit('/')
                    .nth(1)
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn a_service_is_put_whole_and_kept_through_every_change() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let made = async |program: Program| {
            app(&server, &state, program)
                .deploy(&options())
                .await
                .unwrap();
            let plan = app(&server, &state, program).plan(&options()).await;
            let again = plan.unwrap().change("Wiki").unwrap().action;
            assert_eq!(again, Action::Noop);
            let mut made = services(&account);
            assert_eq!(made.len(), 1, "{made:?}");
            made.remove(0)
        };
        let first = made(|cx| {
            let office = cx.add(Tunnel::new("Office"));
            cx.add(Service::http("Wiki", "wiki.internal", &office.id));
        })
        .await;
        let tunnel = first["host"]["resolver_network"]["tunnel_id"].clone();
        assert!(tunnel.is_string(), "{first}");
        assert_eq!(
            first,
            json!({
                "service_id": first["service_id"], "name": first["name"], "type": "http",
                "http_port": 80,
                "host": {"hostname": "wiki.internal", "resolver_network": {"tunnel_id": tunnel}},
            })
        );
        let second = made(|cx| {
            let office = cx.add(Tunnel::new("Office"));
            let wiki = Service::https("Wiki", "10.0.0.5", &office.id).port(8443);
            cx.add(wiki.verify(Verify::Issuer).authority("ca".to_owned()));
        })
        .await;
        assert_eq!(
            second,
            json!({
                "service_id": first["service_id"], "name": first["name"], "type": "http",
                "http_port": null, "https_port": 8443,
                "tls_settings": {"cert_verification_mode": "verify_ca", "certificate_authority": "ca"},
                "host": {"ipv4": "10.0.0.5", "network": {"tunnel_id": tunnel}},
            })
        );
        let third = made(|cx| {
            let office = cx.add(Tunnel::new("Office"));
            cx.add(Service::https("Wiki", "fd00::5", &office.id).name("wiki"));
        })
        .await;
        assert_eq!(
            third,
            json!({
                "service_id": first["service_id"], "name": "wiki", "type": "http",
                "http_port": null, "https_port": 443,
                "tls_settings": {"cert_verification_mode": "verify_full"},
                "host": {"ipv6": "fd00::5", "network": {"tunnel_id": tunnel}},
            })
        );
        account
            .lock()
            .unwrap()
            .plain
            .get_mut("connectivity/directory/services")
            .unwrap()[0]["https_port"] = json!(444);
        let program: Program = |cx| {
            let office = cx.add(Tunnel::new("Office"));
            cx.add(Service::https("Wiki", "fd00::5", &office.id).name("wiki"));
        };
        let forced = Options {
            force: true,
            ..options()
        };
        let drifted = app(&server, &state, program).plan(&forced).await.unwrap();
        let text = drifted.render(false);
        assert!(
            text.contains("https_port is 444 on Cloudflare; this deploy sets it to 443"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_lost_reply_is_found_by_name_and_a_name_someone_took_is_said() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let program: Program = |cx| {
            cx.add(Service::http("Wiki", "wiki.internal", "t"));
        };
        account.lock().unwrap().lose_next_create = true;
        let app = |program: Program| app(&server, &state, program);
        app(program).deploy(&options()).await.unwrap_err();
        app(program).deploy(&options()).await.unwrap();
        assert_eq!(services(&account).len(), 1);
        add_theirs(
            &account,
            "connectivity/directory/services",
            "db",
            "service_id",
        );
        let taking: Program = |cx| {
            cx.add(Service::http("Db", "db.internal", "t").name("db"));
        };
        let refused = app(taking).plan(&options()).await.map(|_| ());
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("--adopt"), "{refused}");
    }

    #[tokio::test]
    async fn what_cloudflare_would_take_and_not_do_is_refused_in_the_plan() {
        let (server, _) = simulator::account().await;
        for (program, why) in [
            (
                (|cx| {
                    let wiki = Service::http("Wiki", "wiki.internal", "t");
                    cx.add(wiki.verify(Verify::Nothing));
                }) as Program,
                "there is no certificate to check",
            ),
            (
                |cx| {
                    cx.add(Service::http("Wiki", "http://wiki.internal", "t"));
                },
                "write it without a scheme or a path",
            ),
            (
                |cx| {
                    cx.add(Postgres::new("Wiki", "db.internal:5433", "t"));
                },
                "the port with .port()",
            ),
            (
                |cx| {
                    let db = Postgres::new("Wiki", "db.internal", "t");
                    cx.add(db.verify(Verify::Nothing).authority("ca".to_owned()));
                },
                "the authority would count for nothing",
            ),
        ] {
            let app = app(&server, &MemoryState::new(), program);
            let refused = app.plan(&options()).await.map(|_| ()).unwrap_err();
            assert!(refused.to_string().contains(why), "{refused}");
        }
    }

    const OFFICE: Program = |cx| {
        let office = cx.add(Tunnel::new("Office"));
        cx.add(Service::http("Wiki", "wiki.internal", &office.id));
    };

    #[tokio::test]
    async fn a_tunnel_goes_after_its_services_and_not_while_another_uses_it() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let app = |program: Program| app(&server, &state, program);
        app(OFFICE).deploy(&options()).await.unwrap();
        app(|_| {}).deploy(&options()).await.unwrap();
        assert_eq!(deleted(&account), ["services", "cfd_tunnel"]);

        app(OFFICE).deploy(&options()).await.unwrap();
        add_theirs(
            &account,
            "connectivity/directory/services",
            "their-wiki",
            "service_id",
        );
        let refused = app(|_| {}).deploy(&options()).await.map(|_| ());
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("their-wiki is still there"), "{refused}");
        assert_eq!(deleted(&account).len(), 2);
        account.lock().unwrap().hidden = Some("connectivity/directory/services");
        let plan = app(|_| {}).plan(&options()).await.unwrap().to_string();
        assert!(plan.contains("may not list them"), "{plan}");
    }

    #[tokio::test]
    async fn a_service_moves_to_another_tunnel_and_the_first_goes_in_one_deploy() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let app = |program: Program| app(&server, &state, program);
        app(OFFICE).deploy(&options()).await.unwrap();
        let before = services(&account).remove(0);
        let moved: Program = |cx| {
            let lab = cx.add(Tunnel::new("Lab"));
            cx.add(Service::http("Wiki", "wiki.internal", &lab.id));
        };
        app(moved).deploy(&options()).await.unwrap();
        let after = services(&account).remove(0);
        assert_eq!(before["service_id"], after["service_id"]);
        assert_ne!(before["host"], after["host"]);
        assert_eq!(deleted(&account), ["cfd_tunnel"]);
        let refused = app(|cx| {
            let field = cx.add(Tunnel::new("Field"));
            cx.add(Service::http("Wiki", "wiki.internal/a", &field.id));
        });
        let refused = refused.deploy(&options()).await.map(|_| ());
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("without a scheme or a path"), "{refused}");
        assert_eq!(services(&account), [after]);
    }

    const NOTES: Program = |cx| {
        let office = cx.add(Tunnel::new("Office"));
        let db = cx.add(Postgres::new("Db", "db.internal", &office.id));
        cx.add(Config::new(
            "Notes",
            Origin::private(&db, "notes", "app"),
            Canary,
        ));
    };

    #[tokio::test]
    async fn a_first_deploy_stops_at_a_tunnel_nothing_runs_and_goes_on_from_there() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let app = |program: Program| app(&server, &state, program);
        let stopped = app(NOTES).deploy(&options()).await.map(|_| ());
        let stopped = stopped.unwrap_err().to_string();
        assert!(
            stopped.contains("wrangler tunnel run") && stopped.contains("deploy again"),
            "{stopped}"
        );
        let made = services(&account);
        assert_eq!(made.len(), 1);
        account.lock().unwrap().connected = true;
        account.lock().unwrap().database_down = true;
        let stopped = app(NOTES).deploy(&options()).await.map(|_| ());
        let stopped = stopped.unwrap_err().to_string();
        assert!(
            stopped.contains("the database does not answer"),
            "{stopped}"
        );
        account.lock().unwrap().database_down = false;
        app(NOTES).deploy(&options()).await.unwrap();
        assert_eq!(services(&account), made);
        assert_eq!(made[0]["app_protocol"], "postgresql");
        assert_eq!(made[0]["tcp_port"], 5432);
        let config = account.lock().unwrap().plain["hyperdrive/configs"][0].clone();
        let mut origin = config["origin"].clone();
        origin.as_object_mut().unwrap().remove("password");
        let service = &made[0]["service_id"];
        assert_eq!(
            origin,
            json!({"service_id": service, "database": "notes", "user": "app", "scheme": "postgres"})
        );
        let plan = app(NOTES).plan(&options()).await.unwrap();
        assert!(plan.is_noop(), "{plan}");

        let public: Program = |cx| {
            let origin = Origin::postgres("db.example.com", "notes", "app");
            cx.add(Config::new("Notes", origin, Canary));
        };
        let refused = app(public).deploy(&options()).await.map(|_| ());
        let refused = refused.unwrap_err().to_string();
        assert!(
            refused.contains("its connector still runs. Stop `cloudflared` wherever it runs with this tunnel, then try again (code 1022)"),
            "{refused}"
        );
        account.lock().unwrap().connected = false;
        app(public).deploy(&options()).await.unwrap();
        assert_eq!(deleted(&account), ["services", "cfd_tunnel", "cfd_tunnel"]);
        account.lock().unwrap().connected = true;
        app(NOTES).deploy(&options()).await.unwrap();
        account.lock().unwrap().connected = false;
        app(NOTES).destroy(&options()).await.unwrap();
        assert_eq!(
            deleted(&account)[3..],
            ["configs", "services", "cfd_tunnel"]
        );
    }

    #[tokio::test]
    async fn a_tunnel_takes_a_host_and_port_once() {
        let (server, account) = simulator::account().await;
        let both: Program = |cx| {
            cx.add(Postgres::new("Db", "db.internal", "t").name("db"));
            cx.add(Postgres::new("Copy", "DB.internal", "t").port(5432));
        };
        let refused = app(&server, &MemoryState::new(), both);
        let refused = refused.plan(&options()).await.map(|_| ()).unwrap_err();
        assert!(
            refused.to_string().ends_with("Db and Copy claim the same physical object of type Cloudflare.Private.Postgres: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/private-services/t/db.internal:5432"),
            "{refused}"
        );
        let named: Program = |cx| {
            cx.add(Postgres::new("Db", "db.internal", "t").name("db"));
            cx.add(Postgres::new("Copy", "copy.internal", "t").name("db"));
        };
        let refused = app(&server, &MemoryState::new(), named);
        let refused = refused.plan(&options()).await.map(|_| ()).unwrap_err();
        assert!(refused.to_string().contains("claim the same"), "{refused}");

        let state = MemoryState::new();
        let first: Program = |cx| {
            cx.add(Postgres::new("Db", "db.internal", "t").name("db"));
        };
        app(&server, &state, first)
            .deploy(&options())
            .await
            .unwrap();
        let made = services(&account);
        let other: Program = |cx| {
            cx.add(Postgres::new("Copy", "db.internal", "t"));
        };
        let adopting = Options {
            adopt: true,
            ..options()
        };
        let other = app(&server, &MemoryState::new(), other);
        for _ in 0..2 {
            account.lock().unwrap().lose_next_create = true;
            let refused = other.deploy(&adopting).await.map(|_| ()).unwrap_err();
            assert!(
                refused
                    .to_string()
                    .contains("the tunnel already has a service for that host and port"),
                "{refused}"
            );
        }
        assert_eq!(services(&account), made);
    }

    #[tokio::test]
    async fn a_new_service_is_waited_for_until_cloudflare_reaches_it() {
        for (refusals, reached) in [(5, true), (1000, false)] {
            let (server, account) = simulator::account().await;
            {
                let mut account = account.lock().unwrap();
                account.connected = true;
                account.unreached = refusals;
            }
            let state = MemoryState::new();
            let deployed = app(&server, &state, NOTES).deploy(&options()).await;
            assert_eq!(deployed.is_ok(), reached);
            if let Err(error) = deployed {
                let error = error.to_string();
                assert!(
                    error.contains("for half a minute (http_request_error)"),
                    "{error}"
                );
                account.lock().unwrap().unreached = 0;
                let made = services(&account);
                app(&server, &state, NOTES)
                    .deploy(&options())
                    .await
                    .unwrap();
                assert_eq!(services(&account), made);
            }
        }
    }

    #[tokio::test]
    async fn a_database_a_configuration_outside_the_stack_uses_stays() {
        let (server, account) = simulator::account().await;
        account.lock().unwrap().connected = true;
        let state = MemoryState::new();
        let app = |program: Program| app(&server, &state, program);
        app(NOTES).deploy(&options()).await.unwrap();
        add_theirs(&account, "hyperdrive/configs", "their-notes", "id");
        let refused = app(|_| {}).deploy(&options()).await.map(|_| ());
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("their-notes"), "{refused}");
        assert_eq!(services(&account).len(), 1);
    }

    #[tokio::test]
    async fn locally_both_are_stand_ins_at_the_declared_address() {
        use crate::remote::plain_tests::local;
        let wiki =
            local::<Service, Service>(|| Service::http("Wiki", "wiki.internal", "t").port(8080))
                .await;
        assert_eq!(wiki["url"], "http://wiki.internal:8080");
        assert!(wiki["account_id"].is_null(), "{wiki}");
        let db = local::<Postgres, Postgres>(|| Postgres::new("Db", "db.internal", "t")).await;
        assert_eq!(
            (&db["address"], &db["tcp_port"]),
            (&json!("db.internal"), &json!(5432))
        );
    }

    #[tokio::test]
    async fn locally_hyperdrive_connects_to_the_declared_address_itself() {
        let root = tempfile::tempdir().unwrap();
        let store = spelter::LocalState::new(root.path().join("state"));
        let app = Stack::new("web").program(move |mut cx| async move {
            NOTES(&mut cx);
            Ok(())
        });
        let deploy = app.deploy_dev("dev", Cloudflare::local(), &store);
        let deploy = crate::local::ROOT.scope(root.path().to_path_buf(), deploy);
        deploy.await.unwrap();
        let kept = root.path().join("local").join("hyperdrive-connections");
        let connection = std::fs::read_dir(kept).unwrap().next().unwrap().unwrap();
        let connection = std::fs::read_to_string(connection.path()).unwrap();
        assert!(
            connection.ends_with("@db.internal:5432/notes"),
            "{connection}"
        );
    }
}
