use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{
    Apply, AsRecorded, Delete, Error, Evidence, Forecast, Found, Identity, Marks, Observe,
    Planning, Provider, Result,
};

use super::{Cloudflare, Service, api::Api, validate_id};

/// A single Worker custom domain. Cloudflare manages its [DNS and certificate](https://developers.cloudflare.com/workers/configuration/routing/custom-domains/#background).
/// No zone-wide route replacement or DNS override is performed.
#[spelter::resource("Cloudflare.CustomDomain", attrs=DomainAttrs, provider=Cloudflare)]
pub struct CustomDomain {
    #[prop(required, immutable)]
    pub service: Service,
    #[prop(required, immutable)]
    pub zone_id: String,
    #[prop(required, immutable)]
    pub hostname: String,
}

#[spelter::attrs]
pub struct DomainAttrs {
    pub id: String,
    pub url: String,
    pub enabled: bool,
    pub previews_enabled: bool,
}

#[derive(Deserialize)]
struct Record {
    id: String,
    hostname: String,
    service: String,
    zone_id: String,
    environment: String,
    enabled: bool,
    #[serde(default)]
    previews_enabled: bool,
}

impl CustomDomainProps {
    fn path(&self) -> String {
        format!("/accounts/{}/workers/domains", self.service.account_id)
    }

    fn validate(&self) -> Result<()> {
        self.service.validate()?;
        validate_id(&self.zone_id)?;
        if self.hostname.len() > 253
            || !self.hostname.contains('.')
            || self.hostname.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            })
        {
            return Err(Error::invalid("expected an exact lowercase DNS hostname"));
        }
        Ok(())
    }

    fn url(&self) -> String {
        format!("https://{}", self.hostname)
    }

    async fn observe(
        &self,
        api: &Api,
        saved: Option<&DomainAttrs>,
    ) -> Result<Option<(DomainAttrs, Evidence)>> {
        self.validate()?;
        let records: Vec<Record> = api
            .get(&format!("{}?hostname={}", self.path(), self.hostname))
            .await?;
        let mut records = records
            .into_iter()
            .filter(|record| record.hostname == self.hostname);
        let Some(record) = records.next() else {
            return Ok(None);
        };
        if records.next().is_some() {
            return Err(Error::conflict("multiple Workers match this hostname"));
        }
        // The reference specifies no fixed length for the domain ID.
        // https://developers.cloudflare.com/api/workers/domains/methods/get/
        if record.id.is_empty() || !record.id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::invalid("invalid Worker domain ID"));
        }
        let routed = record.service == self.service.name
            && record.environment == "production"
            && record.zone_id == self.zone_id;
        let parent = if routed {
            Some(self.service.parent(api).await?)
        } else {
            None
        };
        let evidence = Evidence {
            writes: Marks {
                parent: true,
                ..Marks::NONE
            },
            recorded: match saved {
                None => AsRecorded::Unknown,
                Some(saved) if saved.id == record.id => AsRecorded::Same,
                Some(_) => AsRecorded::Different,
            },
            parent,
            never_taken: Some(format!(
                "the current binding for {} (choose another hostname or detach the binding first)",
                self.hostname
            )),
            ..Evidence::default()
        };
        let attrs = DomainAttrs {
            id: record.id,
            url: self.url(),
            enabled: record.enabled,
            previews_enabled: record.previews_enabled,
        };
        Ok(Some((attrs, evidence)))
    }

    fn declares(&self, found: &Evidence) -> Option<bool> {
        let parent = found.parent.as_ref()?;
        Some(super::carries(&self.service.owner, &parent.mark))
    }

    fn conflict(&self) -> Error {
        Error::conflict(format!(
            "refusing to change an existing binding for {}",
            self.hostname
        ))
    }
}

impl Provider<CustomDomain> for Cloudflare {
    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description {
            access: Some(serde_json::json!({
                "publicHostname":r.props["hostname"],"zone":r.props["zone_id"],"service":r.props["service"],
            })),
            ..Default::default()
        }
    }
    fn physical_key(&self, _: Identity<'_>, props: &CustomDomainProps) -> Result<String> {
        props.validate()?;
        Ok(props.hostname.clone())
    }

    async fn plan(&self, req: Planning<'_, CustomDomain>) -> Result<Forecast<CustomDomain>> {
        let mut forecast = req.forecast();
        if let Some(p) = req.props {
            p.validate()?;
            forecast = forecast
                .know(|d| &d.url, &p.url())
                .know(|d| &d.enabled, &true)
                .know(|d| &d.previews_enabled, &false);
        }
        Ok(forecast)
    }

    async fn observe(&self, req: Observe<'_, CustomDomain>) -> Result<Option<Found<DomainAttrs>>> {
        let found = req.props.observe(self.api().await?, req.attrs).await?;
        Ok(found.map(|(attrs, evidence)| Found::new(attrs, evidence)))
    }

    async fn apply(&self, req: Apply<'_, CustomDomain>) -> Result<DomainAttrs> {
        self.require_general_deploy()?;
        let api = self.api().await?;
        let p = req.props;
        match p.observe(api, req.attrs).await? {
            Some((_, found)) if !req.may_write_under(&found, p.declares(&found)) => {
                return Err(p.conflict());
            }
            Some((attrs, _)) if attrs.enabled && !attrs.previews_enabled => return Ok(attrs),
            _ => {}
        }
        if !p.service.owned(api).await? {
            return Err(p.service.conflict());
        }
        let _: Value = api
            .send(api.request(Method::PUT, &p.path()).json(&json!({
                "hostname":p.hostname,
                "service":p.service.name,
                "zone_id":p.zone_id,
                "environment":"production",
                "enabled":true,
                "previews_enabled":false,
            })))
            .await?;
        match p.observe(api, req.attrs).await? {
            Some((_, written)) if !req.may_write_under(&written, p.declares(&written)) => {
                Err(p.conflict())
            }
            Some((attrs, _)) if attrs.enabled && !attrs.previews_enabled => Ok(attrs),
            _ => Err(Error::not_ready(
                "waiting for Cloudflare to confirm the custom domain",
            )),
        }
    }

    async fn delete(&self, req: Delete<'_, CustomDomain>) -> Result<()> {
        self.require_general_deploy()?;
        let api = self.api().await?;
        let p = req.props;
        let attrs = match p.observe(api, req.attrs).await? {
            None => return Ok(()),
            Some((attrs, found)) if req.may_write_under(&found, p.declares(&found)) => attrs,
            Some(_) => return Err(p.conflict()),
        };
        let _: Value = api
            .send(api.request(Method::DELETE, &format!("{}/{}", p.path(), attrs.id)))
            .await?;
        Ok(())
    }
}
