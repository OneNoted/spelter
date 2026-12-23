use std::cell::RefCell;

use spelter::futures::future::join;
use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Objects, State};
use spelter_cloudflare::worker::Request;

use crate::CallsDeps;

/// Notes in which order its events do what.
pub struct Turns {
    state: State,
    said: RefCell<Vec<String>>,
}

impl Turns {
    fn say(&self, line: &str) {
        self.said.borrow_mut().push(line.to_owned());
    }

    async fn asks(&self, deps: &CallsDeps, times: u32) -> Result<()> {
        for _ in 0..times {
            deps.echo.fetch(Request::get("/turn")).await?;
        }
        Ok(())
    }

    async fn work(&self, deps: &CallsDeps, name: &str) -> Result<()> {
        self.say(&format!("{name} in"));
        self.asks(deps, 8).await?;
        self.state.alarm_time().await?;
        self.say(&format!("{name} out"));
        Ok(())
    }
}

#[durable::object]
impl durable::Object for Turns {
    const CLASS: &'static str = "Turns";
    type Given = CallsDeps;

    async fn start(state: State, _: &CallsDeps) -> Result<Self> {
        Ok(Turns {
            state,
            said: RefCell::default(),
        })
    }

    #[call]
    pub async fn quick(&self, _: &CallsDeps) -> Result<()> {
        self.say("quick");
        Ok(())
    }

    #[call]
    pub async fn said(&self, _: &CallsDeps) -> Result<Vec<String>> {
        Ok(self.said.take())
    }

    #[call]
    pub async fn kept(&self, _: &CallsDeps) -> Result<Option<bool>> {
        self.state.kv().get("kept")
    }

    #[call]
    pub async fn turn(&self, deps: &CallsDeps, how: String) -> Result<String> {
        let state = &self.state;
        match how.as_str() {
            "shared" => self.work(deps, "a").await?,
            "exclusive" => state.exclusively(self.work(deps, "a")).await?,
            "nested" => {
                let inner = async {
                    self.say("b in");
                    state.exclusively(self.work(deps, "a")).await?;
                    self.asks(deps, 3).await?;
                    self.say("b out");
                    Ok(())
                };
                state.exclusively(inner).await?
            }
            "fails" => {
                let fails = state.exclusively(async {
                    self.work(deps, "a").await?;
                    Err::<(), _>(spelter::Error::conflict("changed its mind"))
                });
                return Ok(fails.await.unwrap_err().to_string());
            }
            "beside" => {
                let beside = async {
                    self.say("c in");
                    self.asks(deps, 8).await?;
                    self.say("c out");
                    Ok::<_, spelter::Error>(())
                };
                let (one, other) = join(state.exclusively(self.work(deps, "a")), beside).await;
                one.and(other)?
            }
            "dropped" => {
                let mut long = Box::pin(state.exclusively(self.work(deps, "a")));
                for _ in 0..3 {
                    let _ = spelter::futures::poll!(long.as_mut());
                }
                drop(long);
                self.say("dropped");
                self.asks(deps, 8).await?;
                self.say("on");
            }
            "restarts" => {
                self.say("lost");
                state.kv().put("kept", &true)?;
                state.restart("it was asked to").await?
            }
            "restarts alone" => {
                self.say("lost");
                state.kv().put("kept", &true)?;
                let restarts = async { state.restart("nobody was in the way").await? };
                state.exclusively::<()>(restarts).await?
            }
            "restores" => {
                let to = durable::Bookmark::new("0");
                state.restore(&to, async |_| Ok(())).await?
            }
            "panics" => {
                state
                    .exclusively::<()>(async {
                        self.asks(deps, 1).await?;
                        panic!("exclusive work of Turns panics on purpose")
                    })
                    .await?
            }
            _ => {}
        }
        self.asks(deps, 1).await?;
        Ok("done".to_owned())
    }
}

/// Asks an object for a turn and, while it takes it, for six quick ones.
pub async fn take_turns(turns: &Objects<Turns>, how: &str) -> Result<String> {
    let one = turns.named(how)?;
    one.quick().await?;
    one.said().await?;
    let quick = async {
        for _ in 0..6 {
            one.quick().await?;
        }
        Ok::<_, spelter::Error>(())
    };
    let (turned, _) = join(one.turn(how.to_owned()), quick).await;
    let turned = turned.unwrap_or_else(|error| error.to_string());
    let old = one.kept().await.map_err(|error| error.to_string());
    let one = turns.named(how)?;
    let (said, kept) = (one.said().await?, one.kept().await?);
    Ok(format!("{turned}: {} {kept:?} {old:?}", said.join(", ")))
}
