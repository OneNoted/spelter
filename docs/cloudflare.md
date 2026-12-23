# Rust Workers on Cloudflare

[Edge Notes](../examples/edge/src/lib.rs) uses Worker HTTP types and
`EDGE_WRITE_TOKEN`. [Lambda Notes](aws.md#notes) uses Lambda HTTP types
and `NOTES_WRITE_TOKEN`. Both bind storage, a size limit and a secret.

## A first Worker

```sh
cargo spelter new worker my-app
cd my-app
cargo spelter dev
```

The project pins the Rust it needs in `rust-toolchain.toml`, which rustup
fetches on the first build, and `cargo spelter doctor` checks the other
tools. `dev` serves the Worker at <http://localhost:8787>, which answers
"Hello from Rust".

To deploy, sign in with `wrangler login`, or set `CLOUDFLARE_API_TOKEN` to
an API token. When the sign-in reaches several accounts, set
`CLOUDFLARE_ACCOUNT_ID` to one of them. Then run `cargo spelter deploy` and
confirm the plan it shows. The Worker is private, so its `url` is `null`
until `.public()` is added to it in `src/lib.rs` and it is deployed again.
For up to half a minute a new address can answer 404 with error code 1042; the
deploy that makes it says so.
`cargo spelter destroy` deletes what the deploy made.

## Handlers and triggers

Use one handler per event, including one per consumed queue. See the
[rejected combinations](../crates/spelter-cloudflare/tests/ui).

- A failed scheduled handler fails its run: the error rejects the promise
  handed to `waitUntil`, which Cloudflare records as the run's status.
- A failed queue handler has every message it did not acknowledge
  delivered again.
- A failed HTTP handler answers 500.

### Schedules

A Worker runs on a schedule with a handler that takes a `cron::Tick`:

```rust
async fn tidy(_deps: &(), tick: cron::Tick) -> Result<()> {
    log!("{} fired", tick.cron);
    Ok(())
}

declare! {
    pub Tidy: Worker<()> = Worker::new("Tidy")
        .handler(tidy)
        .cron(cron!("0 3 * * *"))
        .cron(cron!("0 18 * * FRIL"));
}
```

`cron!` takes five fields: minute, hour, day of the month, month and weekday.

| field | values | alone |
|---|---|---|
| minute | `0` to `59` | |
| hour | `0` to `23` | |
| day of the month | `1` to `31` | `L` the last, `L-3` three before it, `15W` the weekday nearest to the 15th, `LW` the last weekday |
| month | `1` to `12`, `JAN` to `DEC` | |
| weekday | `SUN` to `SAT` | `FRIL` the last Friday, `FRI#2` the second |

- Each field is `*`, a value, a range `1-5`, a list `1,15`, or any of them with
  a step, `*/10`. A range over the end is two: `22-23,0-2`. `22-2` is
  refused, since Cloudflare takes it and runs it too early, as seen on 23
  December 2026.
- **The compiler refuses a wrong expression, and one that never comes such as
  `0 0 30 2 *`.** For text known only while the program runs, write
  `Cron::parse(text)?`.
- A weekday is written by its name, since `1` is Sunday in a Worker's
  [cron trigger](https://developers.cloudflare.com/workers/configuration/cron-triggers/#supported-cron-expressions)
  and Monday almost everywhere else. A day of the month and a weekday cannot
  stand together: Cloudflare does not say whether it means both or either.
- A Worker's schedules are in UTC. [A job](#jobs) of a Durable Object can follow
  a time zone.

### Queue consumers

A batch handler adds a consumer with the Worker's removal, adoption, local
and rename settings. Set batch size, window, concurrency, retries, delay
and dead-letter queue on that handler. Delivery can repeat.

A batch reads as it does on Lambda:

- `batch.process(|message| async move { ... Ok(()) })` hands each message
  to the closure, acknowledges it when the closure succeeds, and retries it
  alone when the closure fails or the body is not the queue's type.
- `batch.messages()` gives each message to handle by hand with `ack()` and
  `retry()`. The first of the two wins, as
  [Cloudflare documents](https://developers.cloudflare.com/queues/configuration/batching-retries/).
- When the handler returns `Ok`, every message it did not retry is
  acknowledged.

A queue has one consumer. A program in which two Workers consume one queue
fails as soon as it has run, before anything is built, naming both Workers
and the queue. A renamed Worker keeps its consumer. A Worker that takes a
queue over from another names that Worker on its handler,
`.consumer_renamed_from("Old")`, and the consumer moves to the new script
in place, so the queue always delivers. A deploy that finds the queue
delivering to another Worker of the stack says which, and which of the two
to write.

### Events of other Workers

`.tailed_by::<Watch>()` hands each run of a Worker to the Worker `Watch`
once it has ended, as [Tail Workers](https://developers.cloudflare.com/workers/observability/logs/tail-workers/)
do. `Watch` is a Worker with a handler that takes `tail::Events`: what
started each run, how it ended, its log lines and what it threw. The plan
shows `may send its events to Watch`. [Edge Notes](../examples/edge/src/lib.rs)
records what started each run of its API.

- `Watch` is deployed first, and a Worker lets go of it before it is
  deleted. One added by hand is drift.
- A consumer without that handler, a Worker that tails itself and a circle
  of Workers are refused before anything is planned. Cloudflare accepts all
  three: it drops the events of the first, and the others never end.
- A Durable Object's runs, and the calls Spelter makes, arrive as runs of
  their own.
- Cloudflare writes `REDACTED` over what looks like a credential in a
  request's URL and headers, which is a guess and can miss one.
  `request.unredacted()` gives the request as it was sent: decide what to
  keep of it.
- An outcome or an event Cloudflare adds later arrives as `Other`.
- Local Wrangler delivers the events, without the name of the Worker they
  came from. `tail::Invocation::new` makes one for a native test.

## Compatibility and placement

- `.compatibility_date("2026-10-01")` pins the runtime's behavior. The
  default is the date this version of Spelter was checked against.
  `.compatibility_flags(["nodejs_compat"])` turns on
  [flags](https://developers.cloudflare.com/workers/configuration/compatibility-flags/)
  beyond the date, in local Wrangler as on Cloudflare. A flag Cloudflare
  refuses fails the deploy with its name.
- `.placement(Placement::Smart)` runs the HTTP handler near what it reaches
  most, which Cloudflare learns from traffic for up to 15 minutes after a
  deploy. `Placement::Region("aws:us-east-1")`, `Hostname` and `Host` name
  the place instead. [Placement](https://developers.cloudflare.com/workers/configuration/placement/)
  moves only the HTTP handler, so only a Worker with one takes it. A region
  without its cloud, or a host without its port, is refused before
  anything is planned.

## Testing handlers

Use the `testing` feature from the same SDK source as the application.
[Edge Notes](../examples/edge/src/lib.rs) shows native tests. The
[differential suite](../crates/spelter-cloudflare/parity/tests/differential.rs)
compares memory clients with local Wrangler. Check the
[known differences](#not-yet-verified-on-cloudflare) before relying on
boundary behavior.

- [KV](https://developers.cloudflare.com/kv/api/write-key-value-pairs/)
  rejects empty keys, `.`, `..`, keys over 512 bytes and values over 25 MiB.
  [R2](https://developers.cloudflare.com/r2/platform/limits/) rejects keys
  over 1,024 bytes. Both lists follow cursors to the end, keeping the order
  across pages of up to 1,000 keys
  ([KV](https://developers.cloudflare.com/kv/api/list-keys/),
  [R2](https://developers.cloudflare.com/r2/api/workers/workers-api-reference/)).
- [Queues](https://developers.cloudflare.com/queues/platform/limits/) take
  up to 128,000 bytes per message including internal metadata. Memory
  reserves 100 bytes for metadata, leaving 127,900 bytes for each message's
  JSON, in a batch too. A batch takes 1 to 100 messages and up to 256,000
  bytes of JSON in total. The test compares bodies in order, then checks
  which messages came back for a second attempt.
  [The first acknowledgement or retry wins](https://developers.cloudflare.com/queues/configuration/batching-retries/),
  even if the handler then returns an error.
- [D1](https://developers.cloudflare.com/d1/worker-api/#type-conversion)
  passes numbers through JavaScript both ways. The largest safe integer is
  2^53 − 1; a whole number outside it reads as an `f64` and may have lost
  precision. Duplicate column names keep the last value at the first
  position. [D1 limits](https://developers.cloudflare.com/d1/platform/limits/)
  apply per statement. SQLite in memory limits parameters to 100, statement
  text to 100,000 bytes, a string, BLOB or stored row to 2,000,000 bytes,
  and tables and results to 100 columns. A multi-statement call binds
  parameters only on its last statement and rolls back all writes on
  failure.
- A service binding rejects a GET or HEAD request with a body. HEAD
  responses keep the status and headers and have no body. A handler error
  reaches the caller as a 500 with the body `INTERNAL SERVER ERROR`.
- Refusals keep the service's message, including SQLite's error details
  and codes, without the JavaScript stack or build paths.
- A rate limiter's namespace and a dataset are checked against the other
  types in the stage for as long as the process runs. Two programs of one
  stack and stage in one test binary that give different types the same
  name refuse each other, so give them different stack names.

Vectorize is not on the list: local Wrangler has no Vectorize of its own,
and local development answers from [recorded calls](workers-ai.md#local-fixture-format).
Where Cloudflare's documentation and local Wrangler differ, the form in
memory follows the documentation, and the case is listed under
[Not yet verified on Cloudflare](#not-yet-verified-on-cloudflare).

## Capabilities

Bindings give the Worker the whole named KV namespace, queue sender, R2
bucket, D1 database, service or Vectorize index. A client's method list
does not restrict the binding. Review indirect access through services.
See [AI scope and cost](workers-ai.md).

SQL for D1 is text of the program with its values as parameters, so that what
a user sent never becomes part of it. A statement put together while the
program runs is a `d1::Statement::unchecked`.

`binding()` on KV, R2 and D1 gives workers-rs's own binding for what these
methods leave out, such as expiry or ranges; it is `None` in memory.

Some fields need no resource. The plan shows each as one binding, and what
it does counts against the account:

| Field | Binding | What the Worker can do |
|---|---|---|
| `ai::Run` | `AI` | [runs models](workers-ai.md) |
| `browser::Run` | `BROWSER` | [renders web pages](#browser) |
| `images::Edit` | `IMAGES` | [transforms images](#images) it is handed |
| `loader::Load` | `LOADER` | [runs code](#code-at-run-time) received at run time |
| `media::Convert` | `MEDIA` | [transforms videos](#media) it is handed |

A service binding names the script of the Worker its type settles on, which
the permission report shows as `<Api.name>`. That Worker must have an HTTP
handler. One without is refused when the program has run, before anything
is planned, also when a scope binds another Worker.

## Durable Objects

A [Durable Object](https://developers.cloudflare.com/durable-objects/) class
is a Rust type that implements `durable::Object`, hosted by one Worker with
`.hosts::<Room>()`. The class is given what its Worker is given, and
answers `fetch`, `alarm` and, for WebSockets it accepted, messages, closes
and errors. `start` runs before anything reaches a new object, so it can
make tables. Every class is stored in [SQLite](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/).
[Edge Notes](../examples/edge/src/lib.rs) counts visits in one.

A Worker reaches a class only through a field: `Objects<Room>` for a class
it hosts, bound as `ROOM`, and `Objects<Room, On<Chat>>` for one the Worker
`Chat` hosts, bound as `CHAT_ROOM`. Binding a class the named Worker does
not host is refused before anything is planned. `named`, `unique` and
`with_id` give a stub whose `fetch` reaches the object.

`#[durable::object]` on the class's `impl durable::Object` block makes each
method marked `#[call]` a method of its stub, in a trait named after the
class: `RoomCalls` gives `room.say(line).await?`. The compiler checks the
method, its arguments and its answer where the call is made.

- A call is an `async fn` that takes `&self`, then what the class is given,
  then its arguments, and answers a `Result`. Arguments and answer travel
  as JSON over [Workers RPC](https://developers.cloudflare.com/workers/runtime-apis/rpc/),
  so they are owned types that serde writes and reads, at most 32 MiB. A
  float arrives as it was sent, and a value JSON would read back as another,
  a number that is not finite or `Some(None)`, is refused where it is
  written.
- A panic in a call, or in a class's `fetch` or `alarm`, reaches the caller
  as an error that names the class and the event and says the Worker's code
  panicked. Every event then running in that Worker ends the same way, since
  they share its code, and the object starts again with its next event. A
  panic in a Worker's handler answers 500.
- An error a call returns reaches the caller with its kind and message. A
  refusal the caller should handle can be a value instead:
  `Result<Result<Paid, Declined>>`.
- During a rollout, an object can run the code of another deploy. Each call
  and each answer carry the digest of their module, which a Worker that
  hosts or binds a class gets as `SPELTER_BUILD`, and each call carries its
  arguments' names and types and its answer's type as the caller's build
  has them. When the builds differ, a call the class does not know, a call
  whose arguments or answer changed, or arguments or an answer one side
  cannot read, fails with `ErrorKind::NotReady`, so a caller can match on it
  and try again. Within one build the same failure is a defect and fails with
  `ErrorKind::Other`.
- A Worker that binds a class with calls needs a compatibility date of
  2024-04-03 or later, when [stubs gained RPC](https://developers.cloudflare.com/workers/configuration/compatibility-flags/).
  The default is later. An earlier one is refused before anything is
  planned unless the Worker turns on the compatibility flag `rpc`, and a
  Worker that turns on `no_rpc` is refused.
- A class with calls needs no `fetch`.

A deploy writes the classes as Cloudflare's
[declarative exports](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/#the-declarative-exports-field),
and the plan says what each change does to them: a class made, renamed or
deleted.

- `.class_renamed_from("Room")` after the `.hosts()` of its new name
  renames a class. Its objects keep their storage.
- Removing a class deletes the storage of all its objects, and so does
  deleting the Worker, which takes its classes with it. Cloudflare does not
  show whether a class holds anything, so both need `.destroy()` on the
  Worker, also to destroy a stage, where an empty KV namespace or D1
  database needs nothing.
- Cloudflare keeps a class another Worker still binds, and the deploy that
  removes it fails and names that Worker. If the same deploy drops the
  binding, deploying again finishes the removal. If it deletes that Worker,
  keep the class until a deploy has deleted it, since a failed deploy
  deletes nothing.
- Moving a class from one Worker to another is not supported yet and is
  refused.
- After an upload, an object in use can go on with the old code for [up to
  five minutes](https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/),
  on the same storage. Then it starts again with the new code, and loses
  what it held only in memory. The plan says so.
- `.object_updates(durable::Updates::Within(Duration::from_secs(60)))` on the
  Worker sets another wait, at most 24 hours, and `durable::Updates::AtOnce`
  none. It is for every class the Worker hosts and counts for each upload
  from the next on: changed alone, it uploads nothing. A request that still
  runs when its object starts again goes on with the old code beside it. It
  can read, and each write is an error, so old code never writes over what
  new code did.

Local Wrangler gets the live classes and no renames or deletions, so a
class renamed in local development starts empty.

In a native test, `Objects::running(given)` runs the class's own code with its
storage in memory: see [Testing objects](#testing-objects).
`Objects::answering` gives objects that hand each request to a function with
the object's ID instead; there a named object's ID is its name.

### Storage

Each object has a SQLite database of its own, an alarm, and single values by
key. A theatre that gives up unpaid seats fifteen minutes after the last one
was held:

```rust
use std::time::Duration;

use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Alarm, State};

pub struct Theatre(State);

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Seat {
    id: u32,
    who: Option<String>,
}

#[durable::object]
impl durable::Object for Theatre {
    const CLASS: &'static str = "Theatre";
    const SCHEMA: &'static [&'static str] = &[
        include_str!("seats.sql"),
        "ALTER TABLE seats ADD COLUMN paid INTEGER NOT NULL DEFAULT 0",
    ];
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Theatre(state))
    }

    #[call]
    pub async fn hold(&self, _: &(), seat: u32, who: String) -> Result<()> {
        self.0.transaction(|| {
            let hold = "UPDATE seats SET who = ?2 WHERE id = ?1 AND who IS NULL";
            if self.0.sql().execute(hold, &[seat.into(), who.into()])? == 0 {
                return Err(spelter::Error::conflict(format!("seat {seat} is taken")));
            }
            self.0.set_alarm_in(Duration::from_secs(900))
        })
    }

    #[call]
    pub async fn free(&self, _: &()) -> Result<Vec<Seat>> {
        self.0
            .sql()
            .query("SELECT id, who FROM seats WHERE who IS NULL", &[])
    }

    #[call]
    pub async fn visit(&self, _: &()) -> Result<u64> {
        let visits = self.0.kv().get("visits")?.unwrap_or(0) + 1;
        self.0.kv().put("visits", &visits)?;
        Ok(visits)
    }

    async fn alarm(&self, _: &(), _: Alarm) -> Result<()> {
        let give_up = "UPDATE seats SET who = NULL WHERE paid = ?1";
        self.0.sql().execute(give_up, &[false.into()]).map(drop)
    }
}
```

- `SCHEMA` holds the steps that make an object's tables and change them later:
  SQL in the program, or a file with `include_str!`. Each runs once in the life
  of an object, in order, right before the first statement that needs them. An
  object that is never asked for SQL has no table. **Only add steps.** The plan
  refuses a step that was edited after an upload had it, before anything is
  uploaded, and names the class and the step. It asks the live version, which
  carries its steps as `SPELTER_SCHEMAS`, so the steps of a deploy that stopped
  after its upload count too. An object checks its own steps as well. A class
  that made its tables in `start` before begins its steps with `CREATE TABLE
  IF NOT EXISTS`, since its objects have them already.
- `execute` answers how many rows changed, `query` reads each row into a type
  of yours by column name, `first` reads one, and `each` hands them over one by
  one when they are too many for memory.
- SQL is text of the program, so what a user sent can only be a parameter,
  `?1`. To pick a table while the program runs, say so with
  `Statement::unchecked`.
- `transaction` keeps all that its closure did, or nothing when it returns an
  error: rows, keys and the alarm. Without one, Cloudflare already keeps all
  writes up to the next `await` or none of them.
- A deferred foreign key that is still wrong when its event ends resets the
  object. Cloudflare undoes all that the event wrote and tells the caller so. In
  a native test the `transaction` fails at once.
- An integer beyond 2^53 − 1 is an error as a parameter and in a field of an
  integer type, since Cloudflare keeps one exactly only up to there. A field of
  any other type, such as `f64` or `serde_json::Value`, gets it rounded without
  an error. Keep it as text.
- An object has one alarm. One that fails rings again up to six times, and
  `Alarm` says how often it did. For more than one thing to do later, see
  [Jobs](#jobs).
- `delete_all` deletes everything, the alarm too. Cloudflare forgets an object
  that keeps nothing, so an object for one session or upload can clean up
  after itself, for example when its alarm rings. The next statement runs the
  `SCHEMA` again and finds the tables there and empty.
- `wait_until` goes on with work after the answer is sent.

### Jobs

A job is a method an object calls on itself later. Mark it `#[job]` in the
class's `#[durable::object]` block, and schedule it by its name:

```rust
pub struct Hall(State);

#[durable::object]
impl durable::Object for Hall {
    const CLASS: &'static str = "Hall";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Hall(state))
    }

    #[job]
    async fn give_up(&self, _: &(), seat: u32) -> Result<()> {
        self.0.kv().delete(&format!("seat-{seat}")).map(drop)
    }

    #[call]
    pub async fn hold(&self, _: &(), seat: u32, who: String) -> Result<()> {
        let id = format!("seat-{seat}");
        self.0.transaction(|| {
            self.0.kv().put(&id, &who)?;
            let minutes = Duration::from_secs(15 * 60);
            self.0.jobs::<Self>().give_up(&id).after(minutes, seat)
        })
    }

    #[call]
    pub async fn pay(&self, _: &(), seat: u32) -> Result<bool> {
        self.0
            .jobs::<Self>()
            .give_up(format!("seat-{seat}"))
            .cancel()
    }
}
```

- Read it as what, for which ID, when, and with what. The compiler checks the
  name and the arguments. `at` takes a time instead of a delay.
- The ID is the job's own: `give_up("seat-4")` and `remind("seat-4")` are two
  jobs. Scheduling the same one again replaces it. `cancel()` says whether there
  was one, and does not stop one that runs already.
- **A job runs at least once, so it can run twice**, for example when the object
  stops in the middle of it. What it does outside the object has to bear that.
- One that fails is never dropped. It runs again after 2 seconds, then after
  twice as long each time, up to once an hour, until it succeeds or is cancelled.
  An object that stops in a job counts as a failure. The Worker's log says since
  when the job fails and how to cancel it.
- Due jobs run one after the other, in the order they are due. **A slow one holds
  up the rest**, up to the [15 minutes](https://developers.cloudflare.com/durable-objects/platform/limits/)
  Cloudflare gives an alarm. Longer work belongs in a [Workflow](#workflows).
- Scheduling is part of a `transaction`, as here: the seat and its job are kept
  together, or neither is.
- `jobs::<Self>().all()` lists what is stored: when each runs next, how often and
  since when it failed, and why. An entry can be cancelled there too.
- `set_alarm` and `alarm` work beside jobs as they do without them.
- A deploy can lack a job, or change its arguments, while some are stored. Those
  fail with an error that names the form they were stored with, and are kept, so
  they run once the method is back. The plan says which jobs are gone or changed.
  It cannot see whether any is stored.

A job can also run again and again:

```rust
pub struct Shop(State);

#[durable::object]
impl durable::Object for Shop {
    const CLASS: &'static str = "Shop";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        let jobs = state.jobs::<Self>();
        jobs.sweep("all").every(Duration::from_secs(600))?;
        jobs.report("daily")
            .cron(cron!("0 9 * * MON-FRI", "Europe/Stockholm"), 7)?;
        Ok(Shop(state))
    }

    #[job]
    async fn sweep(&self, _: &()) -> Result<()> {
        self.0.kv().delete("old").map(drop)
    }

    #[job]
    async fn report(&self, _: &(), days: u32) -> Result<()> {
        self.0.kv().put("report", &days)
    }
}
```

- `every` and `cron` run a job until it is cancelled. `every` runs first after
  one pause, and a second is the shortest. Scheduling the same again changes
  nothing, so `start` can do it each time the object wakes. Another pause,
  expression, zone or argument replaces the old schedule.
- **One that fails is tried again like any other job, and at its next regular
  time at the latest.** It is still one job, so it never runs twice at once. Once
  it succeeds it is back on its schedule: one for 9:00 that succeeds at 9:07 runs
  next at 9:00 the day after.
- Regular times that passed while the object could not run become one run.
- `cron!` takes [what it takes for a Worker](#schedules), and a time zone when
  the job follows one. **The compiler refuses a time zone that does not exist.**
  For what is known only while the program runs, write
  `Cron::parse(&text)?.zone(&name)`. `parse` then answers with the error, and
  scheduling does for the zone, by its name. Nothing is stored.
- **When the clocks go forward**, a time they skip runs an hour later:
  `30 2 * * *` in Stockholm runs at 3:30 that day. No day is left out.
- **When the clocks go back**, a time that is there twice runs once, the first
  time.
- With `*` for the hour, a job runs in every hour that really passes: none is
  made up in spring, and both run in autumn. `every` counts real time and does
  not notice the clocks.

### Alone, again and back

An object runs one piece of code at a time, but another event can come in
wherever a handler waits for something outside, such as `fetch`.

- `state.exclusively(async { … }).await?` lets no other event in until the work
  is over, also while it waits. An error it returns comes back, and the object
  lives on. SQL, keys and `transaction` never wait and need none of this. What
  the work waits for has to begin in it: a call to the object itself, or a
  future polled before, waits forever, and after 30 seconds Cloudflare resets
  the object.
- `state.restart("why").await?` stops the object. Its storage is on disk first,
  and what it held in memory is gone. Every event in it ends with an error that
  has the reason, and none gets an answer. The next event starts it again. A
  stub that got the error keeps giving it, so take a new one.
- `state.bookmark()` is this moment, and `bookmark_at` one of the last 30 days.
  `state.restore(&bookmark, keep).await?` takes all the object's tables, its keys
  and its alarm back to it. **What the object stored since is gone from it.** An
  alarm whose time is over by now rings at once. The object then starts again as
  after `restart`, so whoever called gets an error here too.

`restore` hands `keep` the way back before anything happens: the moment before,
to which a second `restore` returns. Store it outside the object, for example in
KV. The object itself forgets it, so storing it there is refused, and when
`keep` fails nothing is taken back. No other event runs in between. The caller's
error and the Worker's log name the way back as well. Steps of the `SCHEMA` that
are newer than the moment run again.

A handler that ends with `restart` or `restore` needs no answer after it,
whatever it returns: both come back only with an error. Await `restore`, and
never drop it halfway: the object would run on, and lose what it stores from
then on at its next start.

Local Wrangler has no bookmarks. Test `restore` in a native test.

### Testing objects

`Objects::running` starts each object with the class's own `start` and a
`State` in memory, so the theatre above, whose `seats.sql` makes three seats, is
tested like any other code, with its real SQL:

```rust
async fn a_seat_nobody_pays_for_is_free_again() -> Result<()> {
    let theatres = Objects::<Theatre>::running(());
    let royal = theatres.named("royal")?;
    royal.hold(1, "ada".to_owned()).await?;
    assert_eq!(royal.free().await?.len(), 2);

    theatres.restart(&royal)?;
    theatres.advance(Duration::from_secs(900)).await?;
    assert_eq!(royal.free().await?.len(), 3);
    Ok(())
}
```

- A step of the `SCHEMA` that is wrong fails the first statement of the test.
- `restart` stops an object, as a deploy or a crash does. Its storage stays,
  and what it held in memory is gone.
- Time stands still until `advance`, which rings each alarm that is due by
  then. One that fails is tried again as on Cloudflare, after 2, 4, 8, 16, 32
  and 64 seconds, and is the error when its last try failed.
- `State::exclusively`, `restart`, `bookmark` and `restore` work as above, and
  their callers get the same errors. `bookmark_at` needs Cloudflare. Work that
  another event has begun goes on beside `exclusively`; only new events wait.
- `advance` runs the jobs that are due too. One whose last try failed is the
  error, with the words of the log.
- `Objects::running_with(|own| given)` is for a Worker that binds the class it
  hosts: `own` reaches the same objects.
- SQL runs in SQLite with Cloudflare's limits, and what Cloudflare refuses,
  such as `BEGIN` or most `PRAGMA`s, is refused with the same words or clearer
  ones. The [differential suite](../crates/spelter-cloudflare/parity/tests/differential.rs)
  runs one set of checks here and in local Wrangler.
- What `wait_until` goes on with is over before the caller has its answer.
  SQLite's mathematical functions, such as `sqrt`, may be missing. Containers
  need local Wrangler. For WebSockets see [below](#testing-a-websocket).

### WebSockets

An object can hold the WebSockets of many clients and pass on what each
says. While nobody says anything, Cloudflare lets it
[hibernate](https://developers.cloudflare.com/durable-objects/best-practices/websockets/):
the clients stay connected, and the next message starts the object again.
A chat room, at `/ROOM/NAME`:

```rust
use spelter::prelude::*;
use spelter_cloudflare::durable::{self, Close, Message, Objects, Socket, State};
use spelter_cloudflare::worker::{Request, Response, Worker};

declare! {
    pub Chat: Worker<ChatDeps> = Worker::new("Chat").handler(join).hosts::<Room>().public();
}

#[derive(Bindings)]
pub struct ChatDeps {
    rooms: Objects<Room>,
}

async fn join(deps: &ChatDeps, request: Request) -> Result<Response> {
    if !request.wants_websocket() {
        return Ok(Response::error("open a WebSocket at /ROOM/NAME", 426));
    }
    let room = request.path().split('/').nth(1).unwrap_or_default();
    deps.rooms.named(room)?.fetch(request).await
}

pub struct Room(State);

impl Room {
    fn tell(&self, from: &Socket, said: &str) -> Result<()> {
        let name: String = from.attached()?.unwrap_or_default();
        for socket in self.0.sockets()? {
            socket.send(format!("{name}: {said}"))?;
        }
        Ok(())
    }
}

impl durable::Object for Room {
    const CLASS: &'static str = "Room";
    type Given = ChatDeps;

    async fn start(state: State, _: &ChatDeps) -> Result<Self> {
        Ok(Room(state))
    }

    async fn fetch(&self, _: &ChatDeps, request: Request) -> Result<Response> {
        let name = request.path().rsplit('/').next().unwrap_or_default();
        let (socket, response) = self.0.accept(&[name])?;
        socket.attach(&name)?;
        Ok(response)
    }

    async fn websocket_message(&self, _: &ChatDeps, from: Socket, said: Message) -> Result<()> {
        match said {
            Message::String(line) => self.tell(&from, &line),
            Message::Binary(_) => from.close(&Close::new(4000, "this room takes only text")?),
        }
    }

    async fn websocket_close(&self, _: &ChatDeps, from: Socket, close: Close) -> Result<()> {
        self.tell(&from, &close.to_string())
    }
}
```

- `accept` gives the object's end of the WebSocket and the response that
  gives the client its end. Return that response through the Worker as it
  is. Tags beyond [what Cloudflare takes](https://developers.cloudflare.com/durable-objects/api/state/#acceptwebsocket),
  10 of at most 256 characters, are an error.
- What the object keeps in its fields is gone after it hibernated. `attach`
  keeps up to 16 KB with one WebSocket, and `sockets_tagged` finds the ones
  accepted with a tag. The object's storage keeps the rest.
- `sockets` lists the WebSockets that are open, without one that is closing.
- Spelter answers a client's close before `websocket_close` runs, so the
  client never waits for it. A `Close` has the client's code and reason, and
  can be given to `close` as it is. A client that vanished or broke the
  protocol ends there too, and `is_lost` tells it from one that closed.
- Clients should connect again when their connection ends. A room that
  hibernates after a deploy takes the new code with everyone still
  connected. One kept busy is started again [after five
  minutes](https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/):
  its clients are cut off, and `websocket_close` does not run for them.
- A class without `websocket_message` closes a WebSocket at its first
  message, with the code 1003 and a reason that names the class.
- An error a handler returns is in the Worker's log, and the WebSocket stays
  open. Tell the client yourself if it should know.
- `auto_reply("ping", "pong")` answers a client's ping without starting the
  object.

### Testing a WebSocket

A test opens a WebSocket through the Worker's own handler and takes the client's
end out of the response, here with the chat room above:

```rust
async fn everyone_in_the_room_hears_what_is_said() -> Result<()> {
    let rooms = Objects::<Room>::running_with(|rooms| ChatDeps { rooms });
    let deps = ChatDeps {
        rooms: rooms.clone(),
    };
    let ada = join(&deps, Request::websocket("/lobby/ada"))
        .await?
        .client()?;
    let bob = join(&deps, Request::websocket("/lobby/bob"))
        .await?
        .client()?;

    ada.send("hello").await?;
    assert_eq!(bob.heard()?, ["ada: hello"]);

    rooms.hibernate(&rooms.named("lobby")?)?;
    bob.send("still there?").await?;
    assert_eq!(ada.heard()?, ["ada: hello", "bob: still there?"]);

    ada.close(&Close::new(1000, "bye")?).await?;
    assert_eq!(
        bob.heard()?,
        ["bob: still there?", "ada: closed with 1000: bye"]
    );
    Ok(())
}
```

- **Nothing waits for time to pass.** `send` comes back when the object is done
  with the message, so what it told anybody is there. An error of
  `websocket_message`, which Cloudflare only logs, is the error of `send`. It does
  not wait for an alarm or a job, which `advance` runs, nor for work of another
  object that the handler did not await.
- `heard` gives the texts since it was last asked, and `heard_bytes` the bytes.
  Silence is a test as well: `assert!(bob.heard()?.is_empty())`.
- **Let each room sleep once in a test.** `hibernate` drops what the object holds in
  its fields and keeps its WebSockets with their tags and attachments. A room that
  notes who is there in a field works until Cloudflare lets it sleep, and this
  shows it.
- `restart` is a deploy or a crash: it also cuts the clients off, and
  `websocket_close` does not run for them. `closed` tells how a WebSocket ended.
- `close` closes it from the client's side, and `lose` is a client whose network is
  gone. When the object closes one, its `websocket_close` runs once the event that
  closed it is over, so that event cannot wait for it.
- Two messages at once, with `join`, run beside each other as on Cloudflare: where
  one handler awaits something, the other may come in between, unless
  `exclusively` keeps it out.
- There is no network, so nothing here breaks the protocol, and nothing is too
  large to send. The [differential suite](../crates/spelter-cloudflare/parity/tests/differential.rs)
  holds one conversation both here and in local Wrangler.

## Containers

A Durable Object class can run a [container](https://developers.cloudflare.com/containers/)
beside each of its objects, a Linux image that does what a Worker cannot.
`CONTAINER` on the class says what it is and all it may do, and the object
drives it through the `container::Container` of its state:

```rust,ignore
impl durable::Object for Echo {
    const CLASS: &'static str = "Echo";
    const CONTAINER: Option<Spec> =
        Some(Spec::new(Image::rust("echo-server")).max_instances(3));
    type Given = WebDeps;

    async fn start(state: State, _: &WebDeps) -> Result<Self> {
        Ok(Echo { container: state.container()? })
    }

    async fn fetch(&self, deps: &WebDeps, request: Request) -> Result<Response> {
        let start = Start::new().secret("API_KEY", &deps.key);
        self.container.start(start).await?;
        let server = self.container.port(8080)?;
        server.ready().await?;
        server.fetch(request).await
    }
}
```

- `Image::rust("echo-server")` is a binary of the workspace, built for
  `x86_64-unknown-linux-musl` and pushed to Cloudflare's registry by the
  deploy, without Docker. It needs
  `rustup target add x86_64-unknown-linux-musl`. Add `.package("server")` where
  several packages have a binary of that name. `Image::registry` names an image by digest that
  Cloudflare pulls [from Docker Hub, Amazon ECR or Google Artifact Registry](https://developers.cloudflare.com/containers/platform-details/image-management/#use-pre-built-container-images).
- `Image::dockerfile("server")` builds the Dockerfile in that directory, named
  by its path from the package and inside the workspace, with the Docker or
  Podman of the machine that deploys, for Linux on x86-64. Spelter takes the
  image out of the engine and pushes it itself, so the engine is never given
  a login.
- `Start::command` runs in place of the image's command. An image with an
  `ENTRYPOINT` runs it in place of that on Cloudflare, and gets it as
  arguments in local Wrangler.
- A container reaches no other machine unless the class says
  `.open_internet()`. The plan says when it does, and `stack.online` in a
  [policy](../crates/spelter-engine/proof/README.md) lists every class that
  does.
- A container is handed only what `start` gives it. A secret given with
  `.secret(…)` is in no plan, state or log.
- Its disk is empty at each start. Cloudflare stops it soon after its object
  was last used, or after the time `.idle(…)` gives. `start` does nothing
  when it runs already, so call it before each use.
- `ready` waits up to a minute for an HTTP answer. A first start on
  Cloudflare took 19 seconds. A container that cannot start is an error
  that says why.

The application that runs the containers is a resource of its own, made
after the Worker and gone before it. The API token needs `Containers Write`.

A new image or instance type, and opening or closing the internet, rolls out
to the containers after the Worker's new code is live, so **new Worker code
talks to old containers until the rollout is through**. Change what the two
say to each other in two deploys. The plan says that containers restart, and
the deploy says how far the rollout is and waits up to two minutes for it.
When Cloudflare gives a rollout up after that, `cargo spelter drift` shows it
and `--repair` starts it again. A container is asked to stop with SIGTERM and
[killed after 15 minutes](https://developers.cloudflare.com/containers/platform-details/rollouts/).
Linux ignores a signal the first process of a container does not handle, so
handle SIGTERM in your server or a rollout waits for the kill.

A Dockerfile that downloads something, such as a `FROM` by tag or an
`apt-get install`, makes another image each time. Spelter builds it when a
file the build sees changed, and otherwise keeps the image it deployed last,
so **a new version of what it downloads comes in only with a change of
yours**, or when the registry has lost that image and it is built again. Pin a
base image by its digest and the change shows in the file.

- The build sees the files of the directory that its `.dockerignore` leaves
  in, and is given a copy of exactly those. An empty directory is not one of
  them, nor are Spelter's own files in `.spelter`. A deploy refuses files that
  changed since the plan, and so does the `apply` of a saved plan, on a
  machine that has the directory too. When the directory is the package
  itself, name `target` in `.dockerignore`: a deploy writes to it.
- As in Git, a file can be run or it cannot. Other permissions differ between
  two clones, so a build sees 755 or 644, whatever yours are. Use
  `COPY --chmod` for others.
- The plan says that a build is due and does not run it, so it cannot say
  whether the image will differ. The digest of the files is a secret,
  `files of server`, since one of them can hold one: no plan shows it, and
  the state keeps it sealed. That needs `.state_passphrase_env(…)` on the
  stack.
- Podman keeps the layers of each build as untagged images, so that the next
  one is quick. `podman image prune` removes them.
- What you copy into an image is in the image. Name a secret in
  `.dockerignore` and give it to the container with `Start::secret`.

A deploy of an unchanged program does not look whether the application is
still there. `cargo spelter drift` does, and `cargo spelter deploy --force`
makes one that is gone again.

The registry keeps two images of a class: the one its containers run and the
one before it. A deploy that changes the application deletes older ones once
its rollout is through. When a rollout outlasts its deploy, they stay until
the next deploy that changes the application. Rolling a Worker back to a
version whose image is gone fails.

Local Wrangler runs the same image with Docker, or with another engine
whose socket `DOCKER_HOST` names. A changed Dockerfile is built again when
you start `dev` again or change the program. `dev` says when none answers, and then
`state.container()` fails. In a native test, `Container::answering` stands in
for a container.

## Calls between Workers

A Worker can answer calls from another Worker, with types the compiler
checks on both sides. An entrypoint is a type that implements
`worker::Entrypoint`, and its Worker answers it with
`.answers::<Accounts>()`. `#[worker::entrypoint]` on its
`impl worker::Entrypoint` block makes each method marked `#[call]` a call.
A Worker that binds it with `Calls<Accounts, On<Api>>`, bound as
`API_ACCOUNTS`, makes the calls as methods from the trait `AccountsCalls`:
`deps.accounts.balance(name).await?`.

- A call is an `async fn` that takes what its Worker is given, then its
  arguments, and answers a `Result`. It takes no `self`, since an entrypoint
  keeps nothing between calls.
- The binding reaches that entrypoint's calls and nothing else, neither the
  Worker's HTTP handler nor its other entrypoints, which is least privilege
  by construction and narrower than a `Service<Api>`, which reaches the
  Worker's whole HTTP handler.
- A Worker that only answers calls needs no handler. Binding an entrypoint
  the named Worker does not answer is refused before anything is planned.
- Two Workers can call each other, by an entrypoint, a `Service` or an object.
  Cloudflare takes such a binding only once the other Worker is there, so when
  both are new, one of them goes up empty first. The plan says which. Until it
  is written it answers 503, no object of it starts, and nobody reaches it by an
  address. A destroy deletes both, and keeps both as long as a Worker outside
  still uses one of them.
- Cloudflare ties such a binding to the Worker that is there, not to its name.
  When somebody deletes that one, the `drift --repair` or deploy that makes it
  again also uploads each Worker of the stage that uses it once more. The plan
  says why.
- Calls travel as the calls of a Durable Object class do: arguments and
  answer as JSON over Workers RPC, an error with its kind and message, a
  panic as an error that names the entrypoint and the call, and during a
  rollout a call one side cannot follow as `ErrorKind::NotReady`. A Worker
  that binds an entrypoint needs RPC as a Worker that binds a class does.
- A call to an entrypoint its Worker does not export, not yet or no
  longer, reaches no code of Spelter's: Cloudflare answers it with
  `internal error; reference = …`, which names nothing, and the caller gets
  that error as it is. It can happen while an entrypoint is being removed,
  between the upload of the Worker that drops it and the upload of a Worker
  that still called it.
- With the `testing` feature, `Calls::answering(given)` runs the
  entrypoint's own calls in a native test, through the same encoding.
- Local development runs both Workers in local Wrangler, where the binding
  reaches the same entrypoint. [Edge Notes](../examples/edge/src/lib.rs)
  reads a note through one, and a missing note keeps its kind.

## Workflows

A [workflow](https://developers.cloudflare.com/workflows/) is a Rust type
that implements `workflows::Workflow`, run by one Worker with
`.runs::<Publish>()` and reached through a `Workflows` field. The
[`workflows` module](../crates/spelter-cloudflare/src/workflows.rs) shows
its parts with an example, and [Edge Notes](../examples/edge/src/lib.rs)
saves a proposed note once someone with its token approves it.

- Params, events, step values and output travel as JSON text, the same in
  a native test, and one that JSON cannot carry, such as a number that is
  not finite or `Some(None)`, is refused where it is written. Params
  or an event given outside Spelter, from the dashboard or Wrangler, are read
  from their JSON, in which JavaScript has put keys that look like integers
  first, in ascending order.
- Cloudflare documents a limit of [1 MiB](https://developers.cloudflare.com/workflows/reference/limits/)
  for params, an event and a step value. A native test holds you to it. A
  deployed Worker sends what it has and leaves the answer to Cloudflare. Put
  something larger in a bucket and pass its key.
- A panic during a run fails the instance without trying it again, as
  local Wrangler shows.
- An instance finishes with the code it started with: one that sleeps or
  waits through a deploy runs its later steps with its first code, as
  seen on Cloudflare. While it sleeps or waits it reports running.
- Cloudflare knows the workflow as the Worker's script name, `-` and the
  workflow's name in lower case, at most 64 characters. The workflow's
  name is letters, digits and `_`, not starting with a digit, differs in
  more than case from the Worker's other workflows, and is not also a
  Durable Object class of the Worker. Neither is a word JavaScript
  reserves or the Worker's generated module uses, such as `default` or
  `workflow`. A Worker that runs or binds a workflow needs a compatibility
  date of 2024-10-22 or later. Each of these is refused before anything
  is planned.
- A deploy uploads the Worker, then registers each workflow it runs. The
  plan says when it makes one.
- Removing a workflow, renaming it, moving it to another Worker or
  deleting its Worker deletes the workflow and its instances. When
  Cloudflare lists any, the plan says how many and in which states,
  finished ones kept until their retention ends included, and it needs
  `.destroy()` on the Worker, also to destroy a stage. A workflow without
  instances goes without it. Spelter finds a Worker's workflows on
  Cloudflare by its script, so one the program does not declare, such as
  one an update registered before it failed, goes the same way. A name
  Cloudflare gives another script's workflow is refused, and that
  workflow is left alone.
- Cloudflare keeps a workflow whose Worker is deleted, so Spelter deletes
  the workflows first. A deletion cut short after that finishes on the
  next destroy. A Worker deleted outside Spelter leaves its workflows and
  their instances: `drift` reports it missing, `deploy --force` uploads it
  again and they run on, and a destroy deletes them.

In a native test, `Workflows::running(given)` runs the workflow in the test
itself: a step that fails is tried again at once, a sleep returns at once,
a wait takes an event sent with `send` and has no timeout, and a step's
timeout is not kept to. `Workflows::running_with(|own| given)` gives a
Worker that binds its own workflow that binding. Code between steps runs
once in a test, where on Cloudflare it runs again after each sleep and
event, and `start` in a test runs the instance at once up to its first
wait.

### When a run fails

A run can fail without its own code getting to say so. Cloudflare can tell a
queue [what a workflow's instances do](https://developers.cloudflare.com/queues/event-subscriptions/events-schemas/#workflows),
and a `workflows::Subscription` asks for it:

```rust
use spelter::prelude::*;
use spelter_cloudflare::log;
use spelter_cloudflare::queues::{Batch, Queue};
use spelter_cloudflare::worker::{Request, Response, Worker};
use spelter_cloudflare::workflows::{
    Change, Event, On, Run, Status, Step, Subscription, Workflow, Workflows,
};

declare! {
    pub Shop: Worker<ShopDeps> = Worker::new("Shop").handler(serve).runs::<Refund>();
    pub Runs: Queue<Run<Refund>> = Queue::new("Runs");
    pub Failed: Subscription = |cx: &Scope| {
        Subscription::of::<Refund, Shop, Runs>(cx, "Failed", [Change::Errored, Change::Terminated])
    };
    pub Watch: Worker<WatchDeps> = Worker::new("Watch").handler(watch);
}

pub async fn program(cx: Scope) -> Result<()> {
    cx.add(Failed);
    cx.add(Watch);
    Ok(())
}

#[derive(Bindings)]
pub struct ShopDeps {
    refunds: Workflows<Refund>,
}

async fn serve(deps: &ShopDeps, request: Request) -> Result<Response> {
    deps.refunds.start(&request.path().to_owned()).await?;
    Ok(Response::ok("on its way"))
}

pub struct Refund;

impl Workflow for Refund {
    const NAME: &'static str = "Refund";
    type Given = ShopDeps;
    type Params = String;
    type Output = ();

    async fn run(_: &ShopDeps, order: Event<String>, step: &Step<Self>) -> Result<()> {
        step.run("pay back", || pay_back(&order.params)).await
    }
}

async fn pay_back(order: &str) -> Result<()> {
    Err(spelter::Error::invalid(format!("{order} was never paid")))
}

#[derive(Bindings)]
pub struct WatchDeps {
    refunds: Workflows<Refund, On<Shop>>,
}

async fn watch(deps: &WatchDeps, runs: Batch<Runs>) -> Result<()> {
    runs.process(|run| async move {
        let id = &run.body.instance;
        match deps.refunds.get(id).await?.status().await? {
            Status::Errored(why) => log!("the refund {id} failed: {why}"),
            _ => log!("the refund {id} is {:?}", run.body.change),
        }
        Ok(())
    })
    .await
}
```

- The queue's messages are `Run<Refund>`. A queue of anything else, or of
  another workflow's runs, does not compile.
- A step that fails with `Error::invalid` is not tried again, so this run
  fails at once. After any other error Cloudflare tries the step again, by
  default for about five minutes, before the run fails.
- An event says which instance changed, how and when, and not why. Ask the
  workflow for the instance's status, as above. A subscriber can ask for
  `Queued`, `Started`, `Paused`, `Errored`, `Terminated` and `Completed`.
- Cloudflare allows one subscription for each workflow. Two in one program
  are refused in the plan. When there is one from elsewhere, such as the
  dashboard, the deploy says what to do.
- The events and the queue change in place. Another workflow replaces the
  subscription.
- Cloudflare deletes a queue that a subscription still sends to, without a
  word. Spelter deletes the subscription first.
- Local Wrangler sends no such events, and `cargo spelter dev` says so for
  each subscription. In a native test, call the consumer with
  `Batch::new([Run::new("an-id", Change::Errored)])`.

## Static assets

`.assets("public")` on a Worker uploads that directory, relative to the
package, with the Worker. Every file in it is public, and Cloudflare serves
a request for one of them
[without running the Worker](https://developers.cloudflare.com/workers/static-assets/binding/).

- `assets::Directory` also sets how HTML paths are redirected, what a
  request that matches no file gets, and with `worker_first(["/api/*"])`
  the paths that run the Worker first. Rules must start with `/` or `!/`,
  and one must not be an exclusion.
- A path with a part that starts with a dot, and `_headers`, `_redirects`
  or `_worker.js`, are refused when planning.
- The plan shows the directory's digest. A changed file uploads the Worker
  again.
- An `assets::Files` field, bound as `ASSETS`, fetches the files from code.
  A Worker without `.assets()` that has one is refused. `Files::directory`
  serves a directory to a native test: the file at the path, its
  `index.html` for a path that ends in `/`, and a 404 otherwise.
- Local Wrangler gets the directory and its settings.

A `Website` cannot have a `Files` field yet.

## Version metadata

A `version::Metadata` field gives the running version's ID, tag and
creation time, bound as `VERSION`. It reaches nothing. `tag()` is `None`
for a version without a tag; Spelter gives a version none. In local
Wrangler the ID is a new random UUID each time the Worker starts.
`Metadata::new` gives a native test its own values.

## Rate limits

A [rate limit](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/)
is a type that implements `ratelimit::Limit`, with a limit of at least one
call per ten seconds or per minute. A `Limiter<Logins>` field binds it as
`LOGINS`, and `allows(key)` says whether that key may pass now.

- Cloudflare keeps the count [in each location](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/),
  and it lags by seconds, so a burst passes more calls than the limit
  before refusals begin.
- Every Worker of a stage with a `Limiter<Logins>` shares its counts, and
  no other stage does. The namespace Cloudflare counts in is a number from 1
  to 2^31 − 1, hashed from the stack, the stage and the type's full path,
  and the plan shows it. Two types that come to the same number in one
  program are refused.
- `Limiter::memory()` counts in memory for a native test, in windows of the
  period aligned to the clock.

## Feature flags

A flag is a value that someone changes [within seconds](https://developers.cloudflare.com/flagship/concepts/#flag-propagation)
and without a deploy, for everyone, for some countries or for 5% of users:

```rust
use spelter::prelude::*;
use spelter_cloudflare::flags::{App, Flag, Read, Who};
use spelter_cloudflare::worker::{Request, Response, Worker};

declare! {
    pub Flags: App = App::new("Flags");
    pub NewCheckout: Flag<bool, Flags> = |cx: &Scope| Flag::new(cx, "NewCheckout", false);
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(checkout);
}

#[derive(Bindings)]
pub struct ApiDeps {
    new_checkout: Read<NewCheckout>,
}

async fn checkout(deps: &ApiDeps, request: Request) -> Result<Response> {
    let user = request.path().trim_start_matches('/');
    let who = Who::new(user).with("country", "SE");
    Ok(Response::ok(match deps.new_checkout.get(&who).await? {
        true => "the new checkout",
        false => "the old checkout",
    }))
}
```

**The program owns the key, the type and the default.** The switch and the
rules belong to whoever operates the flag, in Cloudflare's dashboard or with
`wrangler flagship`. A deploy leaves them as they are, and drift does not
report them. The two meet when a deploy writes a changed flag: it reads the
rules right before and gives them back, so a rule saved in that same moment
can be lost.

- A flag holds a `bool`, text, a number, or anything JSON writes as an object
  or an array. `.variant("warm", Shade::Red)` names another value for rules to
  serve, and an operator can add more. A value that a rule still serves cannot
  be taken out of the program.
- `Who::new` takes the ID that a share of users is counted by. The same ID
  always gets the same answer. `.with("country", "SE")` says what else rules
  can ask about. A rule about a name that the program never gives matches
  nobody, and nothing says so.
- When Cloudflare does not know a flag yet, for up to 30 seconds after the
  first deploy, or cannot answer, `get` gives the program's default and the
  Worker's log says why. A value that is not the flag's type is an error.
- A Worker that reads one flag can read every flag of that app, and the plan
  says so. Put flags it must not see in another app. In a policy this is
  `.flags "Flags"`.
- A changed key, type or app makes a new flag, and removing a flag or its app
  takes the rules along. The plan says so, and names the flags of the app
  that the program does not declare.
- `cargo spelter dev` gives local Wrangler each flag with its default. Change
  them there in its [local explorer](https://developers.cloudflare.com/workers/local-development/local-explorer/)
  or with `wrangler flagship flags update --local`. In a native test,
  `Read::answering(|who| who.id() == "user-42")` answers.
- An API token needs the permission Flagship Write.

## Analytics

An [Analytics Engine](https://developers.cloudflare.com/analytics/analytics-engine/)
dataset is a type that implements `analytics::Dataset`, naming the type of
its points, which implements `analytics::Point`. A `Write<Hits>` field binds
it as `HITS`, and `write(&point)` sends one point. The point's type fixes
which value goes in which column, as Cloudflare needs.

- The dataset of `Hits` in the stage `prod` of the stack `web` is
  `web_prod_Hits_` and eight hex digits hashed from the stack, the stage and
  the type's name, so no two stages or stacks share one. The plan shows the
  full name. Cloudflare makes it on the first write. Two types named `Hits`
  in one program are refused.
- A point over [Cloudflare's limits](https://developers.cloudflare.com/analytics/analytics-engine/limits/)
  is refused before it is sent: one index of at most 96 bytes, 20 blobs of
  at most 16,000 bytes in all, and 20 doubles. Cloudflare also takes at
  most 250 points per invocation, which is not checked.
- Local Wrangler drops every write. `Write::recording()` keeps them for a
  native test, and `written()` returns them in order.

## Browser

A `browser::Run` field renders a page in [a browser of
Cloudflare's](https://developers.cloudflare.com/browser-rendering/) and
reads it: `markdown`, `content`, `links`, `scrape`, `snapshot`,
`screenshot`, `pdf` and `json`, which reads the page into a type of the
program with an AI model. The
[`browser` module](../crates/spelter-cloudflare/src/browser.rs) has an
example.

- A `Page` is a URL or HTML, with what to wait for, the viewport, headers
  and credentials. `with` sets any other option of Cloudflare's by name.
- Most answers carry the page's own status, title and final URL. A page that
  answers 404 is read like any other, so check `status`.
- A page that fails is an error with Cloudflare's words, such as `DNS
  resolution failed`, and never an empty answer.
- The Worker needs a compatibility date of 2026-03-24 or later, which the
  default is. An earlier one is refused before anything is planned.
- `fetch` sends a request to the binding itself, for a program that drives
  the browser.
- Locally it needs Wrangler 4.162 or later. On first use Wrangler downloads
  a Chrome of its own, about 190 MB, and keeps it in `.wrangler/chrome` of
  your cache directory (`~/.cache`, on macOS `~/Library/Caches`, or
  `XDG_CACHE_HOME`), where it takes about 400 MB. An installed Chrome is not
  used. When Wrangler is too old, or Chrome does not download or start, the
  error says so. A proxy, `NODE_EXTRA_CA_CERTS` and `CHROME_DEVEL_SANDBOX`
  of yours reach it.
- Local Wrangler answers `json` with a placeholder in the shape of the
  schema.
- `Run::answering` answers each action in a native test.

## Images

An `images::Edit` field tells what an image is with `info`, and makes a new
one with `render`: an `Image` holds bytes and what to do to them in order,
which is to resize, rotate or draw another `Image` on top, and an `Output`
holds the format and quality. The answer is bytes and their content type,
and converts into a `Response`. The
[`images` module](../crates/spelter-cloudflare/src/images.rs) has an
example.

- `with` sets any other [parameter](https://developers.cloudflare.com/images/transform-images/transform-via-workers/#fetch-options)
  of Cloudflare's by name, such as `blur`.
- Bytes that are no image are an error. Cloudflare takes [up to 20 MB](https://developers.cloudflare.com/images/optimization/binding/),
  and the Worker holds an image in its 128 MB of memory.
- It reaches no image kept in Cloudflare Images.
- Local Wrangler uses a library of its own, so the bytes differ from
  Cloudflare's. `Edit::answering` answers in a native test.

## Code at run time

A `loader::Load` field runs JavaScript the program receives, in [an isolate
of its own](https://developers.cloudflare.com/dynamic-workers/): a request
in and a response out. `load` runs `Code` for one request. `get` keeps it
under an ID and asks for it only when Cloudflare does not have it. The
[`loader` module](../crates/spelter-cloudflare/src/loader.rs) has an
example.

- The code reaches no network and is given nothing. `allow_network` opens
  the network and `give` hands it one value as `env.NAME`. Cloudflare's own
  default lets loaded code reach whatever the Worker reaches.
- An ID always means the same code. Put a version or a digest in it.
- Code that does not start, or throws, is an error with its message. When
  bringing the code of an ID fails, a request right after it can get the same
  error once more; local Wrangler keeps it until it restarts.
- `module` adds a JavaScript module by a name such as `lib.js`.
- `cpu_ms` and `subrequests` limit each request on Cloudflare. Local
  Wrangler does not enforce them.
- `Load::answering` answers in a native test, given the code and the
  request.

## Media

A `media::Convert` field takes a video and makes [a clip, a frame or the
sound](https://developers.cloudflare.com/stream/transform-videos/bindings/)
of it: `clip` answers an MP4, `frame` a JPEG or a PNG, and `sound` an M4A,
each with its content type. The
[`media` module](../crates/spelter-cloudflare/src/media.rs) has an example.

- A video goes in as bytes or as the body of a request or a response, and
  what is made converts into a `Response`. Both stream through the Worker,
  so its 128 MB of memory do not limit them. `bytes` reads all of what is
  made into memory.
- Cloudflare takes [a video of up to 100 MB and 10 minutes](https://developers.cloudflare.com/stream/transform-videos/#limitations).
- It reaches no video kept in Cloudflare Stream.
- Only Cloudflare converts media. In local development each method fails and
  says so, and `Convert::answering` answers in a native test.

## Tables in D1

`.migrations("migrations")` gives a D1 database its tables, from the SQL files
in that directory of the package:

```rust,ignore
pub Orders: d1::Database = d1::Database::new("Orders").migrations("migrations");
```

Name each file by its number, such as `migrations/0001_orders.sql`. A deploy
runs the files the database has not run, in the order of their numbers, before
it uploads a Worker that has the database. The plan names them:
`Runs the migrations 0002_note.sql, 0003_lines.sql.`

- D1 runs a file whole or not at all, so `BEGIN`, `COMMIT` and `SAVEPOINT` have
  no place in one and are refused in the plan.
- A file that fails stops the deploy before the Worker, with D1's reason. The
  files before it stay, and the error has the command that takes the database
  back to before them. A database made by the same deploy is removed again.
- A file that ran must stay as it is. The plan refuses one that was changed:
  put it back, and add another file for the change. An older program, which
  lacks the last files, still deploys. The plan says that what they did stays.
- A database whose tables a handler made already has them: write `CREATE TABLE
  IF NOT EXISTS` in the first file, and take the statement out of the handler.
- While a deploy runs, the Worker from before it still answers. Add a column in
  one deploy and drop the old one in a later deploy.
- The database keeps the names in the table `d1_migrations`, as
  [Wrangler](https://developers.cloudflare.com/d1/reference/migrations/) does.
  A file Wrangler ran does not run again. What each file was when it ran is in
  the table `spelter_migrations`. Two branches that each add a file
  both get theirs run, whichever is merged first.
- `cargo spelter dev` runs them on the local database before the Worker
  answers, and a new file while the session runs.
- In a native test, `d1::Sql::migrated()` is a database in memory on which they
  ran, so a wrong statement fails `cargo test`.

## Databases through Hyperdrive

A `hyperdrive::Config` names a Postgres database by its origin and a
password, which is a secret input: never in a plan or state, and never
returned by Cloudflare. Cloudflare connects to the database when a
configuration is made or changed, so the origin must be reachable from the
internet then; when it cannot, or the database refuses the user and
password, Spelter says which, from [Cloudflare's error codes](https://developers.cloudflare.com/hyperdrive/observability/troubleshooting/).
Hyperdrive accepts a database whose certificate comes from its provider's
own authority, as Amazon RDS's does, without being told about it. A
changed password, host, caching or name is sent in place.

A Worker reaches the database through a `hyperdrive::Postgres<H>` field,
with the crate's `postgres` feature. `connect()` returns a
`tokio_postgres::Client` over TLS whose connection runs beside the
handler; a database that declines TLS is refused. When the connection
ends, the next query fails with "connection closed", and why is in the
Worker's log.

In local development a Worker connects to the declared origin directly,
without TLS, so a local stage declares its own database. Local Wrangler
reads the connection only from the directory it serves from, so Spelter
writes every Hyperdrive binding of the stage into each of its Workers'
`.env`, which only its owner can read, as it can the directory Spelter
keeps the connections in. Two Workers that use one binding name for
different configurations are refused, and so is a host that is not a host
name or address. A `.env` holding lines Spelter did not write is left as
it is, and Spelter says it is in the way.

A database on a private network has a section [below](#a-private-database).

## Private services

A Worker can reach an HTTP service on a network of your own, such as an
office or a VPC of another cloud, without that service being on the
internet. A [tunnel](https://developers.cloudflare.com/workers-vpc/configuration/tunnel/)
joins the network to Cloudflare, a `private::Service` names one service
in it, and a Worker with a `private::Client` field reaches that service and
nothing else there:

```rust
use spelter::prelude::*;
use spelter_cloudflare::private::{Client, Service};
use spelter_cloudflare::tunnel::Tunnel;
use spelter_cloudflare::worker::{Request, Response, Worker};

declare! {
    pub Office: Tunnel = Tunnel::new("Office").name("office");
    pub Wiki: Service = |cx: &Scope| {
        Service::http("Wiki", "wiki.internal", &cx.resolve::<Office>().id).port(8080)
    };
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(read);
}

#[derive(Bindings)]
pub struct ApiDeps {
    wiki: Client<Wiki>,
}

async fn read(deps: &ApiDeps, request: Request) -> Result<Response> {
    let page = format!("/pages{}", request.path());
    deps.wiki.fetch(Request::get(&page)).await
}
```

The plan says that `Api` may send requests to `Wiki`, and a
[policy](../crates/spelter-engine/proof/README.md) can hold it to that:

```lean
theorem only_the_api_reaches_the_wiki :
    stack.binders (.privateService "Wiki") = ["Api"] := by decide
```

Something in the network has to run the tunnel's connector, `cloudflared`.
After the first deploy, run this on a machine there:

```sh
wrangler tunnel run office
```

It signs in with your Wrangler login. A machine that should keep it running
gets the tunnel's token instead, the tunnel's secret output. Tunnel names
are unique in an account, so another stage needs another name. Until a
connector runs, a request fails as not ready and says to start one. It
has to be [version 2025.7.0 or later and use QUIC](https://developers.cloudflare.com/workers-vpc/configuration/tunnel/#create-and-run-tunnel-cloudflared),
or the service's host name is not found.

- `fetch` takes a path. Cloudflare sends every request to the declared
  service, whatever host its URL names, so a URL with another host is an
  error. A redirect comes back as the response.
- `Service::https` checks the service's certificate. For one from an
  authority of your own, declare it as an `mtls::Certificate` with
  `.ca(true)` and give its ID to `.authority()`. `.verify()` checks less.
- A changed host, port or tunnel is sent in place, and the Worker's binding
  stays.
- Cloudflare deletes a service that a Worker still uses, and a tunnel that
  still has services, without a word. Spelter removes the binding first,
  then the service, then the tunnel, and refuses to remove a tunnel that a
  service outside the program still uses. Which Workers use a service
  Cloudflare does not say, so the plan reminds you of those outside the
  program.
- Stop `cloudflared` before you remove its tunnel. Cloudflare does not delete
  a tunnel whose connector still runs. The deploy then says so, with the
  Worker and the services already removed, and the next one finishes.
- In local development a request goes out from your machine and not through
  the tunnel. Join that network, or declare another host for the local
  stage. In a native test `Client::answering` answers.
- An API token needs the permission Connectivity Directory Admin.
- Cloudflare calls these [VPC services](https://developers.cloudflare.com/workers-vpc/)
  and has them in beta. Whole networks and raw TCP from a Worker are not
  supported here.

### A private database

Hyperdrive reaches a Postgres database through a tunnel in the same way. The
database is a `private::Postgres`, and `Origin::private` takes it with the
database's name and user:

```rust
use spelter::prelude::*;
use spelter_cloudflare::hyperdrive::{Config, Origin};
use spelter_cloudflare::private::Postgres;
use spelter_cloudflare::tunnel::Tunnel;

spelter::secret! {
    pub DbPassword = "NOTES_DB_PASSWORD";
}

declare! {
    pub Office: Tunnel = Tunnel::new("Office").name("office");
    pub Db: Postgres = |cx: &Scope| {
        Postgres::new("Db", "db.internal", &cx.resolve::<Office>().id)
    };
    pub Notes: Config = |cx: &Scope| {
        Config::new("Notes", Origin::private(&cx.resolve::<Db>(), "notes", "app"), DbPassword)
    };
}
```

A Worker then has a [`hyperdrive::Postgres<Notes>`](#databases-through-hyperdrive)
field, as with a public one.

Hyperdrive connects to the database when the configuration is made, so the
first deploy makes the tunnel and stops there, saying that nothing connects
it. Start the connector and deploy again: that goes on from where it stopped
and makes nothing twice. The database has to offer TLS with a certificate
for its host. For one from an authority of your own, use `.authority()` as
above.

In local development the Worker connects to the declared host itself, as to
any other database.

## AWS from a Worker

A Worker can hold the same S3, SQS and Lambda fields as a
[Lambda function](aws.md), without a key. Enable the feature `cloudflare` on
`spelter-aws`. S3 needs no other, SQS needs `sqs` too, and `lambda::Invoke`
needs `invoke`. It can also [ask a model](aws.md#asking-a-model) on Amazon
Bedrock. This one takes `features = ["cloudflare", "sqs"]`:

```rust
use spelter::prelude::*;
use spelter_aws::{s3, sqs};
use spelter_cloudflare::worker::{Request, Response, Worker};

declare! {
    pub Photos: s3::Bucket = s3::Bucket::new("Photos");
    pub Uploaded: sqs::Queue<String> = sqs::Queue::new("Uploaded");
    pub Api: Worker<ApiDeps> = Worker::new("Api").handler(save);
}

#[derive(Bindings)]
pub struct ApiDeps {
    photos: s3::PutObject<Photos>,
    uploaded: sqs::Send<Uploaded>,
}

async fn save(deps: &ApiDeps, request: Request) -> Result<Response> {
    let key = request.path().trim_start_matches('/').to_owned();
    let photo = request.into_inner().into_body().bytes().await?;
    deps.photos.put(&key, photo.to_vec()).await?;
    deps.uploaded.send(&key).await?;
    Ok(Response::ok("saved"))
}
```

Cloudflare signs each request [as the Worker itself](https://developers.cloudflare.com/workers/configuration/federated-credentials/),
and AWS lets it take a role that no other Worker can. The deploy makes, beside
`Api` and before its code:

- `ApiIdentity`: the Worker without code, for its ID.
- `ApiIssuer`: Cloudflare as an identity provider in the AWS account. Every
  stage and stack shares it, so it stays when a stage is destroyed, and the
  plan that makes it says how to remove it by hand.
- `ApiRole`: the role, which trusts that one ID. A Worker made again has
  another ID and gets another role.
- One policy per field, such as `ApiPutObjectPhotos`, with what a Lambda
  function's role gets for the same field. A changed field has its new policy
  before the new code runs and loses the old one after.

A [policy file](../crates/spelter-engine/proof/README.md) reads those policies
and can hold the Worker to them:

```lean
theorem only_the_api_writes_photos :
    stack.holders .putObject (.objects "Photos") = ["Api"] := by decide
```

- The deployer needs the [IAM permissions](aws.md#what-gets-deployed) that a
  function's role takes, without `PassRole`, and
  `GetOpenIDConnectProvider` and `CreateOpenIDConnectProvider`.
- A policy that somebody [adds to the role by hand](aws.md#what-somebody-added-to-a-role-by-hand)
  is named in every plan and never removed.
- The first deploy of a Worker with such a field cannot be a saved plan,
  because the role waits for the Worker's ID. Deploy once without `--out`.
- Local development refuses the field, because Cloudflare signs only for a
  deployed Worker. In a native test each field has its form in memory, such
  as `s3::PutObject::memory`.
- A key with a part that is only `.` or `..` between slashes is refused. A URL
  drops such a part, and the request would reach another object.
- Cloudflare unpacks an object that is stored with a `Content-Encoding` it
  knows, such as `gzip`. On Lambda the bytes arrive as they are stored.
- Cloudflare does not sign for AWS in China or for GovCloud.
- The variables `AWS_REGION` and one per field, such as `PHOTOS_BUCKET`, tell
  the code where to go. They are public.
- IAM allows a role 10,240 characters of policies in all. A deploy that needs
  more stops before the upload and says what to do.

## Account configuration

Some of what an account keeps is configuration:
`secrets_store::Store`, `secrets_store::ManagedSecret`, `turnstile::Widget`,
`mtls::Certificate`, `hyperdrive::Config`, `tunnel::Tunnel`,
`tunnel::Ingress`, `private::Service`, `private::Postgres` and
`flags::App`. Each is a typed resource like the others.

- Spelter knows an object by the ID Cloudflare gave it, read directly.
  After a deploy that lost Cloudflare's reply it knows one by the name it
  generated for the instance. An object under a name fixed by hand, with
  no record, is refused until `--adopt`, and an object in place of the
  recorded one is never written or deleted as this stack's.
- Adopting an object whose fields Cloudflare cannot change differ from the
  declaration is refused, naming the field and both values.
- What Cloudflare cannot change in place, a plan replaces. Under a name
  fixed by hand the old object is deleted before the new one is made, and
  the plan says so.
- A plan that repairs drift says which fields Cloudflare holds differently
  and what the deploy sets, and every difference counts, down to a space;
  only a certificate's PEM and a secret's comment are compared without
  their surrounding whitespace. A field the program stops declaring is set
  to what Cloudflare gives it when left out, or cleared; where Cloudflare
  can do neither, as with a Hyperdrive connection limit, the plan refuses
  and asks for a value. A field it never declared is Cloudflare's to choose.
- An account has one Secrets Store, shared by every stack and stage.
  Look it up by name with `cx.lookup`; one stack may declare and own it.
  Looking one up by another name is refused at plan, and declaring one
  while the account has a store is refused at its create, before it is
  sent. Both name that store and say how to look it up or adopt it.
  Replacing it deletes the old store first.
- A store that holds secrets is not removed: the plan is refused before
  anything is deleted, naming each secret. Remove them or keep the store.
- An mTLS certificate's private key is a secret input: never in a plan or
  state, and never returned by Cloudflare. A changed or removed key alone
  is refused, since Cloudflare cannot change a certificate in place; change
  the certificate with it.
- A Worker presents a certificate through an `mtls::Client<Origin>` field,
  bound as `ORIGIN`, whose `fetch` sends only https requests and follows no
  redirect, so the certificate reaches no host the program did not name. A
  certificate declared with `.ca(true)` cannot be presented and is refused. A
  changed certificate is replaced under a new ID, and the same deploy moves
  the binding to it. Under a name fixed by hand it cannot be: Cloudflare
  keeps names unique and deletes no certificate a Worker uses, so the plan
  refuses before any write, and a new name in the same deploy makes the new
  certificate first. For a short while after a binding moves, Cloudflare
  can still call the old certificate in use, so its delete is tried again
  for about half a minute before the deploy stops and says why. Local Wrangler cannot present a certificate, so
  `cargo spelter dev` names each such binding, and a request through one
  fails there and says why.
- A delete Cloudflare refuses counts as done only when a read of the
  object then finds it gone: a 404, or what that kind answers instead, such
  as 400 with code 1472 for an mTLS certificate. After a delete it accepts,
  Spelter reads the object until it is gone and reports it not ready after
  a minute.
- A read Cloudflare answers in a way Spelter does not know changes and
  forgets nothing. To let the stage move on, declare the object with
  `.retain()` and deploy: Spelter forgets it without deleting it.
- Local development keeps a stand-in record, with an ID made locally.
- A tunnel's token is read from Cloudflare and kept as private state,
  never in a plan; it is a secret output for whatever runs `cloudflared`.
  A deleted tunnel, which Cloudflare still reads with `deleted_at` set,
  counts as gone. Its `Ingress` is put whole, ends with a rule for any
  request no other matches, and when removed is put back to that rule
  alone. Routes someone else put on a tunnel are taken only with
  `--adopt`. A tunnel that reads its routes from a file beside
  `cloudflared` is not adopted: Cloudflare cannot change where they are
  kept. A published hostname also needs a CNAME to the tunnel in a zone on
  the same account, which Spelter does not declare. In local development a
  tunnel is a stand-in whose token `cloudflared` cannot run with.
- A Turnstile widget's secret is kept as private state, never in a plan.
  Drift on it is repaired with `deploy --force`. In local development the
  widget is Cloudflare's [test widget that always passes](https://developers.cloudflare.com/turnstile/troubleshooting/testing/).

## Variables and secrets

Variables are public `plain_text`: anyone with settings access can read
them. Secrets travel as `secret_text` in the upload. The plan,
permissions, state and upload annotation name the binding without the
value. Rotation triggers an upload. Cloudflare keeps a Worker's earlier
secrets across uploads, so after each one Spelter deletes every secret the
program does not declare. A `WorkerScript` declares none and keeps the
secrets set outside Spelter.

In local development the secret is in a `.dev.vars` file beside the
Worker's generated configuration, where
[local Wrangler reads secrets](https://developers.cloudflare.com/workers/configuration/secrets/#local-development-with-secrets):

- Only its owner can read it, and the configuration holds no secret.
- Its second line is random, so the digest state keeps says nothing about
  the secret without the file.
- It goes when the Worker stops declaring a secret or is deleted, and so
  does one a crashed write left.
- A secret holding a carriage return is refused for local development:
  Wrangler's `.dev.vars` parser turns `\r` and `\r\n` into `\n` everywhere,
  so the Worker could not get the value as it is.

Binding, variable and secret names cannot collide or start with
`SPELTER_`. Different sources conflict even for equal deployed values.
Equal held secrets share a binding. Use JavaScript identifiers, and for
Wrangler keep secret names to ASCII letters, digits and underscores.
Website releases cannot carry secrets.

A Secrets Store secret is either kept by the program or looked up.

- A `secrets_store::ManagedSecret` takes its value from a secret the
  program declares, never in a plan or state. A new value updates it in
  place, and so does adopting one made by hand. Its name is generated per
  stage unless fixed by hand, and is unique in its store. It is readable
  by Workers unless `scopes` says otherwise. When its store is gone, so is
  the secret: a store deleted and made again by its owner gets the secret
  anew.
- Each create or update waits up to a minute for Cloudflare to report the
  secret active, which takes it about ten seconds. When the deploy tries
  again, it waits for the secret it wrote and sends nothing twice. A
  deploy that starts after one stopped waits for it too, and sends its
  value again, having no record that it was sent.
- A `secrets_store::Secret` made outside Spelter is declared with
  `cx.lookup`.

A Worker reads either through `secrets_store::Read<S>`, whose `get()` asks
Cloudflare for the value at run time. There is no memory client.

In local development a Worker reads a managed secret's declared value.
Spelter keeps the value in a file only its owner can read, and `dev` puts
it in local Wrangler's Secrets Store, which keeps it unencrypted in its
local data directory; Spelter closes that directory to everyone but its
owner. A value with a line break is refused, since local
Wrangler takes a value only up to the first. A looked-up secret cannot be
read locally.

## Local development

- Wrangler keeps data under a local name and identifier for each KV
  namespace, D1 database, R2 bucket or queue. A declared secret is in a
  `.dev.vars` file beside the Worker's configuration, and a managed
  Secrets Store secret in local Wrangler's Secrets Store.
- Workers AI, AI Search and Vectorize answer from
  [recorded calls](workers-ai.md#local-fixture-format).
- [Browser](#browser) needs Wrangler 4.162 or later.
- Media Transformations run only on Cloudflare. A call fails and says so.
- A [private service](#private-services) is asked from your machine, not
  through its tunnel.
- Wrangler serves the Worker named after `dev`, else a public one, on the
  port. The others are reached through their service bindings.
- No credentials, account, application `wrangler.toml` or `.dev.vars` are
  needed.
- Wrangler runs workflows itself.

Wrangler reloads once the native and Wasm builds succeed and the source
still matches. Fixture-only edits reuse the last successful builds when
available.

Schedules do not run by themselves in local Wrangler, and Wrangler's own
advice reaches only the first Worker of a session. When it is ready, `dev`
prints one command per schedule that runs it in the right Worker through
Wrangler's local explorer. Copy the printed command for your Worker and
port.

`cargo spelter doctor` in a Worker project checks the wasm32 target, Node
and Wrangler.

## Wasm build constraints

The two builds of one program can disagree, for example through
`#[cfg(target_arch = "wasm32")]` on a field. Each Worker checks the built
module against what the deployer declared before anything is uploaded or
served. A module built with the deployer inside is refused. Everything the
program links must build for `wasm32-unknown-unknown`; when a dependency
does not, the build names it.

One program can declare Lambda functions and Workers together. The Worker's
module then holds the names of the functions and nothing of their handlers,
the AWS SDK or the Lambda runtime.

- A Lambda handler is still compiled for the Worker's target. What
  `spelter_aws` gives it is there: the bindings, `lambda::Request` with its
  parameters, `lambda::context` and `sqs::Batch`. Another crate that only
  builds for Lambda, such as an SDK client of your own, needs
  `#[cfg(not(target_arch = "wasm32"))]` on the code that names it, and its
  dependency under the same `cfg` in `Cargo.toml`.
- `cargo spelter dev` runs a program of one cloud. Test the handlers of a
  program with both in native tests.

Cargo takes compiler flags from one place. Spelter passes its flag for the
`wasm32-unknown-unknown` target, so flags under
`[target.wasm32-unknown-unknown]` or a matching `[target.'cfg(...)']` in a
Cargo config, and `RUSTFLAGS`, reach the module's build with it. Flags
under `[build] rustflags` do not: put what the Worker needs under the
target.

The stack program also runs when a Worker starts, to find its handlers, so
its body should only declare. A program that reads a file or calls a
service in its body fails there, and the error says so.

## Deploying

`cargo spelter deploy` creates the resources through Cloudflare's REST API,
named from the stack, stage and ID unless a name is given, and uploads each
Worker: the module, its bindings, the plain bindings that say which Worker
it is and which handler each consumed queue's batches go to, its cron
schedules and, with `.public()`, its `workers.dev` route. Queue consumers
are resources of their own, declared beside their Worker.

A Worker is private by default. If someone enables its `workers.dev` route
outside Spelter, `drift` reports the change.

`.domain("api.example.com")` routes any hostname in an active zone of the
account, not only the apex. The domain is a resource of its own that
follows its Worker. A deploy finishes once Cloudflare has attached the
domain. Cloudflare issues its certificate after that, usually within
minutes, and HTTPS answers once it has. The deploy does not wait, because
the domains API reports no certificate status and reading one would need a
token that can read the zone's certificates.

A plan says what a replacement or deletion deletes with the object: every
key and value of a KV namespace, every table and row of a D1 database,
every vector of a Vectorize index, every message a queue has not
delivered. It says nothing for an R2 bucket: Cloudflare refuses to delete a
bucket that holds an object and Spelter never empties one, so such a
deletion fails and the objects stay.

Spelter signs in with `CLOUDFLARE_API_TOKEN` or the Wrangler login, as
[Check a token](#check-a-token) says. The account is the one the program
names with `Cloudflare::default().account(id)` in `Stack::provide`, else
`CLOUDFLARE_ACCOUNT_ID`, else the one account the sign-in reaches, which a
line names. A sign-in that reaches several accounts is refused with their
names and IDs until one is chosen.

### Ownership of resources without tags

KV namespaces, queues, R2 buckets, D1 databases and Vectorize indexes carry
no tags, so ownership follows from state and the name, and nothing is kept
anywhere else.

- An object state recorded is known by its ID, or, for R2 and Vectorize,
  which have none, by its name and the time Cloudflare created it. When
  someone deletes this stack's object and makes another under its name,
  the plan refuses to change it until `--adopt` takes it over, and a
  removal or destroy forgets the resource and leaves that object in place,
  whether the name was generated or fixed by hand.
- An adoption checks the identity seen in the plan again before the write.
- When state has no record, as after a create whose reply was lost, a
  generated name decides. It ends in the suffix of the instance the engine
  chose when it planned the create, and the engine records that instance
  before asking for the object, so an object found under exactly that name
  is this resource's.
- A create under a name fixed by hand whose reply was lost cannot be told
  from someone else's object of that name, so the next deploy refuses it
  and says to run it again with `--adopt`.
- A resource records its account, and one deployed in another account is
  refused rather than left behind.

### Worker tags

Worker scripts carry the owner tag `spelter-owner-<instance>` and the marks
every object Spelter can mark carries: `spelter-stack-<stack>`,
`spelter-stage-<stage>` and `spelter-id-<id>`. A program adds no tags of
its own.

- Every write keeps the tags a Worker carries without those prefixes and
  writes the four beside them. Cloudflare allows ten, so a write refuses a
  Worker that carries more than six others and says how many to remove.
- A tag holds at most 1024 bytes, so a plan refuses a Worker whose stack
  name, stage name or ID would make a longer one.
- A Worker deployed before Workers carried all four has only its owner
  tag. `cargo spelter deploy` gives it the rest: the plan shows an update
  that writes its stack, stage and ID tags, and if its code did not change
  the deploy writes only its tags. A Website's Worker gets its tags with its
  next upload, which its plan shows as an update.
- A Worker whose only Spelter tag is its owner tag, such as a Website's
  Worker before that upload or one kept on removal before the marks, which
  no deploy updates, is judged as before: it is this stack and stage's when
  its `SPELTER_STAGE` binding names this stage and its script name is the
  one this stack gives its `SPELTER_FUNCTION` and owner.

### Domains, scripts and consumers

A domain is this stack's when it is the one recorded for it, or when it
routes to the script its declaration names and that script carries the
owner tag of a Worker this stage holds.

- A domain that routes to a Worker with a Spelter tag is never taken, with
  `--adopt` or without, unless that Worker is this stack and stage's: its
  tags mark it so, each once, even if renamed or kept on removal, or it is
  one from before the marks that is judged so. Such a domain, or one
  routing to a Worker made by hand, is taken only with `--adopt`.
- A plan refuses to adopt a foreign `Worker`, `WorkerScript` or
  `CustomDomain`. Choose another script name or hostname, or have the owner
  remove the existing script or binding first.
- A Worker's `.adopt()` can still take over a queue consumer that delivers
  to a Worker Spelter did not make, or to none. A consumer that delivers to
  another Worker Spelter made, for this stack or any other, is never taken.

A queue consumer is known by its recorded consumer ID:

- If someone replaces it, even with one delivering to the same script, the
  plan says its recorded consumer is gone and needs `--adopt` to take the
  replacement over.
- A replacement delivering to another Worker Spelter made, known by its
  tags, is never taken, with `--adopt` or without. When that Worker is this
  stack and stage's, the plan names it by ID and says what to write to move
  the queue.
- Deleting the old consumer leaves the replacement in place.
- Before deleting a Worker, the plan checks the
  [account’s queues](https://developers.cloudflare.com/api/queues/methods/list/)
  for consumers still delivering to it. If the plan leaves one in place, it
  names the queue and consumer and refuses before the first deletion. Move
  or remove that consumer first, or keep the Worker.

Compatibility risk remains in deprecated script upload and subdomain
endpoints. See the [provider](../crates/spelter-cloudflare/src/remote/worker.rs).

## Check a token

Run `cargo spelter auth status cloudflare` in a project linking the
provider. It says how Spelter signs in, `wrangler login` or `token:<id>`
for a token from `CLOUDFLARE_API_TOKEN`, and which account,
`cloudflare:<id>`. The token's ID comes from Cloudflare's check for an
[account-owned token](https://developers.cloudflare.com/fundamentals/api/get-started/account-owned-tokens/)
or a user token; a token that check does not know, such as a Wrangler
login's, shows as `token in CLOUDFLARE_API_TOKEN`. It exits 0 exactly when
the sign-in reaches that account, and otherwise says what is missing. A
successful check says nothing about a specific
zone or Worker. The check sees only the environment, so an account named
in the program with `.account(id)` needs `CLOUDFLARE_ACCOUNT_ID` here when
the sign-in reaches several. `Cloudflare::with_token_env("SITE_TOKEN")`
gives a named client that reads only that variable.

Without `CLOUDFLARE_API_TOKEN`, Spelter signs in with the Wrangler login,
which it asks [`wrangler auth token`](https://developers.cloudflare.com/workers/wrangler/commands/general/)
for, in Wrangler 4.57.0 or later, and says so in one line. Wrangler gets
only what it needs from the environment: the settings a sign-in tool reads
and the proxy settings, not the application's secrets. Wrangler renews
an expired login when asked, so when Cloudflare answers a call with 401,
or 403 with code 10000, Spelter asks once more and tries that call again.
Spelter keeps the token only in memory. A token in the
environment always wins, and `Cloudflare::with_token_env` never uses the
login. A Wrangler login does not cover every product: a call Cloudflare
refuses with 403 says that the sign-in may lack the permission, or may not
reach the account the call names, and that an API token with the
permission is the way on. The provider, a `Website` and its D1 state share this
sign-in. The GitHub publisher reads only `CLOUDFLARE_API_TOKEN`, and the
state Worker is deployed with Wrangler's own sign-in. Pass each permission
with `--scope` to `cargo spelter auth login cloudflare`. Spelter refuses an empty list
because [Wrangler requests every scope by default](https://developers.cloudflare.com/workers/wrangler/commands/general/).

## Logs

`spelter_cloudflare::log!("{key} changed")` writes a line to the Worker's
log on Cloudflare and in Wrangler, and to standard error in a native test.
`println!` writes nowhere in a Worker.

`.logs(true)` on a Worker enables persistent application logs and leaves
invocation logging off. Keep secrets and personal data out of log messages.

## Not yet verified on Cloudflare

Remote provisioning of KV, R2, D1, queues and Vectorize, Worker uploads,
domains and consumers has [simulator coverage](../crates/spelter-cloudflare/src/remote/simulator.rs).
Earlier live Website deployments do not validate these paths. Use a
dedicated account and a narrowly scoped token for live tests.

On 2026-12-19 [Edge Notes](../examples/edge/src/lib.rs) without its bucket
ran on a real account: service calls, queue delivery into D1, an empty
replan, clean drift and teardown; a secret installed, redacted, rotated
and refused when wrong; a secret and a `workers.dev` route added outside,
reported by `drift` and removed by `deploy --force`; a destroy refused
while an outside queue delivered to the Worker. These still need
verification:

- R2 in any form, Vectorize, domains and certificate timing.
- KV and queue pagination, D1 replication on list versus get, empty
  delete responses and second consumers.
- Deletion of Workers in use by domains or service bindings, forced
  deletion and old endpoint annotations.
- Hibernating WebSockets of a Durable Object through Wasm.
- Containers deployed by Spelter. The requests it makes were tried one by
  one on 2026-12-22, and the image and the runtime only in local Wrangler.
- Persisted application versus invocation logs, AI decisions, Search
  response shapes, Vectorize mutations and delayed metadata indexing.

The [parity test](../crates/spelter-cloudflare/parity/tests/differential.rs)
compares the forms in memory with local Wrangler 4.176. These observations
still need checking on Cloudflare:

- Wrangler accepts four 64,001-byte messages in a batch; memory rejects
  those 256,004 bytes under the [decimal KB limit](https://developers.cloudflare.com/queues/platform/limits/).
  Wrangler accepts a single message of exactly 128,000 bytes and a batch
  of exactly 256,000 bytes, reports `Unknown Internal Error (15000)` on
  larger sends and rejects an empty batch. Check how much of the
  per-message limit production uses for metadata near the 127,900-byte
  cutoff.
- The local consumer receives first attempts in send order. Cloudflare
  [only promises best-effort ordering](https://developers.cloudflare.com/queues/configuration/javascript-apis/).
- KV applies its key byte limit to a list prefix but accepts empty and dot
  prefixes. R2 accepts empty and dot keys and a prefix longer than its key
  limit.
- Wrangler accepts two 1,000,000-byte BLOBs in one row. The encoded row
  includes a header, so memory refuses it. Verify all four
  [D1 limits](https://developers.cloudflare.com/d1/platform/limits/) in
  production, including the boundary and the refusal text.
- Local Wrangler served bindings named `$KV` and `東京`; verify those names
  in production. The deployer uses [Unicode XID](https://www.unicode.org/reports/tr31/)
  plus JavaScript's extra characters, and can refuse a few JavaScript ID
  characters whose normalization breaks identifier syntax.
- D1 stores bound whole numbers as `REAL` without column affinity.
  [Its type table](https://developers.cloudflare.com/d1/worker-api/#type-conversion)
  allows `REAL` or `INTEGER`. Also check multi-statement rollback, offsets
  after a semicolon, duplicate column names and exact refusal text.
- A service binding returns a plain 500 for a failed handler. Check the
  response body and headers as well as the status.
- Uploading the assets of a new Worker. Spelter makes the Worker, tagged,
  before the upload session, which made a `WorkerScript` untagged when
  seen on 2026-12-19.
- The range of rate limit namespaces Cloudflare accepts. Spelter's are
  below 2^31.
- Which dataset names Cloudflare accepts, and whether its 16 KB of blobs is
  16,000 or 16,384 bytes. Spelter refuses more than 16,000.
- Local Wrangler gives version metadata an empty tag. Check what Cloudflare
  gives a version uploaded without one.
- Workflows: retries and a step refused with `NonRetryableError` on
  Cloudflare, which local Wrangler passes; and the instance counts a
  removal reads past 100 instances.
- A workflow removed and made again under the same name may not list or
  reach its new instances for a while: they can start and then be neither
  listed nor read, which also hides them from a removal. Until this is
  understood, give a workflow that comes back another `NAME`.

## Website compatibility

Existing `Website` apps keep the `Site` Worker and production `Apex`
domain, and support variables and Workers AI. The
[protected publisher](../crates/spelter-cloudflare/proof) accepts only
public variables. Its record comparison catches mismatched builds, but a
hostile build can change the Wasm and every accompanying record together,
so only the locked policy restricts the production update. Use a separate
reviewed deployment for provisioning, domain or binding changes.

`Website` keeps `.preview_stages(subdomain)`, `.logs`, `.assets`,
`.browser`, limits and [shared D1 state](../state-worker). In
`cargo spelter dev` it runs its Worker like any other. New programs declare
Workers in a stack. Compare live code and assets with
[scripts/verify-worker](../scripts/verify-worker).

Public stage URLs need an explicit account subdomain; review that access
separately. Withdraw a public preview before deploying private changes and
destroy the preview stage when finished. Spelter has no hosted preview
scheduler.
