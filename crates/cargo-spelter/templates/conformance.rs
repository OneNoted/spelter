use spelter::Result;
use spelter::testing::{
    Canary, ProviderFixture, Revision, SECRET_CANARY, check_approvals, check_provider,
};

use __CRATE__::{Client, Project};

#[derive(Clone)]
struct Projects(Client);

fn expected(revision: Revision) -> (&'static str, &'static str) {
    match revision {
        Revision::Initial => ("site", "Website"),
        Revision::Updated => ("site", "New website"),
        Revision::Replaced => ("docs", "Documentation"),
    }
}

impl ProviderFixture for Projects {
    type Resource = Project;

    fn provider(&self) -> Client {
        self.0.clone()
    }

    fn resource(&self, revision: Revision) -> Project {
        let (slug, title) = expected(revision);
        Project::new("Site", slug).title(title).token(Canary)
    }

    fn consumer(&self, cx: &spelter::Scope, site: &spelter::Handle<Project>) -> Result<()> {
        cx.add(Project::new("Mirror", "mirror").title(&site.title));
        Ok(())
    }

    async fn check(&self, revision: Option<Revision>) -> Result<()> {
        let projects = self.0.projects.lock().unwrap();
        assert_eq!(projects.len(), usize::from(revision.is_some()));
        if let Some(revision) = revision {
            let (slug, title) = expected(revision);
            let project = &projects[slug];
            assert_eq!(project.attrs.title, title);
            assert!(
                project
                    .token
                    .as_ref()
                    .is_some_and(|s| s.expose() == SECRET_CANARY)
            );
        }
        Ok(())
    }

    async fn drift(&self) -> Result<()> {
        self.0
            .projects
            .lock()
            .unwrap()
            .get_mut("docs")
            .unwrap()
            .attrs
            .title = "Edited".into();
        Ok(())
    }

    async fn remove(&self, revision: Revision) -> Result<()> {
        let (slug, _) = expected(revision);
        assert!(self.0.projects.lock().unwrap().remove(slug).is_some());
        Ok(())
    }

    async fn create_foreign(&self) -> Result<()> {
        use __CRATE__::{ProjectAttrs, Record};

        self.0.projects.lock().unwrap().insert(
            "site".into(),
            Record {
                attrs: ProjectAttrs {
                    title: "Existing".into(),
                    owner: "another-stack".into(),
                },
                token: None,
            },
        );
        Ok(())
    }

    async fn check_foreign_and_remove(&self) -> Result<()> {
        let project = self.0.projects.lock().unwrap().remove("site").unwrap();
        assert_eq!(project.attrs.title, "Existing");
        assert_eq!(project.attrs.owner, "another-stack");
        Ok(())
    }
}

#[tokio::test]
async fn projects() -> Result<()> {
    let fixture = Projects(Client::default());
    check_provider(fixture.clone()).await?;
    check_approvals(fixture).await
}
