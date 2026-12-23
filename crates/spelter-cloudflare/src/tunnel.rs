//! Cloudflare Tunnel, how a [private origin is reached](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/)
//! through Cloudflare: `cloudflared` runs beside the origin with the
//! tunnel's token, and the tunnel's [`Ingress`] says where each request goes.
//!
//! ```
//! use spelter::prelude::*;
//! use spelter_cloudflare::tunnel::{Ingress, Rule, Tunnel};
//!
//! async fn stack(cx: Scope) -> Result<Outputs> {
//!     let office = cx.add(Tunnel::new("Office"));
//!     cx.add(Ingress::new(
//!         "OfficeRoutes",
//!         office.id.clone(),
//!         vec![Rule::new("wiki.example.com", "http://localhost:8080")],
//!     ));
//!     Ok(outputs! { token: office.token })
//! }
//! ```
//!
//! The token is read from Cloudflare when the tunnel is made and kept as
//! private state: never in a plan. A published hostname also needs a DNS
//! record in a zone on the same account, [a CNAME to the tunnel](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/routing-to-tunnel/dns/),
//! which Spelter does not declare. In local development the tunnel is a
//! stand-in whose token `cloudflared` cannot run with.

use serde::{Deserialize, Serialize};
use spelter::Secret;

#[spelter::attrs]
pub struct TunnelAttrs {
    /// A UUID.
    pub id: String,
    pub name: String,
    /// `cloudflare`, since a tunnel that reads its routes from a file beside
    /// `cloudflared` is not adopted.
    pub config_src: String,
    /// `None` in local development.
    pub account_id: Option<String>,
    /// What `cloudflared` runs with.
    pub token: Secret<String>,
}

/// A tunnel whose routes Cloudflare keeps.
#[spelter::resource("Cloudflare.Tunnel", attrs = TunnelAttrs, provider = crate::Cloudflare)]
pub struct Tunnel {
    /// Generated from the stack, stage and ID if omitted. Unique on the
    /// account.
    pub name: Option<String>,
}

#[cfg(not(spelter_function))]
impl crate::remote::plain::Plain for Tunnel {
    const KIND: &'static str = "tunnels";
    const PATH: &'static str = "cfd_tunnel";
    const ID: &'static str = "id";
    const LONGEST: usize = 64;
    const UPDATE: crate::remote::plain::Update = crate::remote::plain::Update::Patch;
    const GONE_WHEN: Option<&'static str> = Some("deleted_at");
    const LISTED: &'static [(&'static str, &'static str)] = &[("is_deleted", "false")];
    const USED_BY: &'static [crate::remote::plain::User] = &[crate::private::REACHED_THROUGH];

    fn refusal(code: u64, _: &str) -> Option<String> {
        (code == 1022).then(|| {
            "its connector still runs. Stop `cloudflared` wherever it runs with this tunnel, then try again".to_owned()
        })
    }
    const SECRET_FROM: Option<(&'static str, &'static str)> = Some(("token", "token"));
    const FIXED: &'static [&'static str] = &["config_src"];

    fn absent() -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::from_iter([("config_src".to_owned(), "cloudflare".into())])
    }

    fn local(record: &mut serde_json::Value) {
        record["token"] = "local-tunnel-stand-in".into();
    }
}

/// Where requests for a hostname go. Where those for no other go is
/// [`Ingress::otherwise`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub hostname: String,
    /// Such as `http://localhost:8080` or `http_status:404`.
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Rule {
    pub fn new(hostname: impl Into<String>, service: impl Into<String>) -> Self {
        Rule {
            hostname: hostname.into(),
            service: service.into(),
            path: None,
        }
    }

    /// Only requests whose path matches this regular expression.
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }
}

#[spelter::attrs]
pub struct IngressAttrs {
    pub tunnel_id: String,
    #[doc(hidden)]
    pub name: String,
    /// The rules as Cloudflare keeps them, the last without a hostname.
    pub ingress: Vec<serde_json::Value>,
    /// `None` in local development.
    pub account_id: Option<String>,
}

