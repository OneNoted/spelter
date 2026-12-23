use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::future::poll_fn;
use std::marker::PhantomData;
use std::rc::Rc;
use std::task::Poll;
use std::time::SystemTime;

use serde::de::DeserializeOwned;
use spelter::futures::future::LocalBoxFuture;

use super::{Command, Event, Status, Step, Steps, Workflow, read, write};

// https://developers.cloudflare.com/workflows/reference/limits/
pub(super) const LARGEST: usize = 1 << 20;

pub(super) fn documented(what: impl FnOnce() -> String, text: String) -> spelter::Result<String> {
    if text.len() <= LARGEST {
        return Ok(text);
    }
    Err(spelter::Error::invalid(format!(
        "{}: it is {} bytes of JSON, over the 1 MiB that Cloudflare documents as its limit. Put it in a bucket and pass its key",
        what(),
        text.len()
    )))
}

#[derive(Default)]
pub(super) struct Mailbox {
    events: RefCell<Vec<(String, String)>>,
    waiting: Cell<bool>,
}

impl Mailbox {
    pub(super) async fn wait<E: DeserializeOwned>(&self, kind: &str) -> spelter::Result<E> {
        poll_fn(|_| {
            let mut events = self.events.borrow_mut();
            match events.iter().position(|(sent, _)| sent == kind) {
                Some(at) => {
                    self.waiting.set(false);
                    let (_, event) = events.remove(at);
                    Poll::Ready(read(&event))
                }
                None => {
                    self.waiting.set(true);
                    Poll::Pending
                }
            }
        })
        .await
    }
}

enum State {
    Running,
    Paused,
    Complete(String),
    Errored(String),
    Terminated,
}

struct Run {
    future: RefCell<Option<LocalBoxFuture<'static, spelter::Result<String>>>>,
    mailbox: Rc<Mailbox>,
    state: RefCell<State>,
    params: String,
}

pub(super) struct Engine<W: Workflow> {
    given: OnceCell<Rc<W::Given>>,
    runs: RefCell<HashMap<String, Rc<Run>>>,
    made: Cell<u64>,
}

impl<W: Workflow> Engine<W> {
    pub(super) fn new() -> Self {
        Engine {
            given: OnceCell::new(),
            runs: RefCell::default(),
            made: Cell::new(0),
        }
    }

    pub(super) fn give(&self, given: W::Given) {
        let _ = self.given.set(Rc::new(given));
    }

    fn begin(&self, id: &str, params: String) -> spelter::Result<Rc<Run>> {
        let given = self.given.get().cloned().ok_or_else(|| {
            spelter::Error::invalid(format!(
                "the workflow {} is started before it has what its Worker is given",
                W::NAME
            ))
        })?;
        let mailbox = Rc::new(Mailbox::default());
        let step = Step::<W> {
            steps: Steps::Memory(mailbox.clone()),
            workflow: PhantomData,
        };
        let event = Event {
            params: read(&params)?,
            instance: id.to_owned(),
            started: SystemTime::now(),
        };
        let future = Box::pin(async move {
            let output = W::run(&given, event, &step).await?;
            write(
                || format!("the workflow {} cannot keep its output", W::NAME),
                &output,
            )
        });
        Ok(Rc::new(Run {
            future: RefCell::new(Some(future)),
            mailbox,
            state: RefCell::new(State::Running),
            params,
        }))
    }

    fn run(&self, id: &str) -> spelter::Result<Rc<Run>> {
        let runs = self.runs.borrow();
        let run = runs.get(id).cloned();
        run.ok_or_else(|| {
            spelter::Error::not_found(format!("the workflow {} has no instance {id}", W::NAME))
        })
    }

    pub(super) async fn start(&self, id: Option<&str>, params: String) -> spelter::Result<String> {
        let id = id.map_or_else(
            || {
                self.made.set(self.made.get() + 1);
                format!("{:032x}", self.made.get())
            },
            str::to_owned,
        );
        if self.runs.borrow().contains_key(&id) {
            return Err(spelter::Error::conflict(format!(
                "the workflow {} already has an instance {id}",
                W::NAME
            )));
        }
        let run = self.begin(&id, params)?;
        self.runs.borrow_mut().insert(id.clone(), run.clone());
        drive(&run).await;
        Ok(id)
    }

    pub(super) fn get(&self, id: &str) -> spelter::Result<String> {
        self.run(id).map(|_| id.to_owned())
    }

    pub(super) fn status(&self, id: &str) -> spelter::Result<Status<W::Output>> {
        let run = self.run(id)?;
        let state = run.state.borrow();
        Ok(match &*state {
            State::Running => Status::Running,
            State::Paused => Status::Paused,
            State::Terminated => Status::Terminated,
            State::Errored(error) => Status::Errored(error.clone()),
            State::Complete(output) => Status::Complete(read(output)?),
        })
    }

    pub(super) async fn send(&self, id: &str, kind: &str, event: &str) -> spelter::Result<()> {
        let run = self.run(id)?;
        if !matches!(*run.state.borrow(), State::Running | State::Paused) {
            return Err(spelter::Error::invalid(format!(
                "the instance {id} of the workflow {} has finished and takes no more events",
                W::NAME
            )));
        }
        (run.mailbox.events.borrow_mut()).push((kind.to_owned(), event.to_owned()));
        drive(&run).await;
        Ok(())
    }

    pub(super) async fn change(&self, id: &str, change: Command) -> spelter::Result<()> {
        let run = self.run(id)?;
        let finished = !matches!(*run.state.borrow(), State::Running | State::Paused);
        match change {
            Command::Restart => {
                let again = self.begin(id, run.params.clone())?;
                self.runs.borrow_mut().insert(id.to_owned(), again.clone());
                drive(&again).await;
                return Ok(());
            }
            _ if finished => {
                return Err(spelter::Error::invalid(format!(
                    "the instance {id} of the workflow {} has finished",
                    W::NAME
                )));
            }
            Command::Pause => *run.state.borrow_mut() = State::Paused,
            Command::Resume => {
                *run.state.borrow_mut() = State::Running;
                drive(&run).await;
            }
            Command::Terminate => {
                run.future.borrow_mut().take();
                *run.state.borrow_mut() = State::Terminated;
            }
        }
        Ok(())
    }
}

async fn drive(run: &Run) {
    if !matches!(*run.state.borrow(), State::Running) {
        return;
    }
    let Some(mut future) = run.future.borrow_mut().take() else {
        return;
    };
    let outcome = poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(done) => Poll::Ready(Some(done)),
        Poll::Pending if run.mailbox.waiting.get() => Poll::Ready(None),
        Poll::Pending => Poll::Pending,
    })
    .await;
    match outcome {
        Some(Ok(output)) => *run.state.borrow_mut() = State::Complete(output),
        Some(Err(error)) => *run.state.borrow_mut() = State::Errored(error.to_string()),
        None => *run.future.borrow_mut() = Some(future),
    }
}
