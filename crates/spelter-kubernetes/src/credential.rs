//! Optional generation for disposable installs. The general workload API
//! needs only Secret references. No provider path reads a Secret body.
#[cfg(not(spelter_function))]
use std::collections::BTreeMap;
use std::collections::BTreeSet;

#[cfg(not(spelter_function))]
use k8s_openapi::api::core::v1::Secret;
#[cfg(not(spelter_function))]
use kube::{
    Api, ResourceExt as _,
    api::{DeleteParams, ObjectMeta, PostParams, Preconditions},
};
#[cfg(not(spelter_function))]
use spelter::{Apply, Delete, Forecast, Found, Identity, Observe, Planning, Provider};
use spelter::{Error, Handle, ResourceExt, Result, bail};

#[cfg(not(spelter_function))]
use crate::manifest::{OWNER, STACK};
use crate::{Kubernetes, Namespace};

#[spelter::resource("Kubernetes.RandomSecret", attrs = RandomSecretAttrs, provider = Kubernetes)]
pub struct RandomSecret {
    #[prop(required, immutable)]
    pub namespace: String,
    #[prop(required, immutable)]
    pub name: String,
    pub keys: Vec<String>,
    pub after: Vec<String>,
}

#[spelter::attrs]
pub struct RandomSecretAttrs {
    pub name: String,
    pub uid: String,
}

fn validate<'a>(ns: &str, name: &str, keys: impl IntoIterator<Item = &'a str>) -> Result<()> {
    if !crate::manifest::dns_label(ns)
        || name.len() > 253
        || !name.split('.').all(crate::manifest::dns_label)
    {
        bail!("invalid namespace or Secret name");
    }
    let mut seen = BTreeSet::new();
    for key in keys {
        if !crate::manifest::valid_data_key(key) || !seen.insert(key) {
            bail!("invalid or duplicate Kubernetes Secret key name");
        }
    }
    if seen.is_empty() {
        bail!("provide one or more Kubernetes Secret keys");
    }
    Ok(())
}

impl Namespace {
    /// Replace a generated Secret with new random values without renaming it
    /// in source. Start at 1 and raise the number for each later rotation.
    /// Rotation N creates a new Secret `NAME.rN`, moves every workload that
    /// reads it in the same deploy, then deletes the old one. Deployments
    /// roll and Jobs run again. A consumer that stores the value, such as a
    /// database password, must accept the new one.
    pub fn rotate_secret(&self, name: &str, rotation: u32) -> Result<()> {
        validate(&self.name, name, ["key"])?;
        let mut catalog = self.catalog.lock().unwrap();
        if catalog
            .rotations
            .insert(name.into(), rotation)
            .is_some_and(|other| other != rotation)
        {
            bail!("Secret {name} has two different rotations");
        }
        let ns = self.clone();
        let name = name.to_owned();
        self.cx.on_settle(move || {
            if !ns.catalog.lock().unwrap().secrets.contains_key(&name) {
                return Err(Error::invalid(format!(
                    "rotate_secret names {name}, which no generated key in namespace {} uses",
                    ns.name
                )));
            }
            Ok(())
        });
        Ok(())
    }

    /// Generate immutable 256-bit credentials on first creation. Values
    /// are never outputs. Rotate them with [`Namespace::rotate_secret`].
    #[track_caller]
    pub fn random_secret(&self, name: &str, keys: &[&str]) -> Result<Handle<RandomSecret>> {
        validate(&self.name, name, keys.iter().copied())?;
        let keys = keys
            .iter()
            .map(|key| key.to_string())
            .collect::<BTreeSet<_>>();
        let mut catalog = self.catalog.lock().unwrap();
        if let Some(existing) = catalog.secrets.get(name) {
            if existing.keys != keys {
                bail!(
                    "Secret {name} is generated with keys {:?} and {:?}. Use separate names for independent credentials",
                    existing.keys,
                    keys
                );
            }
            return Ok(existing.handle.clone());
        }
        // Declared once the namespace is complete, with its rotation.
        let handle = self.cx.reference::<RandomSecret>(name);
        catalog.secrets.insert(
            name.into(),
            crate::namespace::Keys {
                handle: handle.clone(),
                keys: keys.clone(),
                digest: None,
            },
        );
        let (cx, ns) = (crate::namespace::at_caller(&self.cx), self.clone());
        let name = name.to_owned();
        self.cx.on_settle(move || {
            let physical = ns.catalog.lock().unwrap().secret_name(&name);
            let resource = RandomSecret::new(&name, ns.name, physical)
                .keys(keys)
                .after(ns.parent.iter().map(|p| &p.name))
                .adopt_if(false);
            cx.add(resource);
            Ok(())
        });
        Ok(handle)
    }
}