/// A tunnel's routes, which replace any it had.
#[spelter::resource("Cloudflare.Tunnel.Ingress", attrs = IngressAttrs, provider = crate::Cloudflare)]
pub struct Ingress {
    /// The [`Tunnel`]'s ID.
    #[prop(required, immutable)]
    pub tunnel_id: String,
    /// In order: the first that matches a request takes it.
    #[prop(required)]
    pub rules: Vec<Rule>,
    /// Where a request no rule matches goes, `http_status:404` if omitted.
    pub otherwise: Option<String>,
}

#[cfg(not(spelter_function))]
impl crate::remote::plain::Plain for Ingress {
    const KIND: &'static str = "tunnel-ingress";
    const PATH: &'static str = "cfd_tunnel/{tunnel_id}/configurations";
    const ID: &'static str = "tunnel_id";
    const LONGEST: usize = 64;
    const UPDATE: crate::remote::plain::Update = crate::remote::plain::Update::Put;
    const DOCUMENT: Option<(&'static str, &'static str)> =
        Some(("config", r#"{"ingress":[{"service":"http_status:404"}]}"#));

    fn shaped(body: &mut serde_json::Map<String, serde_json::Value>) {
        let Some(serde_json::Value::Array(mut rules)) = body.remove("rules") else {
            return;
        };
        let otherwise = body.remove("otherwise");
        let otherwise = otherwise
            .filter(|o| !o.is_null())
            .unwrap_or("http_status:404".into());
        rules.push(serde_json::json!({ "service": otherwise }));
        body.insert("ingress".to_owned(), rules.into());
    }
}

#[cfg(all(test, not(spelter_function)))]
mod tests {
    use serde_json::{Value, json};
    use spelter::{Action, App, MemoryState, Options, Stack};

    use super::{Ingress, Rule, Tunnel};
    use crate::Cloudflare;
    use crate::remote::simulator::{self, ACCOUNT, Account};

    type Shared = std::sync::Arc<std::sync::Mutex<Account>>;

    fn tunnels(account: &Shared) -> Vec<Value> {
        let account = account.lock().unwrap();
        account.plain.get("cfd_tunnel").cloned().unwrap_or_default()
    }

    fn config(account: &Shared, tunnel: &Value) -> Value {
        let account = account.lock().unwrap();
        let path = format!(
            "cfd_tunnel/{}/configurations",
            tunnel["id"].as_str().unwrap()
        );
        account.plain[&path][0]["config"].clone()
    }

    type Routes = fn(&spelter::Output<String>) -> Ingress;

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        tunnel: Tunnel,
        rules: Option<Routes>,
    ) -> App {
        Stack::new("web")
            .state_key(spelter::Secret::new([7; 32]))
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| {
                let (tunnel, rules) = (tunnel.clone(), rules);
                async move {
                    let office = cx.add(tunnel);
                    if let Some(rules) = rules {
                        cx.add(rules(&office.id));
                    }
                    Ok(spelter::outputs! { token: office.token })
                }
            })
    }

    fn wiki(tunnel: &spelter::Output<String>) -> Ingress {
        let rules = vec![Rule::new("wiki.example.com", "http://localhost:8080")];
        Ingress::new("OfficeRoutes", tunnel.clone(), rules)
    }

    #[tokio::test]
    async fn a_tunnels_token_is_a_secret_output_and_its_name_changes_in_place() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let office = || Tunnel::new("Office");
        let deployed = app(&server, &state, office(), None)
            .deploy(&options)
            .await
            .unwrap();
        let made = tunnels(&account);
        let id = made[0]["id"].as_str().unwrap().to_owned();
        assert_eq!(
            (made.len(), &made[0]["config_src"]),
            (1, &json!("cloudflare"))
        );
        let token: spelter::Secret<String> = deployed.output("token").unwrap();
        assert_eq!(token.expose(), &format!("tunnel-token-{id}"));
        let plan = app(&server, &state, office(), None)
            .plan(&options)
            .await
            .unwrap();
        assert_eq!(plan.change("Office").unwrap().action, Action::Noop);
        assert!(!plan.render(false).contains("tunnel-token"));
        let exported = app(&server, &state, office(), None)
            .export_state(&options)
            .await
            .unwrap();
        assert!(
            !serde_json::to_string(&exported)
                .unwrap()
                .contains("tunnel-token")
        );

