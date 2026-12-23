use std::marker::PhantomData;
use std::time::SystemTime;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use spelter::prelude::*;
use spelter::{Bindings, Input, Output};

use super::Workflow;
use crate::queues::Queue;
use crate::worker::Worker;

/// What an instance of a workflow did, of [what Cloudflare tells](https://developers.cloudflare.com/queues/event-subscriptions/events-schemas/#workflows).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Change {
    #[serde(rename = "instance.queued")]
    Queued,
    /// It started, or went on after a pause or a sleep.
    #[serde(rename = "instance.started")]
    Started,
    #[serde(rename = "instance.paused")]
    Paused,
    #[serde(rename = "instance.errored")]
    Errored,
    /// Someone ended it.
    #[serde(rename = "instance.terminated")]
    Terminated,
    #[serde(rename = "instance.completed")]
    Completed,
}

/// An instance of the workflow `W` changed. It does not say why:
/// [`Workflows::get`](super::Workflows::get) reaches the instance, whose
/// status has the error or the output.
pub struct Run<W> {
    /// The instance's ID.
    pub instance: String,
    pub change: Change,
    pub at: SystemTime,
    workflow: PhantomData<fn() -> W>,
}

impl<W: Workflow> Run<W> {
    /// For a native test of the queue's consumer. It happened now.
    #[cfg(not(spelter_function))]
    pub fn new(instance: impl Into<String>, change: Change) -> Self {
        Run {
            instance: instance.into(),
            change,
            at: SystemTime::now(),
            workflow: PhantomData,
        }
    }
}

impl<W> Clone for Run<W> {
    fn clone(&self) -> Self {
        Run {
            instance: self.instance.clone(),
            change: self.change,
            at: self.at,
            workflow: PhantomData,
        }
    }
}

impl<W> std::fmt::Debug for Run<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("instance", &self.instance)
            .field("change", &self.change)
            .field("at", &self.at)
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct Told {
    r#type: String,
    payload: Payload,
    metadata: Metadata,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Payload {
    instance_id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    event_timestamp: String,
}

const TYPE: &str = "cf.workflows.workflow.";

impl<W> Serialize for Run<W> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let change = serde_json::to_value(self.change).map_err(serde::ser::Error::custom)?;
        Told {
            r#type: format!("{TYPE}{}", change.as_str().unwrap_or_default()),
            payload: Payload {
                instance_id: self.instance.clone(),
            },
            metadata: Metadata {
                event_timestamp: time::written(self.at),
            },
        }
        .serialize(serializer)
    }
}

impl<'de, W> Deserialize<'de> for Run<W> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let told = Told::deserialize(deserializer)?;
        let kind = told.r#type.strip_prefix(TYPE).ok_or_else(|| {
            D::Error::custom(format!("{:?} is not an event of a workflow", told.r#type))
        })?;
        let at = &told.metadata.event_timestamp;
        Ok(Run {
            instance: told.payload.instance_id,
            change: serde_json::from_value(kind.into()).map_err(D::Error::custom)?,
            at: time::read(at).ok_or_else(|| D::Error::custom(format!("{at:?} is not a time")))?,
            workflow: PhantomData,
        })
    }
}

#[cfg(not(spelter_function))]
mod time {
    use std::time::SystemTime;

    pub(super) fn read(text: &str) -> Option<SystemTime> {
        Some(text.parse::<jiff::Timestamp>().ok()?.into())
    }

    pub(super) fn written(at: SystemTime) -> String {
        jiff::Timestamp::try_from(at)
            .map(|at| at.to_string())
            .unwrap_or_default()
    }
}

#[cfg(spelter_function)]
mod time {
    use ::worker::js_sys::Date;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    pub(super) fn read(text: &str) -> Option<SystemTime> {
        let at = Date::parse(text);
        (at >= 0.0).then(|| UNIX_EPOCH + Duration::from_millis(at as u64))
    }

    pub(super) fn written(at: SystemTime) -> String {
        let at = at.duration_since(UNIX_EPOCH).unwrap_or_default();
        let at = Date::new(&(at.as_millis() as f64).into());
        at.to_iso_string().into()
    }
}

/// A Worker made with `declare!`, whose workflow a [`Subscription`] hears.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a declared Worker",
    label = "runs no workflow",
    note = "name the type `declare!` made for the Worker that runs the workflow"
)]
pub trait Runs: 'static {
    #[doc(hidden)]
    fn script(cx: &Scope, subscription: &str, workflow: &'static str) -> Output<String>;
}

