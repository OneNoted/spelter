//! A project on a disposable in-memory service. Replace the client and the
//! lifecycle operations together, keeping the conformance test independent.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use spelter::prelude::*;
use spelter::{Apply, Delete, Found, Identity, Observe, Provider};

#[derive(Clone, Default)]
pub struct Client {
    pub projects: Arc<Mutex<BTreeMap<String, Record>>>,
}

/// Private service data. Only the public attributes belong in state.
#[derive(Clone)]
pub struct Record {
    pub attrs: ProjectAttrs,
    pub token: Option<Secret>,
}

#[spelter::resource("__SERVICE__.Project", attrs = ProjectAttrs, provider = Client)]
pub struct Project {
    #[prop(required, immutable)]
    pub slug: String,
    pub title: String,
    pub token: Option<Secret>,
}

#[spelter::attrs]
pub struct ProjectAttrs {
    pub title: String,
    pub owner: String,
}

spelter::manages!(Client: Project);

impl Provider<Project> for Client {
    fn describe(&self, _: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description::bindings_only()
    }

    fn physical_key(&self, _: Identity<'_>, props: &ProjectProps) -> Result<String> {
        Ok(props.slug.clone())
    }

    async fn plan(
        &self,
        req: spelter::Planning<'_, Project>,
    ) -> Result<spelter::Forecast<Project>> {
        let forecast = req.forecast();
        Ok(match req.props {
            Some(props) => forecast.know(|p| &p.title, &props.title),
            None => forecast,
        })
    }

    async fn observe(&self, req: Observe<'_, Project>) -> Result<Option<Found<ProjectAttrs>>> {
        let projects = self.projects.lock().unwrap();
        Ok(projects.get(&req.props.slug).cloned().map(|project| {
            if project.attrs.owner == req.identity.instance {
                Found::Owned(project.attrs)
            } else {
                Found::Unowned(project.attrs)
            }
        }))
    }

    async fn apply(&self, req: Apply<'_, Project>) -> Result<ProjectAttrs> {
        let mut projects = self.projects.lock().unwrap();
        if req.prior.is_some() && !projects.contains_key(&req.props.slug) {
            bail!("project disappeared during update. Plan again");
        }
        if let Some(existing) = projects.get(&req.props.slug)
            && existing.attrs.owner != req.identity.instance
            && (!req.adopting
                || req
                    .attrs
                    .is_none_or(|observed| observed.owner != existing.attrs.owner))
        {
            bail!("project ownership changed");
        }
        let project = ProjectAttrs {
            owner: req.identity.instance.into(),
            title: req.props.title.clone(),
        };
        projects.insert(
            req.props.slug.clone(),
            Record {
                attrs: project.clone(),
                token: req.secrets.token.clone(),
            },
        );
        Ok(project)
    }

    async fn delete(&self, req: Delete<'_, Project>) -> Result<()> {
        let mut projects = self.projects.lock().unwrap();
        if let Some(existing) = projects.get(&req.props.slug)
            && existing.attrs.owner != req.identity.instance
        {
            bail!("refusing to delete a foreign project");
        }
        projects.remove(&req.props.slug);
        Ok(())
    }
}