        let writes = account.lock().unwrap().writes.len();
        let renamed = || Tunnel::new("Office").name("office");
        let plan = app(&server, &state, renamed(), None)
            .plan(&options)
            .await
            .unwrap();
        assert_eq!(plan.change("Office").unwrap().action, Action::Update);
        app(&server, &state, renamed(), None)
            .deploy(&options)
            .await
            .unwrap();
        let now = tunnels(&account);
        assert_eq!(
            (now.len(), &now[0]["id"], &now[0]["name"]),
            (1, &json!(id), &json!("office"))
        );
        assert_eq!(
            account.lock().unwrap().writes[writes..],
            [format!("PATCH cfd_tunnel/{id}")]
        );
    }

    #[tokio::test]
    async fn a_deleted_tunnel_is_gone_though_cloudflare_still_reads_it() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        app(&server, &state, Tunnel::new("Office"), None)
            .destroy(&options)
            .await
            .unwrap();
        app(&server, &state, Tunnel::new("Office"), None)
            .deploy(&options)
            .await
            .unwrap();
        app(&server, &state, Tunnel::new("Office"), None)
            .destroy(&options)
            .await
            .unwrap();
        let made = tunnels(&account);
        assert!(
            made.len() == 1 && !made[0]["deleted_at"].is_null(),
            "{made:?}"
        );

        app(&server, &state, Tunnel::new("Office"), None)
            .deploy(&options)
            .await
            .unwrap();
        let refused = || async {
            let plan = app(&server, &state, Tunnel::new("Office"), None)
                .plan(&options)
                .await;
            plan.unwrap_err().to_string()
        };
        let one = |account: &Shared| {
            account
                .lock()
                .unwrap()
                .plain
                .get_mut("cfd_tunnel")
                .map(|t| t.pop().unwrap())
                .unwrap()
        };
        let mut removed = one(&account);
        let as_if_gone = refused().await;
        removed["deleted_at"] = json!("2026-12-22T00:00:00Z");
        account
            .lock()
            .unwrap()
            .plain
            .get_mut("cfd_tunnel")
            .unwrap()
            .push(removed);
        assert_eq!(refused().await, as_if_gone);
        assert!(as_if_gone.contains("disappeared"), "{as_if_gone}");
    }

    #[tokio::test]
    async fn a_tunnel_named_by_hand_is_refused_until_adopted() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let gone = json!({"id": "c0ffee00-0000-4000-8000-0000000000aa", "name": "office", "deleted_at": "2026-12-01T00:00:00Z"});
        let theirs = json!({"id": "c0ffee00-0000-4000-8000-0000000000bb", "name": "office", "deleted_at": null, "config_src": "cloudflare"});
        account
            .lock()
            .unwrap()
            .plain
            .insert("cfd_tunnel".to_owned(), vec![gone, theirs]);
        let named = || Tunnel::new("Office").name("office");
        let refused = app(&server, &state, named(), None)
            .plan(&Options::stage("prod"))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("--adopt"), "{refused}");
        let adopting = Options {
            adopt: true,
            ..Options::stage("prod")
        };
        app(&server, &state, named(), None)
            .deploy(&adopting)
            .await
            .unwrap();
        assert_eq!(tunnels(&account).len(), 2);
        let writes = account.lock().unwrap().writes.len();
        let forced = Options {
            force: true,
            ..Options::stage("prod")
        };
        app(&server, &state, named(), None)
            .deploy(&forced)
            .await
            .unwrap();
        assert_eq!(account.lock().unwrap().writes.len(), writes);
    }

    #[tokio::test]
    async fn a_tunnel_whose_routes_live_on_its_own_machine_is_not_adopted() {
        let (server, account) = simulator::account().await;
        let theirs = json!({"id": "c0ffee00-0000-4000-8000-0000000000cc", "name": "office", "deleted_at": null, "config_src": "local"});
        account
            .lock()
            .unwrap()
            .plain
            .insert("cfd_tunnel".to_owned(), vec![theirs.clone()]);
        let adopting = Options {
            adopt: true,
            ..Options::stage("prod")
        };
        let refused = app(
            &server,
            &MemoryState::new(),
            Tunnel::new("Office").name("office"),
            None,
        )
        .deploy(&adopting)
        .await
        .unwrap_err()
        .to_string();
        assert!(
            refused.contains(r#"has config_src "local" on Cloudflare"#),
            "{refused}"
        );
        assert_eq!(tunnels(&account), [theirs]);
        assert!(account.lock().unwrap().writes.is_empty());
    }

    #[tokio::test]
    async fn an_ingress_ends_with_its_catch_all_is_put_whole_and_cleared_when_removed() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let office = || Tunnel::new("Office");
        app(&server, &state, office(), Some(wiki))
            .deploy(&options)
            .await
            .unwrap();
        let tunnel = tunnels(&account)[0].clone();
        let catch_all = json!({"service": "http_status:404"});
        let rule = json!({"hostname": "wiki.example.com", "service": "http://localhost:8080"});
        assert_eq!(
            config(&account, &tunnel),
            json!({"ingress": [rule, catch_all]})
        );
        let plan = app(&server, &state, office(), Some(wiki))
            .plan(&options)
            .await
            .unwrap();
        assert_eq!(
            plan.change("OfficeRoutes").unwrap().action,
            Action::Noop,
            "{}",
            plan.render(false)
        );

        let moved: Routes = |tunnel| {
            let rule = Rule::new("wiki.example.com", "http://localhost:9090").path("^/docs");
            Ingress::new("OfficeRoutes", tunnel.clone(), vec![rule]).otherwise("http_status:503")
        };
        app(&server, &state, office(), Some(moved))
            .deploy(&options)
            .await
            .unwrap();
        let now = config(&account, &tunnel);
        assert_eq!(now["ingress"][0]["service"], "http://localhost:9090");
        assert_eq!(now["ingress"][0]["path"], "^/docs");
        assert_eq!(now["ingress"][1]["service"], "http_status:503");

        app(&server, &state, office(), None)
            .deploy(&options)
            .await
            .unwrap();
        assert_eq!(config(&account, &tunnel), json!({"ingress": [catch_all]}));
        let plan = app(&server, &state, office(), None)
            .plan(&options)
            .await
            .unwrap();
        assert!(plan.change("OfficeRoutes").is_none());

        app(&server, &state, office(), Some(wiki))
            .deploy(&options)
            .await
            .unwrap();
        let writes = account.lock().unwrap().writes.len();
        app(&server, &state, office(), Some(wiki))
            .destroy(&options)
            .await
            .unwrap();
        let id = tunnel["id"].as_str().unwrap();
        assert_eq!(
            account.lock().unwrap().writes[writes..],
            [
                format!("PUT cfd_tunnel/{id}/configurations"),
                format!("DELETE cfd_tunnel/{id}")
            ]
        );
    }

    #[tokio::test]
    async fn the_only_rule_without_a_hostname_is_the_last_one_otherwise_names() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let routes: Routes = |tunnel| {
            let rules = vec![
                Rule::new("wiki.example.com", "http://localhost:8080"),
                Rule::new("docs.example.com", "http://localhost:8081").path("^/v2"),
            ];
            Ingress::new("OfficeRoutes", tunnel.clone(), rules).otherwise("http_status:503")
        };
        app(&server, &state, Tunnel::new("Office"), Some(routes))
            .deploy(&Options::stage("prod"))
            .await
            .unwrap();
        let ingress = config(&account, &tunnels(&account)[0])["ingress"].clone();
        let unnamed: Vec<usize> = (ingress.as_array().unwrap().iter().enumerate())
            .filter(|(_, rule)| rule.get("hostname").is_none())
            .map(|(at, _)| at)
            .collect();
        assert_eq!(unnamed, [2], "{ingress}");
        assert_eq!(ingress[2], json!({"service": "http_status:503"}));
    }

    #[tokio::test]
    async fn an_ingress_with_no_rules_is_written_kept_and_removed() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let none: Routes = |tunnel| Ingress::new("OfficeRoutes", tunnel.clone(), vec![]);
        let office = || Tunnel::new("Office");
        app(&server, &state, office(), Some(wiki))
            .deploy(&options)
            .await
            .unwrap();
        let tunnel = tunnels(&account)[0].clone();
        app(&server, &state, office(), Some(none))
            .deploy(&options)
            .await
            .unwrap();
        let catch_all = json!({"ingress": [{"service": "http_status:404"}]});
        assert_eq!(config(&account, &tunnel), catch_all);
        let plan = app(&server, &state, office(), Some(none))
            .plan(&options)
            .await
            .unwrap();
        assert_eq!(plan.change("OfficeRoutes").unwrap().action, Action::Noop);
        let drift = app(&server, &state, office(), Some(none))
            .drift(&options)
            .await
            .unwrap();
        assert_eq!(
            drift.resources.get("OfficeRoutes"),
            Some(&spelter::Drift::Unchanged)
        );

        app(&server, &state, office(), None)
            .deploy(&options)
            .await
            .unwrap();
        assert_eq!(config(&account, &tunnel), catch_all);
        let plan = app(&server, &state, office(), None)
            .plan(&options)
            .await
            .unwrap();
        assert!(plan.change("OfficeRoutes").is_none());
        app(&server, &state, office(), Some(none))
            .deploy(&options)
            .await
            .unwrap();
        assert_eq!(config(&account, &tunnel), catch_all);
    }

    #[tokio::test]
    async fn routes_made_by_hand_are_taken_only_with_adopt_and_cleared_ones_freely() {
        let (server, account) = simulator::account().await;
        let id = "c0ffee00-0000-4000-8000-0000000000bb";
        let theirs =
            json!({"id": id, "name": "office", "deleted_at": null, "config_src": "cloudflare"});
        let routes = |ingress: Value| json!({"version": 3, "config": {"ingress": ingress}});
        let hand = json!([{"hostname": "prod.example.com", "service": "http://prod:8080"}, {"service": "http_status:404"}]);
        {
            let mut account = account.lock().unwrap();
            account.plain.insert("cfd_tunnel".to_owned(), vec![theirs]);
            let path = format!("cfd_tunnel/{id}/configurations");
            account.plain.insert(path, vec![routes(hand.clone())]);
        }
        let state = MemoryState::new();
        let office = || Tunnel::new("Office").name("office");
        let adopting = Options {
            adopt: true,
            ..Options::stage("prod")
        };
        app(&server, &state, office(), None)
            .deploy(&adopting)
            .await
            .unwrap();
        let options = Options::stage("prod");
        let refused = app(&server, &state, office(), Some(wiki))
            .plan(&options)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("--adopt"), "{refused}");
        let tunnel = tunnels(&account)[0].clone();
        assert_eq!(config(&account, &tunnel)["ingress"], hand);
        app(&server, &state, office(), Some(wiki))
            .deploy(&adopting)
            .await
            .unwrap();
        assert_eq!(
            config(&account, &tunnel)["ingress"][0]["hostname"],
            "wiki.example.com"
        );

        app(&server, &state, office(), None)
            .deploy(&options)
            .await
            .unwrap();
        assert_eq!(
            config(&account, &tunnel)["ingress"],
            json!([{"service": "http_status:404"}])
        );
        app(&server, &state, office(), Some(wiki))
            .deploy(&options)
            .await
            .unwrap();
        assert_eq!(
            config(&account, &tunnel)["ingress"][0]["hostname"],
            "wiki.example.com"
        );
    }

    fn rule(path: Option<&str>) -> Rule {
        let rule = Rule::new("wiki.example.com", "http://localhost:8080");
        match path {
            Some(path) => rule.path(path),
            None => rule,
        }
    }

    #[tokio::test]
    async fn every_change_to_a_rule_is_written_and_a_field_set_by_hand_is_drift() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let office = || Tunnel::new("Office");
        let spaced: Routes =
            |t| Ingress::new("OfficeRoutes", t.clone(), vec![rule(Some("^/docs "))]);
        let trimmed: Routes =
            |t| Ingress::new("OfficeRoutes", t.clone(), vec![rule(Some("^/docs"))]);
        let empty: Routes = |t| Ingress::new("OfficeRoutes", t.clone(), vec![rule(Some(""))]);
        let bare: Routes = |t| Ingress::new("OfficeRoutes", t.clone(), vec![rule(None)]);
        app(&server, &state, office(), Some(spaced))
            .deploy(&options)
            .await
            .unwrap();
        let tunnel = tunnels(&account)[0].clone();
        let put = format!(
            "PUT cfd_tunnel/{}/configurations",
            tunnel["id"].as_str().unwrap()
        );
        for (routes, path) in [
            (trimmed, json!("^/docs")),
            (empty, json!("")),
            (bare, Value::Null),
        ] {
            let plan = app(&server, &state, office(), Some(routes))
                .plan(&options)
                .await
                .unwrap();
            assert_eq!(plan.change("OfficeRoutes").unwrap().action, Action::Update);
            let writes = account.lock().unwrap().writes.len();
            app(&server, &state, office(), Some(routes))
                .deploy(&options)
                .await
                .unwrap();
            assert_eq!(
                &account.lock().unwrap().writes[writes..],
                std::slice::from_ref(&put)
            );
            assert_eq!(
                config(&account, &tunnel)["ingress"][0]
                    .get("path")
                    .cloned()
                    .unwrap_or_default(),
                path
            );
        }

        {
            let mut account = account.lock().unwrap();
            let path = format!(
                "cfd_tunnel/{}/configurations",
                tunnel["id"].as_str().unwrap()
            );
            account.plain.get_mut(&path).unwrap()[0]["config"]["ingress"][0]["originRequest"] =
                json!({"noTLSVerify": true});
        }
        let drift = app(&server, &state, office(), Some(bare))
            .drift(&options)
            .await
            .unwrap();
        assert_eq!(
            drift.resources.get("OfficeRoutes"),
            Some(&spelter::Drift::Changed)
        );
        let forced = Options {
            force: true,
            ..options.clone()
        };
        app(&server, &state, office(), Some(bare))
            .deploy(&forced)
            .await
            .unwrap();
        assert!(
            config(&account, &tunnel)["ingress"][0]
                .get("originRequest")
                .is_none()
        );
        let drift = app(&server, &state, office(), Some(bare))
            .drift(&options)
            .await
            .unwrap();
        assert_eq!(
            drift.resources.get("OfficeRoutes"),
            Some(&spelter::Drift::Unchanged)
        );
    }

    #[tokio::test]
    async fn tunnels_are_listed_without_the_deleted_and_made_with_none_deleted() {
        let (server, account) = simulator::account().await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        app(&server, &state, Tunnel::new("Office"), None)
            .deploy(&options)
            .await
            .unwrap();
        assert_eq!(tunnels(&account)[0].get("deleted_at"), Some(&Value::Null));
        let requests = server.received_requests().await.unwrap();
        let listed: Vec<String> = (requests.iter())
            .filter(|r| r.method == "GET" && r.url.path().ends_with("/cfd_tunnel"))
            .map(|r| r.url.query().unwrap_or_default().to_owned())
            .collect();
        assert!(!listed.is_empty());
        assert!(
            listed.iter().all(|q| q.contains("is_deleted=false")),
            "{listed:?}"
        );
    }

    #[tokio::test]
    async fn in_local_development_a_tunnel_is_a_stand_in() {
        let dir = tempfile::tempdir().unwrap();
        let store = spelter::LocalState::new(dir.path().join("state"));
        let app = Stack::new("web").program(|cx| async move {
            let office = cx.add(Tunnel::new("Office"));
            cx.add(Ingress::new(
                "OfficeRoutes",
                office.id.clone(),
                vec![Rule::new("wiki.example.com", "http://localhost:8080")],
            ));
            Ok(spelter::outputs! { token: office.token })
        });
        let deploy = app.deploy_dev("dev", Cloudflare::local(), &store);
        let deployed = crate::local::ROOT
            .scope(dir.path().to_path_buf(), deploy)
            .await
            .unwrap();
        let token: spelter::Secret<String> = deployed.output("token").unwrap();
        assert_eq!(token.expose(), "local-tunnel-stand-in");
    }
}
