//! A pretend cloud that holds widgets, and the provider that manages them.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use spelter::prelude::*;
use spelter::{
    App, Apply, Delete, Forecast, Found, Identity, MemoryState, Observe, Outputs, Planning,
    Provider,
};

/// One widget as the pretend cloud stores it.
#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    pub region: String,
    pub size: u32,
    pub label: String,
    /// The widget's access token, as the cloud was told it.
    pub token: Option<String>,
    /// The generation that created it. `None` for a widget made by hand.
    pub owner: Option<String>,
}

#[derive(Default)]
pub struct CloudState {
    pub delete_first: bool,
    pub ignore_token_changes: bool,
    pub refuse_delete: bool,
    pub destination: Option<String>,
    pub access: Option<spelter::serde_json::Value>,
    pub observation: spelter::Observation,
    pub observations: Vec<String>,
    pub messages: BTreeMap<String, Vec<spelter::LogLine>>,
    pub readers: Vec<String>,
    pub widgets: BTreeMap<String, Stored>,
    /// Every provider call that changes or checks a widget, in order:
    /// `create Name`, `update Name`, `delete Name`.
    pub log: Vec<String>,
    /// IDs whose apply fails.
    pub fail: Vec<String>,
}

/// The pretend cloud. It is also the provider of everything in it.
#[derive(Clone, Default)]
pub struct Cloud(pub Arc<Mutex<CloudState>>);

impl Cloud {
    pub fn log(&self) -> Vec<String> {
        self.0.lock().unwrap().log.clone()
    }

    pub fn clear_log(&self) {
        self.0.lock().unwrap().log.clear();
    }

    pub fn names(&self) -> Vec<String> {
        self.0.lock().unwrap().widgets.keys().cloned().collect()
    }

    pub fn get(&self, name: &str) -> Option<Stored> {
        self.0.lock().unwrap().widgets.get(name).cloned()
    }

    pub fn fail(&self, ids: &[&str]) {
        self.0.lock().unwrap().fail = ids.iter().map(|id| id.to_string()).collect();
    }

    /// Put a widget in the cloud that no stack created.
    pub fn insert_foreign(&self, name: &str) {
        self.0.lock().unwrap().widgets.insert(
            name.to_string(),
            Stored {
                region: "eu".to_string(),
                size: 1,
                label: "made by hand".to_string(),
                token: None,
                owner: None,
            },
        );
    }
}

#[spelter::attrs]
pub struct WidgetAttrs {
    /// The name the pretend cloud knows the widget by.
    pub name: String,
    pub arn: String,
    pub size: u32,
}

/// A thing in the pretend cloud.
#[spelter::resource("Test.Widget", attrs = WidgetAttrs, provider = Cloud)]
pub struct Widget {
    /// An explicit name. Generated from the stack, stage and ID if omitted.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Changing the region replaces the widget.
    #[prop(immutable)]
    pub region: Option<String>,
    pub size: Option<u32>,
    pub label: Option<String>,
    pub token: Option<Secret>,
}

spelter::manages!(Cloud: Widget);

fn name_of(props: &WidgetProps, identity: &Identity<'_>) -> String {
    props
        .name
        .clone()
        .unwrap_or_else(|| identity.physical_name())
}

fn attrs(name: &str, size: u32) -> WidgetAttrs {
    WidgetAttrs {
        arn: format!("arn:test:widget/{name}"),
        name: name.to_string(),
        size,
    }
}

impl Provider<Widget> for Cloud {
    fn logs(
        &self,
        target: Observe<'_, Widget>,
        _: spelter::LogQuery,
    ) -> Result<Option<spelter::LogStream>> {
        use spelter::futures::{StreamExt, stream};
        let cloud = self.clone();
        let name = name_of(target.props, &target.identity);
        Ok(Some(
            stream::once(async move {
                let mut state = cloud.0.lock().unwrap();
                state.readers.push(name.clone());
                stream::iter(
                    state
                        .messages
                        .get(&name)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(Ok),
                )
            })
            .flatten()
            .boxed(),
        ))
    }

