//! Portable data, never a build command. The receiving job selects the
//! destination, state and credentials independently of the artifact.
use std::{fs, path::Path};

use serde::{Deserialize, Serialize};
use spelter::{
    Action, Amendment, Approver, Artifact, Deployment, Error, Options, Plan, Result, Silent,
};
use spelter_core::BoxFuture;
use spelter_worker::Binding;

use super::{Cloudflare, Package, Site, Source};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    stage: String,
    site: Site,
    modules: String,
    assets: Option<String>,
}

/// A closed release produced by `cargo spelter build --stage prod --out DIR`.
/// The upload accepts only in-place code, assets, limits and public text.
/// Resource bindings and domain changes must be reviewed separately.
pub struct Release {
    site: Site,
    package: Package,
}

fn copy(artifact: &Artifact, dir: &Path) -> Result<()> {
    fs::create_dir(dir)?;
    for (name, bytes) in artifact.read_dir()? {
        let dest = dir.join(name);
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::write(dest, bytes)?;
    }
    if Artifact::from_path(dir)?.digest != artifact.digest {
        return Err(Error::invalid("release copy did not preserve the artifact"));
    }
    Ok(())
}

impl Release {
    pub(super) fn save(dir: &Path, stage: &str, site: &Site, package: &Package) -> Result<()> {
        if dir.try_exists()? {
            return Err(Error::conflict(
                "release destination already exists. Use a new directory",
            ));
        }
        let parent = dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let temp = tempfile::tempdir_in(parent)?;
        copy(&package.modules, &temp.path().join("modules"))?;
        if let Some(assets) = &package.assets {
            copy(assets, &temp.path().join("assets"))?;
        }
        let manifest = Manifest {
            format: 1,
            stage: stage.to_owned(),
            site: site.clone(),
            modules: package.modules.digest.clone(),
            assets: package.assets.as_ref().map(|a| a.digest.clone()),
        };
        fs::write(
            temp.path().join("release.json"),
            serde_json::to_vec_pretty(&manifest)?,
        )?;
        fs::rename(temp.path(), dir)?;
        Ok(())
    }

    /// Verify the expected production target and every byte before connecting
    /// to the provider. No paths or credentials are taken from the manifest.
    pub fn load(dir: &Path, stack: &str, domain: &str) -> Result<Self> {
        let path = dir.join("release.json");
        if !path.symlink_metadata()?.is_file() || dir.is_symlink() {
            return Err(Error::invalid("expected a regular release manifest"));
        }
        let manifest: Manifest = serde_json::from_slice(&fs::read(path)?)
            .map_err(|_| Error::invalid("invalid Worker release manifest"))?;
        let site = manifest.site;
        if manifest.format != 1
            || manifest.stage != "prod"
            || site.stack != stack
            || site.domain != domain
        {
            return Err(Error::invalid(
                "release does not match the production target",
            ));
        }
        if site
            .bindings
            .values()
            .any(|b| !matches!(b, Binding::PlainText { .. }))
        {
            return Err(Error::invalid(
                "resource access needs a separate reviewed deployment",
            ));
        }
        let modules = Artifact::from_path(dir.join("modules"))?;
        let assets = manifest
            .assets
            .as_ref()
            .map(|_| Artifact::from_path(dir.join("assets")))
            .transpose()?;
        if modules.digest != manifest.modules
            || assets.as_ref().map(|a| &a.digest) != manifest.assets.as_ref()
        {
            return Err(Error::invalid("the release contents have changed"));
        }
        let files = modules.read_dir()?;
        if files.len() != 2
            || !["index.js", "index_bg.wasm"].iter().all(|name| {
                files
                    .get(Path::new(name))
                    .is_some_and(|bytes| !bytes.is_empty())
            })
        {
            return Err(Error::invalid(
                "expected exactly the two worker-build modules",
            ));
        }
        if let Some(assets) = &assets {
            super::super::assets::Assets::read(assets)?;
        }
        Ok(Self {
            site,
            package: Package { modules, assets },
        })
    }

    /// Update an existing Worker using a separate state session. An unknown
    /// Worker, domain change, replacement or expanded plan fails closed.
    pub async fn publish(
        self,
        mut cloud: Cloudflare,
        state: impl spelter::StateStore,
        account: &str,
    ) -> Result<Deployment> {
        super::super::validate_id(account)?;
        let policy = UpdateSite {
            stack: self.site.stack.clone(),
            target: format!("/accounts/{account}/workers/scripts/{}", self.site.stack),
            domain: self.site.domain.clone(),
        };
        cloud.updates_only = true;
        let app = self
            .site
            .app(cloud.clone(), Some(state), Source::Pinned(self.package));
        let result = app
            .deploy_with(&Options::stage("prod"), &Silent, &policy)
            .await?;
        let expected = result.resource::<super::WorkerScript>("Site")?;
        let live = expected.service.managed(cloud.api().await?).await?;
        if !live.is_some_and(|a| {
            a.version.is_some()
                && a.version == expected.version
                && a.digest.is_some()
                && a.digest == expected.digest
                && !a.workers_dev
                && !a.preview_urls
        }) {
            return Err(Error::conflict(
                "the live Worker does not match the saved release",
            ));
        }
        Ok(result)
    }
}

struct UpdateSite {
    stack: String,
    target: String,
    domain: String,
}

impl Approver for UpdateSite {
    fn plan<'a>(&'a self, plan: &'a Plan) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            plan.stack == self.stack
                && plan.stage == "prod"
                && plan.changes.len() == 2
                && plan.changes.iter().all(|c| {
                    !c.conditional
                        && c.leftovers == 0
                        && c.renamed_from.is_none()
                        && c.grants.is_empty()
                })
                && plan.change("Site").is_some_and(|c| {
                    c.kind == "Cloudflare.WorkerScript"
                        && c.target.as_ref() == Some(&self.target)
                        && matches!(c.action, Action::Update | Action::Noop)
                        && !c
                            .props
                            .iter()
                            .any(|p| p.path == "resources" || p.path.starts_with("resources."))
                })
                && plan.change("Apex").is_some_and(|c| {
                    c.kind == "Cloudflare.CustomDomain"
                        && c.target.as_ref() == Some(&self.domain)
                        && c.action == Action::Noop
                })
        })
    }

    fn amendment<'a>(&'a self, _: Amendment<'a>) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}
