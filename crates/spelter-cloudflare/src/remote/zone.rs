use reqwest::Method;
use serde::{Deserialize, Serialize};
use spelter::{Error, Handle, Output, Result};

use super::{Cloudflare, CustomDomain, WorkerScript, validate_id};

/// An existing DNS zone. Account and zone are resolved together at plan time;
/// printing the document needs no login.
#[derive(Clone)]
pub struct Zone {
    pub name: String,
    pub account_id: Output<String>,
    pub id: Output<String>,
}

impl Zone {
    /// Serve this Worker at the zone's apex.
    pub fn apex(&self, id: &str, worker: &Handle<WorkerScript>) -> CustomDomain {
        CustomDomain::new(id, &worker.service, &self.id, &self.name)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Location {
    pub(super) account: String,
    zone: String,
}

#[derive(Deserialize)]
struct Account {
    id: String,
}

#[derive(Deserialize)]
struct Record {
    account: Account,
    id: String,
    name: String,
    status: String,
}

impl Cloudflare {
    /// One active zone, in the account the program or `CLOUDFLARE_ACCOUNT_ID`
    /// names, if one does, and optionally pinned by `CLOUDFLARE_ZONE_ID`. With
    /// both, zones are not listed.
    pub fn zone(&self, name: &str) -> Zone {
        let cloud = self.clone();
        let hostname = name.to_owned();
        let location = Output::compute(move || {
            let cloud = cloud.clone();
            let name = hostname.clone();
            async move { cloud.locate(&name).await }
        });
        Zone {
            name: name.to_owned(),
            account_id: location.map(|loc| loc.account),
            id: location.map(|loc| loc.zone),
        }
    }

    pub(super) async fn locate(&self, name: &str) -> Result<Location> {
        let zone = std::env::var("CLOUDFLARE_ZONE_ID").ok();
        self.resolve_zone(name, self.chosen(), zone).await
    }

    pub(super) async fn resolve_zone(
        &self,
        name: &str,
        account: Option<String>,
        zone: Option<String>,
    ) -> Result<Location> {
        for id in account.iter().chain(&zone) {
            validate_id(id)?;
        }
        if let (Some(account), Some(zone)) = (&account, &zone) {
            return Ok(Location {
                account: account.clone(),
                zone: zone.clone(),
            });
        }
        let api = self.api().await?;
        let request = api
            .request(Method::GET, "/zones")
            .query(&[("name", name), ("status", "active")]);
        let records: Vec<Record> = api.send(request).await?;
        let mut matches = records.into_iter().filter(|r| {
            r.name == name
                && r.status == "active"
                && account.as_ref().is_none_or(|a| a == &r.account.id)
                && zone.as_ref().is_none_or(|z| z == &r.id)
        });
        let (Some(record), None) = (matches.next(), matches.next()) else {
            return Err(Error::invalid(format!(
                "expected one active zone for {name}. Set CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_ZONE_ID to select it"
            )));
        };
        validate_id(&record.account.id)?;
        validate_id(&record.id)?;
        Ok(Location {
            account: record.account.id,
            zone: record.id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path, query_param},
    };

    const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ZONE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const OTHER: &str = "cccccccccccccccccccccccccccccccc";

    #[tokio::test]
    async fn lookup_refuses_ambiguous_zones_and_respects_pins() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/zones"))
            .and(query_param("name", "example.org"))
            .and(query_param("status", "active"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success": true, "result": [
                    {"account":{"id":ACCOUNT},"id":OTHER,"name":"other.example.org","status":"active"},
                    {"account":{"id":ACCOUNT},"id":OTHER,"name":"example.org","status":"pending"},
                    {"account":{"id":ACCOUNT},"id":ZONE,"name":"example.org","status":"active"},
                    {"account":{"id":OTHER},"id":OTHER,"name":"example.org","status":"active"}
                ]
            })))
            .expect(4)
            .mount(&server)
            .await;
        let cloud = Cloudflare::mock(server.uri());
        let named = cloud
            .clone()
            .account(OTHER)
            .locate("example.org")
            .await
            .unwrap();
        assert_eq!(
            (named.account.as_str(), named.zone.as_str()),
            (OTHER, OTHER)
        );
        assert!(cloud.resolve_zone("example.org", None, None).await.is_err());
        let found = cloud
            .resolve_zone("example.org", Some(ACCOUNT.into()), None)
            .await
            .unwrap();
        assert_eq!(found.zone, ZONE);
        let found = cloud
            .resolve_zone("example.org", None, Some(ZONE.into()))
            .await
            .unwrap();
        assert_eq!(found.account, ACCOUNT);

        let found = cloud
            .resolve_zone("example.org", Some(ACCOUNT.into()), Some(ZONE.into()))
            .await
            .unwrap();
        assert_eq!(
            (found.account.as_str(), found.zone.as_str()),
            (ACCOUNT, ZONE)
        );
        assert!(
            cloud
                .resolve_zone("example.org", Some("invalid".into()), Some(ZONE.into()))
                .await
                .is_err()
        );
    }
}