    fn describe(&self, _: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description {
            access: self.0.lock().unwrap().access.clone(),
            ..Default::default()
        }
    }
    async fn destination(&self) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().destination.clone())
    }
    async fn list(&self) -> Result<Vec<WidgetAttrs>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .widgets
            .iter()
            .map(|(name, w)| attrs(name, w.size))
            .collect())
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["Legacy.Widget"]
    }
    fn upgrade(&self, mut record: spelter::Upgrade<'_>) -> Result<()> {
        if record.from == 0 {
            record.rename("legacy_name", "name")?;
            record.rename("legacy_token", "token")?;
        }
        Ok(())
    }
    fn version(&self) -> u32 {
        1
    }

    fn physical_key(&self, identity: Identity<'_>, props: &WidgetProps) -> Result<String> {
        Ok(name_of(props, &identity))
    }

    fn observation(&self) -> spelter::Observation {
        self.0.lock().unwrap().observation
    }

    async fn observe(&self, request: Observe<'_, Widget>) -> Result<Option<Found<WidgetAttrs>>> {
        let name = name_of(request.props, &request.identity);
        let mut cloud = self.0.lock().unwrap();
        cloud.observations.push(name.clone());
        Ok(cloud.widgets.get(&name).map(|live| {
            if live.owner.as_deref() == Some(request.identity.instance) {
                Found::ours(attrs(&name, live.size))
            } else {
                Found::foreign(attrs(&name, live.size))
            }
        }))
    }

    /// A widget's name, ARN and size follow from its identity and props, so
    /// a plan can say what they will be before anything exists.
    async fn plan(&self, request: Planning<'_, Widget>) -> Result<Forecast<Widget>> {
        if self.0.lock().unwrap().ignore_token_changes
            && request.prior.is_some()
            && request.changes.prop("token")
        {
            return Ok(Forecast::none());
        }
        let forecast = if self.0.lock().unwrap().delete_first
            && request.prior.is_some()
            && request.changes.prop("region")
        {
            Forecast::replace_delete_first()
        } else {
            request.forecast()
        };
        Ok(match request.props {
            Some(props) => forecast.attrs(&attrs(
                &name_of(props, &request.identity),
                props.size.unwrap_or(1),
            )),
            None => forecast,
        })
    }

    async fn apply(&self, request: Apply<'_, Widget>) -> Result<WidgetAttrs> {
        let id = request.identity.id;
        let name = name_of(request.props, &request.identity);
        let mut cloud = self.0.lock().unwrap();
        if cloud.fail.iter().any(|failing| failing == id) {
            bail!("the pretend cloud refused {id}");
        }
        // State holds a fingerprint of the old token: enough for spelter
        // to say that it changed.
        if !request.adopting
            && cloud
                .widgets
                .get(&name)
                .is_some_and(|w| w.owner.as_deref() != Some(request.identity.instance))
        {
            bail!("cannot overwrite a different generation");
        }
        if request.prior.is_some() && request.changes.prop("token") {
            cloud.log.push(format!("rotate {id}"));
        }
        let size = request.props.size.unwrap_or(1);
        if request.protected
            && cloud
                .widgets
                .get(&name)
                .is_some_and(|live| live.size > size)
        {
            bail!("cannot shrink a protected widget");
        }
        let desired = Stored {
            region: request
                .props
                .region
                .clone()
                .unwrap_or_else(|| "eu".to_string()),
            size,
            label: request.props.label.clone().unwrap_or_default(),
            token: request
                .secrets
                .token
                .as_ref()
                .map(|token| token.expose().clone()),
            owner: Some(request.identity.instance.to_string()),
        };
        match cloud.widgets.get(&name) {
            None => cloud.log.push(format!("create {id}")),
            Some(live) if *live != desired => cloud.log.push(format!("update {id}")),
            Some(_) => cloud.log.push(format!("observe {id}")),
        }
        cloud.widgets.insert(name.clone(), desired);
        Ok(attrs(&name, size))
    }

    async fn delete(&self, request: Delete<'_, Widget>) -> Result<()> {
        let name = name_of(request.props, &request.identity);
        let mut cloud = self.0.lock().unwrap();
        if cloud.refuse_delete {
            bail!("deletion interrupted");
        }
        if cloud
            .widgets
            .get(&name)
            .is_some_and(|w| w.owner.as_deref() != Some(request.identity.instance))
        {
            bail!("cannot delete a different generation");
        }
        cloud.log.push(format!("delete {}", request.identity.id));
        cloud.widgets.remove(&name);
        Ok(())
    }
}

/// A stack named `test` that deploys to the pretend cloud.
pub fn app<F, Fut, O>(cloud: &Cloud, state: &MemoryState, program: F) -> App
where
    F: Fn(Scope) -> Fut + 'static,
    Fut: Future<Output = Result<O>> + 'static,
    O: Into<Outputs> + 'static,
{
    Stack::new("test")
        .provide(cloud.clone())
        .state(state.clone())
        .program(program)
}

pub fn keyed(cloud: &Cloud, state: &MemoryState) -> Stack {
    Stack::new("test")
        .provide(cloud.clone())
        .state(state.clone())
        .state_key(Secret::new([7; 32]))
}

pub fn options() -> spelter::Options {
    spelter::Options::stage("unit")
}