#[cfg(not(spelter_function))]
impl Kubernetes {
    async fn secret_api(&self, props: &RandomSecretProps) -> Result<Api<Secret>> {
        validate(
            &props.namespace,
            &props.name,
            props.keys.iter().map(String::as_str),
        )?;
        Ok(Api::namespaced(
            self.session().await?.client.clone(),
            &props.namespace,
        ))
    }
}

#[cfg(not(spelter_function))]
impl Provider<RandomSecret> for Kubernetes {
    fn describe(&self, request: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description {
            access: Some(serde_json::json!({"generateKeys":request.props["keys"]})),
            ..Default::default()
        }
    }

    fn observation(&self) -> spelter::Observation {
        spelter::Observation::Always
    }

    fn recreate_missing(&self) -> bool {
        false
    }

    async fn destination(&self) -> Result<Option<String>> {
        Ok(Some(self.session().await?.destination.clone()))
    }
    fn physical_key(&self, _: Identity<'_>, props: &RandomSecretProps) -> Result<String> {
        validate(
            &props.namespace,
            &props.name,
            props.keys.iter().map(String::as_str),
        )?;
        Ok(crate::manifest::key(
            "",
            "Secret",
            Some(&props.namespace),
            &props.name,
        ))
    }
    async fn plan(&self, req: Planning<'_, RandomSecret>) -> Result<Forecast<RandomSecret>> {
        let Some(props) = req.props else {
            return Ok(req.forecast());
        };
        // A rotation changes the immutable name, which plans a replacement.
        if let Some(prior) = req.prior
            && prior.props.name == props.name
            && prior.props.keys != props.keys
        {
            bail!(
                "generated secrets are immutable. Rotate {} with Namespace::rotate_secret to change its keys",
                props.name
            );
        }
        Ok(req.forecast().know(|out| &out.name, &props.name))
    }

    async fn observe(
        &self,
        req: Observe<'_, RandomSecret>,
    ) -> Result<Option<Found<RandomSecretAttrs>>> {
        let Some(meta) = self
            .secret_api(req.props)
            .await?
            .get_metadata_opt(&req.props.name)
            .await?
        else {
            return Ok(None);
        };
        let uid = meta
            .uid()
            .ok_or_else(|| Error::invalid("missing Secret UID"))?;
        let owned = meta
            .annotations()
            .get(OWNER)
            .is_some_and(|s| s == req.identity.instance)
            && req.attrs.is_none_or(|a| a.uid == uid);
        let attrs = RandomSecretAttrs {
            name: req.props.name.clone(),
            uid,
        };
        // A generated Secret's value is known only to the generation that
        // made it, so no other one is ever taken over, even when adopting.
        Ok(Some(if owned {
            Found::ours(attrs)
        } else {
            let holder = format!(
                "whoever wrote Secret {}: Spelter never takes over a generated Secret",
                req.props.name
            );
            Found {
                attrs,
                holder: spelter::Holder::Claimed(holder),
            }
        }))
    }

