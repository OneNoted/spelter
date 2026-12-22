use std::rc::Rc;

use ::worker::js_sys::Function;
use ::worker::wasm_bindgen::JsValue;
use spelter::Error;
use spelter::futures::future::LocalBoxFuture;

use super::{Handlers, Request, Response};
use crate::cron::Tick;
use crate::durable::{Handed, Running};
use crate::queues::Delivered;
use crate::tail::Events;

#[cfg_attr(not(all(target_arch = "wasm32", spelter_function)), allow(dead_code))]
pub(super) trait Dispatch {
    fn fetch(&self, request: Request) -> LocalBoxFuture<'static, spelter::Result<Response>>;
    fn queue(&self, key: &str, batch: Delivered) -> LocalBoxFuture<'static, spelter::Result<()>>;
    fn scheduled(&self, tick: Tick) -> LocalBoxFuture<'static, spelter::Result<()>>;
    fn tail(&self, events: Events) -> LocalBoxFuture<'static, spelter::Result<()>>;
    fn start(
        &self,
        class: &str,
        state: Handed,
        build: Option<String>,
    ) -> LocalBoxFuture<'static, spelter::Result<Rc<dyn Running>>>;
    fn workflow(
        &self,
        name: &str,
        event: JsValue,
        step: JsValue,
        non_retryable: Function,
    ) -> LocalBoxFuture<'static, spelter::Result<JsValue>>;
    fn call(
        &self,
        entrypoint: &str,
        name: String,
        arguments: String,
        builds: (Option<String>, Option<String>),
    ) -> LocalBoxFuture<'static, String>;
}

pub(super) struct Ready<B> {
    pub(super) given: Rc<B>,
    pub(super) handlers: Handlers<B>,
}

fn missing<T>(kind: &str) -> LocalBoxFuture<'static, spelter::Result<T>> {
    let message = format!("this Worker has no {kind} handler");
    Box::pin(async move { Err(Error::msg(message)) })
}