impl<H, B> Runs for H
where
    H: Declare<Resource = Worker<B>> + Default + 'static,
    B: Bindings<Worker>,
{
    fn script(cx: &Scope, subscription: &str, workflow: &'static str) -> Output<String> {
        let worker = cx.resolve::<H>();
        let subscription = subscription.to_owned();
        cx.require(&worker, "workflows", move |id, listed| {
            let listed = listed.and_then(|listed| listed.as_array());
            (!listed.is_some_and(|listed| listed.iter().any(|name| name == workflow))).then(|| {
                format!(
                    "the subscription {subscription} hears the workflow {workflow} of the Worker {id}, which does not run it; run it there with .runs(), or name the Worker that does"
                )
            })
        });
        worker.name.clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    r#type: String,
    pub workflow_name: String,
}

/// Where events go.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Destination {
    r#type: String,
    /// `None` in local Wrangler, where a queue has no ID.
    pub queue_id: Option<String>,
}

const QUEUE: &str = "queues.queue";

impl Destination {
    /// The queue with this ID on Cloudflare. [`Subscription::of`] names a
    /// declared one.
    pub fn queue(id: impl Into<String>) -> Self {
        Destination {
            r#type: QUEUE.to_owned(),
            queue_id: Some(id.into()),
        }
    }
}

#[spelter::attrs]
pub struct SubscriptionAttrs {
    pub id: String,
    pub name: String,
    pub source: Source,
    pub destination: Destination,
    pub events: Vec<Change>,
    pub enabled: bool,
    /// `None` in local development.
    pub account_id: Option<String>,
}

/// Sends what the instances of a workflow do to a queue: see
/// [`Subscription::of`].
#[spelter::resource("Cloudflare.Workflow.Subscription", attrs = SubscriptionAttrs, provider = crate::Cloudflare)]
pub struct Subscription {
    /// The Worker script that runs the workflow. Changing it replaces the
    /// subscription.
    #[prop(required, immutable)]
    pub script: String,
    /// The workflow's [`NAME`](Workflow::NAME). Changing it replaces the
    /// subscription.
    #[prop(required, immutable)]
    pub workflow: String,
    #[prop(required)]
    pub events: Vec<Change>,
    #[prop(required)]
    pub destination: Destination,
    /// Generated from the stack, stage and ID if omitted.
    pub name: Option<String>,
}

impl Subscription {
    /// Send each of `events` of the workflow `W`, which the Worker `H` runs,
    /// to the queue `Q`.
    pub fn of<W, H, Q>(
        cx: &Scope,
        id: impl Into<String>,
        events: impl IntoIterator<Item = Change>,
    ) -> Self
    where
        W: Workflow,
        H: Runs,
        Q: Declare<Resource = Queue<Run<W>>> + Default + 'static,
    {
        let id = id.into();
        let script = H::script(cx, &id, W::NAME);
        let events: Vec<Change> = events.into_iter().collect();
        let queue = Input::<Destination>::fields([
            ("type", Input::<String>::from(QUEUE).erase()),
            ("queue_id", Input::from(&cx.resolve::<Q>().id).erase()),
        ]);
        Self::new(id, script, W::NAME, events, queue)
    }
}

#[cfg(not(spelter_function))]
impl crate::remote::plain::Plain for Subscription {
    const KIND: &'static str = "event-subscriptions";
    const PATH: &'static str = "event_subscriptions/subscriptions";
    const ID: &'static str = "id";
    const LONGEST: usize = 64;
    const UPDATE: crate::remote::plain::Update = crate::remote::plain::Update::Patch;
    const SETS: &'static [&'static str] = &["events"];
    const FIXED: &'static [&'static str] = &["source"];

    fn shaped(body: &mut serde_json::Map<String, serde_json::Value>) {
        if let (Some(script), Some(workflow)) = (body.remove("script"), body.remove("workflow")) {
            let named = super::named(
                script.as_str().unwrap_or_default(),
                workflow.as_str().unwrap_or_default(),
            );
            let source = serde_json::json!({"type": "workflows.workflow", "workflow_name": named});
            body.insert("source".to_owned(), source);
            body.insert("enabled".to_owned(), true.into());
        }
    }

    fn claim(props: &SubscriptionProps) -> Option<String> {
        Some(super::named(&props.script, &props.workflow))
    }

    fn refusal(_: u64, said: &str) -> Option<String> {
        said.contains("multiple subscriptions").then(|| {
            "another subscription on the account hears that workflow, and Cloudflare allows one for each. Delete that one, or give this one its name with .name() and deploy with --adopt".to_owned()
        })
    }
}