    async fn apply(&self, req: Apply<'_, RandomSecret>) -> Result<RandomSecretAttrs> {
        let name = &req.props.name;
        if let Some(found) = self
            .observe(Observe::<RandomSecret> {
                identity: req.identity,
                props: req.props,
                attrs: req.attrs,
            })
            .await?
        {
            return match found {
                Found {
                    attrs,
                    holder: spelter::Holder::Ours,
                } => Ok(attrs),
                _ => Err(Error::conflict("will not take over a Secret")),
            };
        }
        if req.prior.is_some() || req.attrs.is_some() {
            bail!("generated Secret {name} disappeared. Restore it or rotate to a new name");
        }
        let mut keys = BTreeMap::new();
        for key in &req.props.keys {
            let mut bytes = [0; 32];
            getrandom::fill(&mut bytes)
                .map_err(|_| Error::msg("cannot generate a random Secret"))?;
            keys.insert(key.clone(), crate::sha(&bytes));
        }
        let secret = Secret {
            immutable: Some(true),
            string_data: Some(keys),
            metadata: ObjectMeta {
                name: Some(name.clone()),
                annotations: Some(BTreeMap::from([
                    (OWNER.to_owned(), req.identity.instance.to_owned()),
                    (
                        STACK.to_owned(),
                        crate::object::Owner::from(req.identity).stack(),
                    ),
                ])),
                ..Default::default()
            },
            ..Default::default()
        };
        // Do not surface errors that might contain the submitted object.
        let result = self
            .secret_api(req.props)
            .await?
            .create(&PostParams::default(), &secret)
            .await
            .map_err(|_| Error::msg(format!("could not create immutable Secret {name}")))?;
        Ok(RandomSecretAttrs {
            name: name.clone(),
            uid: result
                .uid()
                .ok_or_else(|| Error::invalid("missing Secret UID"))?,
        })
    }

    async fn exists(&self, destination: Option<&str>, addresses: &[String]) -> Result<Vec<bool>> {
        <Self as Provider<crate::Object>>::exists(self, destination, addresses).await
    }

    /// What Kubernetes deletes along with the Secret: what names it as
    /// owner, through any number of links.
    async fn contents(&self, target: Delete<'_, RandomSecret>) -> Result<spelter::Contents> {
        // Joined before anything else is awaited, so that the deletions a
        // plan asks about together share one read of the namespace.
        let read = self.namespace_read(&target.props.namespace);
        let api = self.secret_api(target.props).await?;
        let Some(meta) = api.get_metadata_opt(&target.props.name).await? else {
            return Ok(spelter::Contents::default());
        };
        let uid = meta.metadata.uid.clone().unwrap_or_default();
        if meta
            .annotations()
            .get(OWNER)
            .is_none_or(|value| value != target.identity.instance)
            || target.attrs.is_some_and(|attrs| attrs.uid != uid)
        {
            return Ok(spelter::Contents::default());
        }
        let address = crate::manifest::key(
            "",
            "Secret",
            Some(&target.props.namespace),
            &target.props.name,
        );
        let finalizers = meta.metadata.finalizers.clone().unwrap_or_default();
        let stack = crate::object::Owner::from(target.identity).stack();
        self.owned_contents(read, stack, (&uid, &address, &finalizers))
            .await
    }

    async fn delete(&self, req: Delete<'_, RandomSecret>) -> Result<()> {
        let api = self.secret_api(req.props).await?;
        let Some(meta) = api.get_metadata_opt(&req.props.name).await? else {
            return Ok(());
        };
        if meta
            .annotations()
            .get(OWNER)
            .is_none_or(|value| value != req.identity.instance)
            || req
                .attrs
                .is_some_and(|a| Some(&a.uid) != meta.metadata.uid.as_ref())
        {
            return Err(Error::conflict("refusing to delete an unowned Secret"));
        }
        let delete = async |orphan: bool| {
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    uid: meta.uid(),
                    resource_version: meta.resource_version(),
                }),
                ..if orphan {
                    DeleteParams::orphan()
                } else {
                    Default::default()
                }
            };
            api.delete(&req.props.name, &params)
                .await
                .map(|_| ())
                .map_err(|_| Error::msg("could not delete generated Secret"))
        };
        let uid = meta.uid().unwrap_or_default();
        let what = ("", "Secret", req.props.name.as_str(), uid.as_str());
        // What could not be looked into in the namespace does not follow.
        if !self
            .delete_alone(&req.props.namespace, what, async || delete(true).await)
            .await?
        {
            delete(false).await?;
        }
        Ok(())
    }
}