impl<B: 'static> Dispatch for Ready<B> {
    fn fetch(&self, request: Request) -> LocalBoxFuture<'static, spelter::Result<Response>> {
        let Some(respond) = self.handlers.fetch.clone() else {
            return missing("HTTP");
        };
        let given = self.given.clone();
        Box::pin(async move { respond(&given, request).await })
    }

    fn queue(&self, key: &str, batch: Delivered) -> LocalBoxFuture<'static, spelter::Result<()>> {
        let Some((_, respond)) = self.handlers.queues.iter().find(|(k, _)| k == key).cloned()
        else {
            return missing(&format!("{key} queue"));
        };
        let given = self.given.clone();
        Box::pin(async move { respond(&given, batch).await })
    }

    fn scheduled(&self, tick: Tick) -> LocalBoxFuture<'static, spelter::Result<()>> {
        let Some(respond) = self.handlers.scheduled.clone() else {
            return missing("scheduled");
        };
        let given = self.given.clone();
        Box::pin(async move { respond(&given, tick).await })
    }

    fn tail(&self, events: Events) -> LocalBoxFuture<'static, spelter::Result<()>> {
        let Some(respond) = self.handlers.tail.clone() else {
            return missing("tail");
        };
        let given = self.given.clone();
        Box::pin(async move { respond(&given, events).await })
    }

    fn start(
        &self,
        class: &str,
        state: Handed,
        build: Option<String>,
    ) -> LocalBoxFuture<'static, spelter::Result<Rc<dyn Running>>> {
        let Some((_, start)) = self.handlers.classes.iter().find(|(c, _)| c == class) else {
            return missing(&format!("{class} Durable Object"));
        };
        start(self.given.clone(), state, build)
    }

    fn workflow(
        &self,
        name: &str,
        event: JsValue,
        step: JsValue,
        non_retryable: Function,
    ) -> LocalBoxFuture<'static, spelter::Result<JsValue>> {
        let Some((_, run)) = self.handlers.workflows.iter().find(|(w, _)| w == name) else {
            return missing(&format!("{name} workflow"));
        };
        run(self.given.clone(), event, step, non_retryable)
    }

    fn call(
        &self,
        entrypoint: &str,
        name: String,
        arguments: String,
        (ours, theirs): (Option<String>, Option<String>),
    ) -> LocalBoxFuture<'static, String> {
        let mut entrypoints = self.handlers.entrypoints.iter();
        let answer = entrypoints.find(|(e, _)| e == entrypoint).map(|(_, a)| *a);
        let subject = super::rpc::subject(entrypoint);
        let given = self.given.clone();
        Box::pin(async move {
            let outcome = match answer {
                Some(answer) => answer(given.as_ref(), &name, &arguments).await,
                None => crate::calls::Outcome::Unknown,
            };
            let builds = (ours.as_deref(), theirs.as_deref());
            crate::calls::reply(&subject, &name, builds, outcome)
        })
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;
    use crate::tail::{self, Cause, Invocation, Outcome};
    use crate::worker::{Entrypoint, Worker, entrypoint};

    pub struct Ledger;

    #[entrypoint]
    impl Entrypoint for Ledger {
        const NAME: &'static str = "Ledger";
        type Given = ();

        #[call]
        async fn balance(_: &(), account: String) -> spelter::Result<u64> {
            Ok(account.len() as u64)
        }
    }

    pub struct Teller;

    #[entrypoint]
    impl Entrypoint for Teller {
        const NAME: &'static str = "Teller";
        type Given = ();

        #[call]
        async fn greet(_: &(), name: String) -> spelter::Result<String> {
            Ok(format!("hello {name}"))
        }
    }

    fn calls_only() -> Ready<()> {
        let worker: Worker<()> = Worker::new("Api")
            .answers::<Ledger>()
            .answers::<Teller>()
            .into();
        Ready {
            given: Rc::new(()),
            handlers: worker.handlers,
        }
    }

    async fn reply(entrypoint: &str, call: (&str, &str, &str), theirs: &str) -> String {
        let (name, shape, arguments) = call;
        let sent = format!("{shape}\n{arguments}");
        let builds = (Some("ours".to_owned()), Some(theirs.to_owned()));
        let ready = calls_only();
        ready.call(entrypoint, name.to_owned(), sent, builds).await
    }

    #[tokio::test]
    async fn a_worker_that_only_answers_calls_answers_no_request_tick_or_batch() {
        let ready = calls_only();
        let refused = ready.fetch(Request::get("/")).await.unwrap_err();
        assert_eq!(refused.to_string(), "this Worker has no HTTP handler");
        let tick = ready
            .scheduled(Tick::new("0 3 * * *", 0.0))
            .await
            .unwrap_err();
        assert_eq!(tick.to_string(), "this Worker has no scheduled handler");
        let batch = ready
            .queue("Jobs", Delivered::empty("jobs"))
            .await
            .unwrap_err();
        assert_eq!(batch.to_string(), "this Worker has no Jobs queue handler");
        let events = ready.tail(Events::default()).await.unwrap_err();
        assert_eq!(events.to_string(), "this Worker has no tail handler");
    }

    #[tokio::test]
    async fn a_native_test_hands_a_worker_a_batch_of_events() {
        async fn watch(_: &(), events: Events) -> spelter::Result<()> {
            let failed = events.into_iter().find(|run| run.outcome != Outcome::Ok);
            failed.map_or(Ok(()), |run| Err(Error::msg(run.worker)))
        }
        let worker: Worker<()> = Worker::new("Watch").handler(watch).into();
        let ready = Ready {
            given: Rc::new(()),
            handlers: worker.handlers,
        };
        let mut run = Invocation::new("api", Cause::Request(tail::Request::new("GET", "/", 200)));
        ready.tail(Events(vec![run.clone()])).await.unwrap();
        run.outcome = Outcome::ExceededCpu;
        let heard = ready.tail(Events(vec![run])).await.unwrap_err();
        assert_eq!(heard.to_string(), "api");
    }

    #[tokio::test]
    async fn each_entrypoint_of_a_worker_answers_its_own_calls_and_no_other() {
        let balance = ("balance", "balance(account: String) -> u64", r#"["ada"]"#);
        let greet = ("greet", "greet(name: String) -> String", r#"["ada"]"#);
        let answered = reply("Ledger", balance, "ours").await;
        assert_eq!(answered, r#"{"build":"ours","reply":{"ok":3}}"#);
        let answered = reply("Teller", greet, "ours").await;
        assert_eq!(answered, r#"{"build":"ours","reply":{"ok":"hello ada"}}"#);
        let crossed = reply("Ledger", greet, "ours").await;
        assert!(
            crossed.contains("the Worker entrypoint Ledger answers no call greet, though the caller runs the same build"),
            "{crossed}"
        );
    }

    #[tokio::test]
    async fn a_call_to_an_entrypoint_the_worker_no_longer_answers_is_a_rollout() {
        let balance = ("balance", "balance(account: String) -> u64", r#"["ada"]"#);
        let removed = reply("Vault", balance, "older").await;
        let read = crate::calls::read::<u64>(
            "the Worker entrypoint Vault",
            "balance",
            Some("older"),
            &removed,
        );
        let read = read.unwrap_err();
        assert_eq!(read.kind(), spelter::ErrorKind::NotReady);
        assert_eq!(
            read.to_string(),
            "the Worker entrypoint Vault answers no call balance: the two sides run the code of two deploys, as they can for a short while after a deploy"
        );
    }
}