#[cfg(not(spelter_function))]
pub(crate) fn unheard<'a>(subscriptions: impl Iterator<Item = &'a str>) -> Vec<String> {
    subscriptions
        .map(|id| format!("local Wrangler sends no events of workflows, so the subscription {id} hears nothing here and works once deployed"))
        .collect()
}

#[cfg(all(test, not(spelter_function)))]
mod tests {
    use serde_json::{Value, json};
    use spelter::{Action, App, MemoryState, Options, Stack};

    use super::{Change, Destination, Run, Subscription};
    use crate::Cloudflare;
    use crate::remote::simulator::{self, ACCOUNT, Account};
    use crate::workflows::{Event, Step, Workflow};

    type Shared = std::sync::Arc<std::sync::Mutex<Account>>;

    struct Refund;

    impl Workflow for Refund {
        const NAME: &'static str = "Refund";
        type Given = ();
        type Params = ();
        type Output = ();
        async fn run(_: &(), _: Event<()>, _: &Step<Self>) -> spelter::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_event_reads_as_cloudflare_sends_it_and_writes_the_same() {
        let told = json!({
            "type": "cf.workflows.workflow.instance.errored",
            "source": {"workflowName": "web-shop-refund", "type": "workflows.workflow"},
            "metadata": {
                "accountId": ACCOUNT, "eventSubscriptionId": "b00e901a38fc4acea25e59128b12bdad",
                "eventSchemaVersion": 1, "eventTimestamp": "2026-12-22T19:09:03.828Z",
            },
            "payload": {"versionId": "9317dc9c", "instanceId": "cf_f5b1"},
        });
        let run: Run<Refund> = serde_json::from_value(told.clone()).unwrap();
        assert_eq!(
            (run.instance.as_str(), run.change),
            ("cf_f5b1", Change::Errored)
        );
        let since = run.at.duration_since(std::time::UNIX_EPOCH).unwrap();
        assert_eq!(since.as_millis(), 1_797_966_543_828);
        let written = serde_json::to_value(&run).unwrap();
        for field in ["/type", "/payload/instanceId", "/metadata/eventTimestamp"] {
            assert_eq!(written.pointer(field), told.pointer(field));
        }
        let mut other = told;
        other["type"] = json!("cf.kv.namespace.created");
        let refused = serde_json::from_value::<Run<Refund>>(other).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "\"cf.kv.namespace.created\" is not an event of a workflow"
        );
    }

    fn held(account: &Shared) -> Vec<Value> {
        let account = account.lock().unwrap();
        let all = account.plain.get("event_subscriptions/subscriptions");
        all.cloned().unwrap_or_default()
    }

    async fn account_with(workflows: &[&str]) -> (wiremock::MockServer, Shared) {
        let (server, account) = simulator::account().await;
        for name in workflows {
            let workflows = &mut account.lock().unwrap().workflows;
            workflows.insert((*name).to_owned(), Default::default());
        }
        (server, account)
    }

    fn app(
        server: &wiremock::MockServer,
        state: &MemoryState,
        declare: fn() -> Subscription,
    ) -> App {
        Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(state.clone())
            .program(move |cx| async move {
                cx.add(declare());
                Ok(())
            })
    }

    fn failed(events: &[Change], queue: &str) -> Subscription {
        Subscription::new(
            "Failed",
            "web-shop",
            "Refund",
            events.to_vec(),
            Destination::queue(queue),
        )
    }

