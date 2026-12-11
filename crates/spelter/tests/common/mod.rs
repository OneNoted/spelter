//! A pretend cloud that holds widgets, and the provider that manages them.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use spelter::prelude::*;
use spelter::{App, Delete, Found, MemoryState, Provider, Read, Reconcile};

/// One widget as the pretend cloud stores it.
#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    pub region: String,
    pub size: u32,
    pub label: String,
    /// The widget's access token, as the cloud was told it.
    pub token: Option<String>,
    /// The stack that created it. `None` for a widget made by hand.
    pub owner: Option<String>,
}

#[derive(Default)]
pub struct CloudState {
    pub widgets: BTreeMap<String, Stored>,
    /// Every provider call, in order: `create Name`, `update Name`,
    /// `delete Name`.
    pub log: Vec<String>,
    /// Logical IDs whose reconcile fails.
    pub fail: Vec<String>,
}

/// The pretend cloud. It is also the provider of everything in it, so a
/// stack must hold one to declare a widget.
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

#[spelter::resource("Test.Widget", attrs = WidgetAttrs, provider = Cloud)]
pub struct Widget {
    /// An explicit name. Generated from the stack, stage and ID if omitted.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Changing the region replaces the widget.
    #[prop(immutable)]
    pub region: Option<String>,
    pub size: Option<Input<u32>>,
    pub label: Option<Input<String>>,
    pub token: Option<Secret>,
}

spelter::provider_set!(Cloud: Widget);

fn physical_name(explicit: Option<&String>, cx: &spelter::Context<'_>) -> String {
    explicit.cloned().unwrap_or_else(|| cx.physical_name())
}

impl Provider<Widget> for Cloud {
    async fn reconcile(&self, request: Reconcile<'_, Widget>) -> Result<WidgetAttrs> {
        let name = physical_name(request.news.name.as_ref(), &request.cx);
        let mut cloud = self.0.lock().unwrap();
        if cloud.fail.iter().any(|id| id == request.cx.id) {
            bail!("the pretend cloud refused {}", request.cx.id);
        }
        // The old props come from state, so a secret in them is sealed:
        // it can be compared with the new one but not read.
        if let Some(olds) = request.olds {
            let sealed = olds.token.as_ref().is_some_and(|token| token.is_sealed());
            let had_token = olds.token.is_some();
            assert_eq!(sealed, had_token, "a secret read from state must be sealed");
            if olds.token != request.news.token {
                cloud.log.push(format!("rotate {}", request.cx.fqn));
            }
        }
        let desired = Stored {
            region: request
                .news
                .region
                .clone()
                .unwrap_or_else(|| "eu".to_string()),
            size: request.news.size.as_deref().copied().unwrap_or(1),
            label: request.news.label.as_deref().cloned().unwrap_or_default(),
            token: request
                .news
                .token
                .as_ref()
                .map(|token| token.expose().clone()),
            owner: Some(request.cx.stack.to_string()),
        };
        match cloud.widgets.get(&name) {
            None => cloud.log.push(format!("create {}", request.cx.fqn)),
            Some(live) if *live != desired => cloud.log.push(format!("update {}", request.cx.fqn)),
            Some(_) => cloud.log.push(format!("observe {}", request.cx.fqn)),
        }
        let size = desired.size;
        cloud.widgets.insert(name.clone(), desired);
        Ok(WidgetAttrs {
            arn: format!("arn:test:widget/{name}"),
            name,
            size,
        })
    }

    async fn delete(&self, request: Delete<'_, Widget>) -> Result<()> {
        let mut cloud = self.0.lock().unwrap();
        cloud.log.push(format!("delete {}", request.cx.fqn));
        cloud.widgets.remove(&request.output.name);
        Ok(())
    }

    async fn read(&self, request: Read<'_, Widget>) -> Result<Option<Found<WidgetAttrs>>> {
        let name = physical_name(request.news.name.as_ref(), &request.cx);
        let cloud = self.0.lock().unwrap();
        Ok(cloud.widgets.get(&name).map(|live| {
            let attrs = WidgetAttrs {
                arn: format!("arn:test:widget/{name}"),
                name: name.clone(),
                size: live.size,
            };
            if live.owner.as_deref() == Some(request.cx.stack) {
                Found::Owned(attrs)
            } else {
                Found::Unowned(attrs)
            }
        }))
    }
}

/// A stack named `test` that deploys to the pretend cloud.
pub fn app<F, Fut, O>(cloud: &Cloud, state: &Arc<MemoryState>, program: F) -> App<Cloud>
where
    F: Fn(Scope<Cloud>) -> Fut + 'static,
    Fut: Future<Output = Result<O>> + 'static,
    O: spelter::serde::Serialize + 'static,
{
    Stack::new("test")
        .providers(cloud.clone())
        .state(state.clone())
        .program(program)
}

pub fn options() -> spelter::Options {
    spelter::Options::stage("unit")
}