    #[tokio::test]
    async fn a_subscription_is_found_after_a_lost_reply_and_changes_in_place() {
        let (server, account) = account_with(&["web-shop-refund", "web-shop-order"]).await;
        let state = MemoryState::new();
        let options = Options::stage("prod");
        let both = || failed(&[Change::Terminated, Change::Errored], "q1");
        account.lock().unwrap().lose_next_create = true;
        let first = app(&server, &state, both);
        first.deploy(&options).await.unwrap_err();
        first.deploy(&options).await.unwrap();
        let made = held(&account);
        assert_eq!(made.len(), 1, "{made:?}");
        assert_eq!(
            made[0],
            json!({
                "id": made[0]["id"], "name": made[0]["name"], "enabled": true,
                "source": {"type": "workflows.workflow", "workflow_name": "web-shop-refund"},
                "destination": {"type": "queues.queue", "queue_id": "q1"},
                "events": ["instance.errored", "instance.terminated"],
            })
        );
        {
            let mut account = account.lock().unwrap();
            let all = account.plain.get_mut("event_subscriptions/subscriptions");
            all.unwrap()[0]["source"]["name"] = json!("Workflows");
        }
        let turned = || failed(&[Change::Errored, Change::Terminated], "q1");
        let forced = Options {
            force: true,
            ..options.clone()
        };
        app(&server, &state, turned).deploy(&forced).await.unwrap();
        assert_eq!(held(&account)[0]["id"], made[0]["id"]);

        let one = || failed(&[Change::Completed], "q2");
        app(&server, &state, one).deploy(&options).await.unwrap();
        let now = held(&account);
        assert_eq!(now[0]["id"], made[0]["id"]);
        assert_eq!(now[0]["events"], json!(["instance.completed"]));
        assert_eq!(now[0]["destination"]["queue_id"], "q2");

        let another = || {
            Subscription::new(
                "Failed",
                "web-shop",
                "Order",
                vec![Change::Errored],
                Destination::queue("q2"),
            )
        };
        let another = app(&server, &state, another);
        let plan = another.plan(&options).await.unwrap();
        assert_eq!(plan.change("Failed").unwrap().action, Action::Replace);
        another.deploy(&options).await.unwrap();
        let now = held(&account);
        assert!(now.len() == 1 && now[0]["id"] != made[0]["id"], "{now:?}");
        assert_eq!(now[0]["source"]["workflow_name"], "web-shop-order");
        another.destroy(&options).await.unwrap();
        assert!(held(&account).is_empty());
    }

    #[tokio::test]
    async fn a_second_subscription_of_one_workflow_is_refused_and_can_be_adopted() {
        let (server, account) = account_with(&["web-shop-refund"]).await;
        account.lock().unwrap().plain.insert(
            "event_subscriptions/subscriptions".to_owned(),
            vec![json!({
                "id": "theirs", "name": "by-hand", "enabled": false,
                "source": {"type": "workflows.workflow", "workflow_name": "web-shop-refund", "name": "Workflows"},
                "destination": {"type": "queues.queue", "queue_id": "q0"},
                "events": ["instance.queued"],
            })],
        );
        let state = MemoryState::new();
        let ours = || failed(&[Change::Errored], "q1");
        let options = Options::stage("prod");
        let refused = app(&server, &state, ours).deploy(&options).await;
        let refused = refused.map(|_| ()).unwrap_err().to_string();
        assert!(
            refused.ends_with("another subscription on the account hears that workflow, and Cloudflare allows one for each. Delete that one, or give this one its name with .name() and deploy with --adopt"),
            "{refused}"
        );
        let named = || failed(&[Change::Errored], "q1").name("by-hand");
        let adopting = Options {
            adopt: true,
            ..options
        };
        let named = app(&server, &MemoryState::new(), named);
        named.deploy(&adopting).await.unwrap();
        let now = held(&account);
        assert_eq!(now.len(), 1);
        assert_eq!(
            (
                &now[0]["id"],
                &now[0]["enabled"],
                &now[0]["destination"]["queue_id"]
            ),
            (&json!("theirs"), &json!(true), &json!("q1"))
        );
    }

    #[tokio::test]
    async fn two_subscriptions_of_one_workflow_are_refused_in_the_plan() {
        let (server, _) = account_with(&["web-shop-refund"]).await;
        let app = Stack::new("web")
            .provide(Cloudflare::mock(server.uri()).account(ACCOUNT))
            .state(MemoryState::new())
            .program(|cx| async move {
                cx.add(failed(&[Change::Errored], "q1"));
                let ended = vec![Change::Completed];
                cx.add(Subscription::new(
                    "Ended",
                    "web-shop",
                    "Refund",
                    ended,
                    Destination::queue("q1"),
                ));
                Ok(())
            });
        let refused = app.plan(&Options::stage("prod")).await;
        let refused = refused.map(|_| ()).unwrap_err().to_string();
        assert!(
            refused.contains("Failed and Ended claim the same physical object of type Cloudflare.Workflow.Subscription")
                && refused.ends_with("web-shop-refund"),
            "{refused}"
        );
    }

    #[test]
    fn local_development_says_which_subscription_hears_nothing() {
        assert_eq!(
            super::unheard(["Failed"].into_iter()),
            [
                "local Wrangler sends no events of workflows, so the subscription Failed hears nothing here and works once deployed"
            ]
        );
    }
}
