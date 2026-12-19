# Rust on AWS

Run the following examples from the repository root. Start locally with [AWS Emulator](https://docs.aws.amazon.com/emulator/latest/userguide/getting-started-linux.html). Live deployments use the AWS SDK credential chain.

## Notes

The [Notes API](../examples/notes/src/lib.rs) reads and writes objects. Its handler receives these bindings. The example uses a disposable bucket with `force_destroy(true)`.

```rust
use spelter::prelude::*;
use spelter_aws::{lambda, s3};

spelter::declare! {
    /// Where notes are stored.
    pub Notes: s3::Bucket = s3::Bucket::new("Notes").force_destroy(true);
}

spelter::secret! {
    /// Whoever sends this token may write notes.
    pub WriteToken = "NOTES_WRITE_TOKEN";
}

vars! {
    /// The longest note the API keeps, in bytes.
    pub MaxNoteBytes: usize = 4096;
}

/// What the handler is given. The provider also lets the function write
/// to its own log group, and no other.
#[derive(Bindings)]
pub struct ApiDeps {
    read: s3::GetObject<Notes>,
    write: s3::PutObject<Notes>,
    max_note_bytes: Var<MaxNoteBytes>,
    token: SecretValue<WriteToken>,
}

spelter::declare! {
    /// The HTTP API in front of the bucket.
    pub Api: lambda::Function<ApiDeps, lambda::Request> = api();
}

pub fn api() -> lambda::Function<ApiDeps, lambda::Request> {
    lambda::Function::new("Api").handler(serve).url(true)
}

async fn serve(deps: &ApiDeps, request: lambda::Request) -> Result<lambda::Response<lambda::Body>> {
    // ...
}
```

A declared resource takes the bare name, `Api`; the struct of what its
handler is given is `ApiDeps`; the handler's first parameter is `deps`. A
handler returns `spelter::Result`, as on every host. [Edge Notes](cloudflare.md)
is the same program on Workers.

### Variables and secrets

A variable is declared once with `vars!` and read through a `Var<V>`
field; a secret is declared once with `spelter::secret!` and read through a
`SecretValue<S>` field. Code never calls `std::env::var` for either.

- A function gets a variable as an environment variable named after its
  declaration, `MAX_NOTE_BYTES` for `MaxNoteBytes`. The plan and the
  permission report show its value, and a new value is an update of the
  function. When the program runs, Spelter refuses a name
  [Lambda reserves](https://docs.aws.amazon.com/lambda/latest/dg/configuration-envvars.html#configuration-envvars-runtime),
  such as `AWS_REGION` or `_HANDLER` (the names, not their prefixes:
  AWS lets a function set `AWS_XRAY_CONTEXT_MISSING`), a name that starts
  with `SPELTER_`, and names outside Lambda’s rules. Use at least two ASCII
  characters. Start with a letter and use only letters, digits and
  underscores. A declared variable
  cannot take a [runtime setting](../crates/spelter-aws/src/lambda/function.rs)
  such as `RUST_LOG`, `LD_PRELOAD`, `AWS_PROFILE` or `HTTPS_PROXY`.
  Use `Function::env` to configure the runtime intentionally. Other names
  such as `AWS_REGION_HINT` are available to the program.
  [Lambda’s 4 KB limit](https://docs.aws.amazon.com/lambda/latest/dg/troubleshooting-deployment.html)
  applies to the variables as a JSON object, including quotes, escapes and
  punctuation. Planning counts the bytes of that object, including the
  function ID, stage, binding values and any secret parameter name. It
  allows one digit for the parameter version. Deploy checks again with
  the actual version number and any values the plan could not predict.
  A variable grants the function nothing, and the Lean policy reads it
  that way.
- A secret is read from the deployer's environment or `.env` when the stack
  is deployed. It goes into an encrypted Parameter Store parameter, which
  the role may read and the function reads once per cold start; see
  [What gets deployed](#what-gets-deployed). A new value is an update that
  the plan shows as "is given a different secret", never with the value.
- `lambda::Function::env` stays for a library that reads its own
  environment variable, such as `RUST_LOG` or an `AWS_XRAY_` setting. It
  takes any name Lambda takes and does not reserve. Spelter refuses a name
  that `.env` sets and a variable also uses.

### Testing handlers

Every capability has a form in memory with the `testing` feature, under
the names Workers uses, so a handler runs in an ordinary native test:

```toml
[dev-dependencies]
spelter-aws = { version = "0.1", features = ["testing"] }
tokio = { version = "1", features = ["macros", "rt"] }
```

| Field | In memory |
| --- | --- |
| `s3::GetObject<B>`, `GetObjectVersion<B>`, `PutObject<B>`, `DeleteObject<B>`, `ListObjects<B>` | `memory(&bucket)`, on one `s3::Memory` bucket: `Memory::new()` for a bucket without versioning, as a new one is, and `Memory::versioned()` for one declared with `.versioning(true)` |
| `sqs::Send<Q>` | `memory()`, read back with `sent()` |
| `lambda::Invoke<F>` | `answering(f)`, which can call the target's own handler |
| `Var<V>` | `Var::new(value)`, no feature needed |
| `SecretValue<S>` | `SecretValue::new(value)`, no feature needed |

What a form in memory answers is what the service answers: S3's ETags,
ranges, conditions, versions, delete markers, key limits and error codes;
SQS's message IDs, 1 MiB limit and the characters it carries; Lambda's
6 MB limits and the error a caller of a failed handler is told. The
[differential test](../examples/jobs/tests/differential.rs) is the
definition: it makes each call on the list against the emulator through
the live capability and against the form in memory, and the answers must
be the same. `scripts/check aws` runs it. Where AWS's documentation says
otherwise than the emulator, the form in memory follows the
documentation, and the case is listed under
[Not yet verified on AWS](#not-yet-verified-on-aws).

```rust
let notes = s3::Memory::new();
let deps = ApiDeps {
    read: s3::GetObject::memory(&notes),
    write: s3::PutObject::memory(&notes),
    max_note_bytes: Var::new(8),
    token: SecretValue::new("test-token"),
};
let response = serve(&deps, request).await?;
```

The tests in [Notes](../examples/notes/src/lib.rs) and
[Jobs](../examples/jobs/src/lib.rs) call each handler this way. A test
builds a queue's batch with `sqs::Batch::new(messages)` and reads what the
handler retried with `retried()` on a clone.

The [binary](../examples/notes/src/main.rs) returns the app. In the runtime build the same entry point dispatches the handler.

```rust
use spelter::{App, Stack};

fn main() -> App {
    Stack::new("notes")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(notes::stack)
}
```

**With an AWS emulator.** Install [AWS Emulator](https://docs.aws.amazon.com/emulator/latest/userguide/getting-started-linux.html)
or point `AWS_EMULATOR_BIN` at its executable. Start the regular application
binary with a token for the local notes API.

```sh
NOTES_WRITE_TOKEN=local-notes cargo run --locked -p notes -- dev Api
```

The [AWS dev service](../crates/spelter-aws/src/emulator.rs) starts a private
emulator, deploys to temporary state and serves the [Rust HTTP handler](../examples/notes/src/lib.rs)
on `127.0.0.1:8787`. It waits for the function's first runtime poll before
reporting readiness. Pass `--port 0` for a free port. For automatic reload on Rust and Cargo changes, start the app through the installed launcher.

```sh
cd examples/notes
NOTES_WRITE_TOKEN=local-notes cargo spelter dev Api
```

The URL and local bucket survive an edit. A compiler error leaves the previous handler serving requests. In a second shell, try

```sh
curl -X PUT -H "Authorization: Bearer ${NOTES_WRITE_TOKEN:-local-notes}" \
  --data 'milk' http://127.0.0.1:8787/shopping
curl http://127.0.0.1:8787/shopping
```

From the repository root, run `scripts/aws-local --stage preview_42 --check` to exercise the API on a
free port and stop. You can also give the emulator to a command or test
suite. The provider sets the child's SDK configuration, certificate and
state directory. The parent's environment stays unchanged.

```sh
cargo run --locked -p notes -- dev -- cargo run --locked -p notes -- provider aws whoami
cargo run --locked -p jobs -- dev -- cargo test --locked -p jobs --test queue -- --include-ignored
```

If multiple providers supply a dev service, select one with `--provider aws`.
The HTTP server rejects explicit remote resources. Use `--local deploy`
with configured local providers for a mixed deployment. Commands passed
after `--` run normally and can access anything available to that process.

### What a local run does not prove

`dev` and [`LocalLambda`](../crates/spelter-aws/src/lambda/testing.rs)
hand a handler the event a function URL would and read its answer as the
URL would: cookies, repeated headers joined by commas, no content type
added, Lambda's 6 MB limits, and another execution environment when every
one is busy. A green local test still does not show that:

- the role allows what the handler does: the emulator does not enforce IAM;
- the body arrives as text or base64 exactly as in Lambda: function URLs do
  not publish which content types are text, and the local URL uses the list
  AWS publishes for load balancers;
- the handler finishes within its timeout or memory: the deadline stops the
  caller waiting, not the process;
- it behaves under Lambda's concurrency: more than ten invocations at once
  wait locally, where Lambda starts more environments or throttles;
- the code built for Lambda's Linux starts there: the emulator does not run
  Rust functions, and `dev` runs the program on this machine;
- CORS, `AWS_IAM` URLs, response streaming and log delivery to CloudWatch,
  none of which the local URL has.

## Jobs

Start the [jobs example](../examples/jobs/src/lib.rs). Queues and calls
between functions are behind two features of `spelter-aws`, which the
example enables:

```toml
spelter-aws = { version = "0.1", features = ["invoke", "sqs"] }
```

Without `sqs`, `spelter_aws::sqs` does not exist, and without `invoke`,
neither does `lambda::Invoke`. The compiler says each is gated behind its
feature, and those are the only errors: `#[derive(Bindings)]` adds none of
its own for a field whose type is missing. Checked with Rust 1.96.1 and
with 1.94.1, the workspace's `rust-version`.

```sh
cargo run --locked -p jobs -- dev Submit
```

In a second shell, send a job.

```sh
curl -i --data 'first' http://127.0.0.1:8787/
```

`Submit` calls `Publish`, which sends the message to SQS. The HTTP response
is `202` with the message ID. Look for that ID in the `[Consume]` log.
Only `Publish` gets the send grant, and only `Consume` may poll the queue.

Every function is attached the same way: `.handler(f)`, where `f` is an
`async fn` that takes the function's bindings and the event and returns
`spelter::Result`. The event's type chooses what starts the function.

```rust
spelter::declare! {
    pub Jobs: sqs::Queue<Job> = sqs::Queue::new("Jobs").visibility_timeout(180u32);
    pub Publish: lambda::Function<PublishDeps, Job, String> = lambda::Function::new("Publish").handler(publish);
    pub Consume: lambda::Function<ConsumeDeps, sqs::Batch<Jobs>> = lambda::Function::new("Consume").handler(consume);
}

#[derive(Bindings)] pub struct PublishDeps { jobs: sqs::Send<Jobs> }
#[derive(Bindings)] pub struct SubmitDeps { publish: lambda::Invoke<Publish> }
#[derive(Bindings)] pub struct ConsumeDeps { archive: s3::PutObject<Archive> }

async fn publish(deps: &PublishDeps, job: Job) -> Result<String> {
    deps.jobs.send(&job).await
}

async fn consume(deps: &ConsumeDeps, batch: sqs::Batch<Jobs>) -> Result<()> {
    batch
        .process(|message| async move {
            deps.archive.put(&message.id, message.body.body).await
        })
        .await
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    cx.add(Jobs);
    cx.add(Publish);
    cx.add(lambda::Function::new("Submit").handler(submit));
    cx.add(Consume);
    // ...
}
```

- A handler that takes a `lambda::Request` serves HTTP. Only such a
  function has `.url(true)`.
- A handler that takes `sqs::Batch<Jobs>` consumes `Jobs`. Adding it lets
  its role poll and delete from `Jobs` and declares its event source
  mapping, `ConsumeSubscription`, beside it. A batch reads as it does on
  Workers: `process` acknowledges each message its closure handles and
  retries alone one it fails or whose body is not a `Job`, and
  `messages()` gives each message with `ack()` and `retry()`, of which the
  first call wins. When the handler fails, every message it did not
  acknowledge is retried; when it acknowledged none, the invocation fails,
  so Lambda counts the error and retries the batch. The function answers
  Lambda with a [partial batch response](https://docs.aws.amazon.com/lambda/latest/dg/services-sqs-errorhandling.html#services-sqs-batchfailurereporting).
  A consumer deployed when the
  program named its mapping, as in `.subscribe(&cx, "Delivery")`, keeps it
  with `.subscription_renamed_from("Delivery")`: the next deploy renames
  the mapping instead of creating it again. Only a consumer has
  `.batch_size(n)`, `.batch_window(seconds)` and `.max_concurrency(n)`, and
  its mapping always reports partial batch failures. Planning refuses a
  consumer whose timeout exceeds its queue's visibility timeout, also when
  the timeout is raised later, which Lambda does not check; AWS recommends
  six times the timeout, plus the batch window.
- A handler that takes anything else that deserializes is invoked with it.
  Its declared type names the reply: `lambda::Function<PublishDeps, Job,
  String>`. A caller holds `lambda::Invoke<Publish>`, whose `invoke` takes a
  `&Job` and returns a `String`; anything else does not compile. It needs
  the `invoke` feature. A failed call returns a
  `lambda::InvokeError` that says why: the handler's error, a
  timeout, a throttle (the only one worth repeating as it was), an event or
  reply over Lambda's 6 MB, or a function Lambda could not run. A
  handler's error reaches the caller with its message and its kind: Lambda
  reports `Error::not_found(..)` as the type `NotFound`, and likewise
  `Conflict`, `NotReady` and `Invalid`, and any other error, such as
  `bail!`, as `HandlerError`. `?` turns the `InvokeError` back into a
  `spelter::Error` of the same kind, so a caller can tell a missing job
  from a broken publisher without reading the message. It is also an
  ordinary `std::error::Error`, so `?` takes it into `anyhow::Result` or
  `Box<dyn Error>` and `thiserror`'s `#[from]` takes it: the kind travels
  as its `source()`, a `spelter::ErrorKind`, which is how an error type of
  your own keeps its kind too (`ErrorKind::as_source`).

A queue carries its message type, so `sqs::Send<Jobs>::send` takes a
`&Job`. The consumer's bindings can hold anything; here it archives each
job to a bucket that nothing adds, so it lives at the root of the stack.
Inside a handler, `lambda::context()` gives the request ID and deadline.

The HTTP handler hands each job to an `Outbox`, a trait the example
defines for both `lambda::Invoke<Publish>` and `sqs::Send<Jobs>`. The
[two plans](../examples/jobs/tests/calls.rs) give the handler different
permissions.

`dev` starts every function and gives each public function URL a local
listener. Naming a function also exposes that handler locally on the
requested port. Other listeners get free ports. In dev mode Spelter polls the emulator queue and submits batches to the handler.
A local retry demonstrates the poller and handler path. The live test below
checks AWS delivery.

## Reading object versions

`s3::GetObject<B>` reads the current value. It requests `s3:GetObject`
on objects and `s3:ListBucket` on the bucket. The latter lets `get` return
`None` for a missing key. See the [S3 permission rules](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html).

**Upgrading a versioned reader.** Earlier versions granted
`s3:GetObjectVersion` to every `GetObject` binding. If a handler used
`read.request(key).version_id(id)`, give it an explicit history field.
Use `history.get(key, id).await?` for bytes, or `history.request(key, id)`
to add a range or a condition before `send()`.

A capability's `request` builds a read or a write for its own bucket only.
It is not the SDK's builder, so it cannot be pointed at another bucket;
IAM would refuse that, but the code does not compile either.

```rust
use spelter::Bindings;
use spelter_aws::s3;

#[derive(Bindings)]
struct ArchiveDeps {
    history: s3::GetObjectVersion<notes::Notes>,
}
```

The history field only requests `s3:GetObjectVersion`. Supply a version ID
from the upload or another trusted source. A missing version returns an
error. If the handler also needs the current value, keep a separate
`GetObject` field. Check the [permission report](stacks.md#how-it-works)
and review the changed statements before deploying.

## What gets deployed

Functions built from the same package and binary with identical build
options share one package per stack evaluation. A new review checks the
source again, including in a long-lived Rust host. An edit that changes a
shared binary updates every function using it. To ship functions
independently, give them separate binaries with `lambda::Build::bin`.

A Lambda function, its execution role and its optional SecureString each
receive a `spelter:instance` tag, and Spelter checks all three before
writing or deleting, including after an interrupted deployment. Its log
group is a resource of its own; see [Lambda logs](#lambda-logs). A
matching name alone cannot authorize adoption of a Lambda function or its
supporting resources.

The deployer needs, for a function:

- Lambda: `GetFunction` and `ListTags`, `GetFunctionConfiguration`,
  `ListFunctions`, `CreateFunction` with `TagResource`,
  `UpdateFunctionCode`, `UpdateFunctionConfiguration`, `DeleteFunction`,
  `PublishVersion`, `ListVersionsByFunction`, `GetAlias`, `CreateAlias`,
  `UpdateAlias`, `GetFunctionUrlConfig`, `CreateFunctionUrlConfig`,
  `DeleteFunctionUrlConfig`, `GetPolicy`, `AddPermission` and
  `RemovePermission`, and for a queue's mapping
  `CreateEventSourceMapping`, `GetEventSourceMapping`,
  `ListEventSourceMappings`, `UpdateEventSourceMapping` and
  `DeleteEventSourceMapping`. Without `ListTags`, Lambda leaves a
  function's tags out of its answer, and a deploy stops because it cannot
  confirm whose the function or its log group is. Every plan and deploy
  that changes a function lists what starts it unqualified. It reads
  the tags of mappings from the queues the function consumes and stops
  if it cannot read them. That takes `ListEventSourceMappings`,
  `ListTags` on the account's event source mapping ARNs
  (`arn:aws:lambda:REGION:ACCOUNT:event-source-mapping:*`), and
  `UpdateEventSourceMapping` to point one of the stage's at the alias.
- IAM: `CreateRole` with `TagRole`, `GetRole`, `PassRole`,
  `GetRolePolicy`, `PutRolePolicy`, `DeleteRolePolicy`,
  `ListAttachedRolePolicies`, `DetachRolePolicy` (for roles an earlier
  version gave the managed logging policy) and `DeleteRole`.
- Systems Manager: `PutParameter` with `AddTagsToResource`, `GetParameter`
  with decryption, `ListTagsForResource` and `DeleteParameter`.
- CloudWatch Logs: `DescribeLogGroups`, `CreateLogGroup` with
  `TagResource`, `ListTagsForResource`, `PutRetentionPolicy`,
  `DeleteRetentionPolicy`, `DeleteLogGroup`, and `FilterLogEvents` to
  read logs.

The tags are read through
[Lambda](https://docs.aws.amazon.com/lambda/latest/api/API_GetFunction.html),
[IAM](https://docs.aws.amazon.com/IAM/latest/APIReference/API_GetRole.html)
and [Systems Manager](https://docs.aws.amazon.com/systems-manager/latest/APIReference/API_ListTagsForResource.html).

For an existing untagged Lambda deployment, verify each ARN and its history
against the state record before assigning that record's `current.instance`
to all of its components. Never transfer an unknown object to get past
an ownership conflict. Spelter refuses to adopt a bucket, queue or log
group whose `spelter:stack` or `spelter:stage` tag names another stack or
stage, even with `--adopt`. Older S3 and SQS records can use the existing
stack, stage and ID tags until the next update. New buckets include tags
in [CreateBucket](https://docs.aws.amazon.com/AmazonS3/latest/API/API_CreateBucketConfiguration.html),
which requires `s3:TagResource`.

The handler receives the parameter's name and version. A cold start
[reads that version](https://docs.aws.amazon.com/systems-manager/latest/APIReference/API_GetParameter.html)
and rejects a missing version or unexpected value type. Rotating the
parameter does not silently rewire an older function: a deploy keeps the
parameter until the version that reads it has drained. This pins what the
SDK loads. The execution role still has read access to that parameter.

## How a deploy reaches callers

Callers never reach a function's `$LATEST`. Its `arn` is the ARN of its
`live` [alias](https://docs.aws.amazon.com/lambda/latest/dg/configuration-aliases.html),
and everything that starts it uses that: the function URL and its two
permissions, a queue's event source mapping, and `lambda::Invoke`, whose
grant names the alias and nothing else. An invocation already running
when the alias moves finishes on the version it started on. Until it has
had time to, that version is *draining*, and nothing it needs is removed.

A deploy that changes a function makes these calls, in order. A deploy
killed after any of them leaves callers on a version that can start and
has what it needs, and the next deploy finishes the work. The
[provider](../crates/spelter-aws/src/lambda/deploy/release.rs) says the same
next to the code.

0. Nothing is written until the role's policy is known to fit IAM's limit
   of 10,240 characters with what both the version callers reach and the
   new one need. Callers see no change.
1. The secrets parameter gets a new version, if a secret changed. Callers
   still start with the version theirs names.
2. The role's policy grows to what both versions need. Callers gain
   permissions and lose none, and statements no deploy wrote go.
3. `$LATEST` gets the new code and then the new configuration. Nothing
   in the stack calls `$LATEST`; see [What still reaches `$LATEST`](#what-still-reaches-latest)
   for what outside it may.
4. The function's log group is made, if it is missing, so that the new
   version has somewhere to write.
5. `$LATEST` is published as a version. Versions callers cannot be on are
   deleted, so a function keeps at most three: the one callers reach, the
   one draining, and the one just published.
6. If an earlier deploy left a version draining, the rest of its wait
   passes, and it is deleted.
7. The alias moves to the new version, and its description says until
   when the version it left drains. New invocations run the new code with
   the new bindings from here on.
8. The URL is made on the alias. A URL the function no longer has, and a
   URL from before aliases, go now: new requests to them fail, which the
   plan said.
9. If anything remains to be removed, the deploy waits for the draining
   version. Then it removes the policy statements the new version does
   not need, the secrets parameter if the new version has no secret, the
   managed logging policy from roles that had it, and every version but
   the one callers reach. Callers lose only what their version does not
   need.

The wait is the old version's timeout, at most a minute. An invocation
that runs longer than that, on the old version, may lose a permission the
new program dropped, and the version itself may be deleted under it. AWS
does not document what deleting a version does to an invocation still
running on it. When this can happen, the plan says so under the function.
Declare the function with `.let_old_invocations_finish()` to wait out the
whole timeout, up to Lambda's 1,800 seconds. A deploy that removes nothing
does not wait. One stopped during the wait, by Ctrl-C or a crash, leaves
the time on the alias, and the next deploy of the stage, changed or not,
waits only for what remains and then removes the rest.

A rollback is an ordinary deploy of the earlier program; it publishes that
code and configuration again as a new version.

**Upgrading.** The first deploy after upgrading moves an existing function
behind its alias. Before it changes anything of the function, it publishes
`$LATEST` as it is and points the new alias at that version, and points
the function's queue mappings that this stage made at the alias in place:
from then on the mapping, and every caller that names the alias, start the
earlier code with its earlier configuration until the alias moves to the
new version. It does the same on every later deploy that changes the
function in any way, for a mapping of this stage that someone has pointed
back at the unqualified function since, before it changes `$LATEST`. The
plan names each mapping it will move. If someone deleted the alias,
the deploy moves the mapping as soon as it has recreated the alias.

The plan and deploy check the queues the function consumes now and those
it consumed at the last confirmed deploy. A mapping of one of those queues
must carry this stack, this stage and a nonempty instance tag. A
subscription keeps the ID it had when it was created, even if the
function changed names before or since. The function cannot verify that ID
or the subscription's instance. A second mapping of the same queue with
matching tags will also move. The plan names each mapping left on
`$LATEST` and gives the alias to point it at.

A subscription update also checks the mapping itself. If it starts a
different function or version, the plan names both the current target
and the declared one, even for a change to batch size alone.

A function URL belongs to a qualifier, so the URL moves to the alias and
changes, and the old URL stops working at step 8. The plan says so under
the function. When a URL is removed, the plan says it is removed.

The [upgrade test](../examples/notes/tests/upgrade.rs) kills the deploy
after every call and finds the window below after exactly the code upload;
[its Jobs counterpart](../examples/jobs/tests/upgrade.rs) finds that the
queue's mapping never starts a half-changed function, and that a mapping
made by hand, and one another stage made, still start `$LATEST` after the
upgrade and are named in its plan.

A recorded queue mapping that someone deleted is looked for again on the
next deploy that updates it: a mapping of the queue to the function, by
its alias or unqualified, is the subscription's only if it carries the
subscription's own instance tag, and then it is taken. With none, a new
one is made. Any other mapping of that queue to that function is another
object, and the subscription's own is gone. Making it again then meets
what a first deploy would: the plan refuses, "its recorded object is gone
and another is in its place: it already exists and was not created by
this stack", and a deploy with `--adopt` takes the other one over.
Removing the subscription, or destroying the stack, deletes the mapping
state recorded if it is still there, and no other: not one that reads the
same queue, and not one that carries a copy of its tags.

### What still reaches `$LATEST`

Lambda changes `$LATEST`'s code and its configuration in two calls, and
between them it runs the new code with the old configuration. If the
deploy also changes what the handler is given, such as a new variable, an
invocation in that window fails to start. It lasts from the code upload
until Lambda has taken the new configuration, normally seconds; a deploy
killed between the two calls leaves it open until the next deploy of the
stage, which makes the second call first.

Step 3 makes those two calls on every deploy that changes the function,
not only during the upgrade. Nothing the stack declares reaches
`$LATEST`, and a mapping of this stage that was pointed back at it is
pointed at the alias again first. Anything else that invokes the function
by its unqualified name or ARN does, on every such deploy:

- a request to the URL from before aliases, until step 8 of the upgrade
  removes it;
- a function deployed by the earlier program that invokes this one
  unqualified, until the same deploy moves that caller to the alias;
- another stack, an event source mapping, a rule or a notification someone
  made by hand or with another tool, the command line, and any program
  that calls `Invoke` with the bare function name. The plan names each
  event source mapping of the function that is not the stack's; it cannot
  see the others.

Such a caller should invoke the alias: the function's `arn` output, which
ends in `:live`, or the function name with the qualifier `live`. That
starts one published version, whole, and is what a deploy moves.

## Lambda logs

A function's role may write to its own log group, `/aws/lambda/FUNCTION`,
and no other: `logs:CreateLogStream` and `logs:PutLogEvents` on that group,
and not `logs:CreateLogGroup`. The group is a resource declared with the
function, `ApiLogs` for `Api`, of type `AWS.Logs.LogGroup`. Plans show it,
drift finds it missing or with another retention, and it follows the
function: its removal policy, protection and renames are the function's.
Deleting it deletes the log history, so destroying or replacing a function
takes its logs with it, and retaining a function keeps them. Set how long
events are kept with `.log_retention(days)`, one of the values
[CloudWatch Logs accepts](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_PutRetentionPolicy.html);
without it they are kept for ever.

A group is the stack's by evidence, never by its name alone: its
`spelter:instance` tag, or its record in state, or, for the untagged group
Lambda made for a function deployed before the group was a resource, the
instance tag of that function. That group is taken over on the next
deploy. A group tagged by another instance is
someone else's, even under the function's name: drift reports it as
`unowned`, and a deploy or destroy refuses to touch it. The refusal says
how to go on: give the group back by removing that tag, or have the stack
forget it with `cargo spelter state delete ApiLogs`, which leaves the
group where it is. Any other group, such as one a person tagged, is taken
over only with `--adopt`, and nothing deletes it when its function goes.

A companion is ordered after the resource it goes with, and the group's
name comes from the function's. So that no version callers can reach is
without a group, the function's deploy makes the group first if it is
missing, tagged `spelter:made-for-function` with the function's name, and
the group resource then creates it, as its plan said, by taking it over
and tagging it. Until then the function answers for the group: if a
deploy stops in between and the function is removed, the group goes with
it.

The first deploy after upgrading gives the role its own statement before
it detaches the managed `AWSLambdaBasicExecutionRole`, which allowed every
log group in the account.

Run `cargo spelter logs --stage NAME -r Api --since 15m --limit 50` in
`examples/notes`. Spelter checks the recorded function, then reads its
`/aws/lambda/FUNCTION` log group using
[FilterLogEvents](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_FilterLogEvents.html).
History defaults to the last hour. The log group includes earlier versions
of that function.
`--tail` polls every five seconds and deduplicates event IDs in a 30-second
overlap. Late arrivals outside the overlap can be missed.

## Stage keys in AWS KMS

Use the full ARN of a symmetric encryption key in the client's Region. The
deployer needs the permissions below. The Lambda execution role needs none
of them. An alias can change targets, so the client rejects aliases.

```rust
let aws = spelter_aws::Aws::from_env();
let stack = spelter::Stack::new("shop")
    .key_source(aws.kms("arn:aws:kms:us-east-1:123456789012:key/KEY-ID"));
```

| Operation | KMS permissions for the deployer |
| --- | --- |
| Plan or deploy on a plain stage, or `state rotate-key` | [`kms:GenerateDataKey`](https://docs.aws.amazon.com/kms/latest/APIReference/API_GenerateDataKey.html) with `AES_256` and [`kms:Decrypt`](https://docs.aws.amazon.com/kms/latest/APIReference/API_Decrypt.html) to check the new envelope and open any previous one |
| Open a protected stage or apply a saved first plan | `kms:Decrypt` |
| `state rewrap` | `kms:Decrypt` on the old key and [`kms:Encrypt`](https://docs.aws.amazon.com/kms/latest/APIReference/API_Encrypt.html) and `kms:Decrypt` on the destination |
| Diagnose an invalid key state | [`kms:DescribeKey`](https://docs.aws.amazon.com/kms/latest/APIReference/API_DescribeKey.html) on that key, in a separate statement without encryption context conditions |

Deploy installs the first envelope. A stage missing its envelope but
still holding protected fingerprints or records stops before contacting KMS.

The [client](../crates/spelter-aws/src/kms.rs) pins the ARN on decrypt.
All three cryptographic operations send the stack and stage as public
[encryption context](https://docs.aws.amazon.com/kms/latest/developerguide/encrypt_context.html).
Keep secrets out of those names. Following the [AWS condition examples](https://docs.aws.amazon.com/kms/latest/developerguide/conditions-kms.html#conditions-kms-encryption-context-keys),
`StringEquals` requires both values and `ForAllValues:StringEquals` restricts
the set of keys to those two exact spellings. The set condition alone would
allow an empty context. Remove other grants that independently allow these
operations.

For direct access, add this statement to the [key policy](https://docs.aws.amazon.com/kms/latest/developerguide/key-policy-overview.html).
Here `*` means the key to which the policy is attached. Keep its existing
administrative statements.

```json
{
  "Effect": "Allow",
  "Principal": {"AWS": "arn:aws:iam::123456789012:role/Deployer"},
  "Action": ["kms:GenerateDataKey", "kms:Decrypt"],
  "Resource": "*",
  "Condition": {
    "StringEquals": {
      "kms:EncryptionContext:stack": "shop",
      "kms:EncryptionContext:stage": "prod"
    },
    "ForAllValues:StringEquals": {
      "kms:EncryptionContextKeys": ["stack", "stage"]
    }
  }
}
```

If the key policy enables IAM access, the equivalent statement in the
deployer role's identity policy names the specific key ARN. Cross-account
access requires permissions on both sides. Add `kms:Encrypt` under the same
conditions on a rewrap destination.

```json
{
  "Effect": "Allow",
  "Action": ["kms:GenerateDataKey", "kms:Decrypt"],
  "Resource": "arn:aws:kms:us-east-1:123456789012:key/KEY-ID",
  "Condition": {
    "StringEquals": {
      "kms:EncryptionContext:stack": "shop",
      "kms:EncryptionContext:stage": "prod"
    },
    "ForAllValues:StringEquals": {
      "kms:EncryptionContextKeys": ["stack", "stage"]
    }
  }
}
```

Related [multi-Region keys](https://docs.aws.amazon.com/kms/latest/developerguide/multi-region-keys-overview.html)
can decrypt one another's ciphertext. Spelter records the regional ARN
in the source ID. Rewrap to the replica before switching Regions while
both endpoints are available. An outage of the original Region can block
that rewrap.

The client uses [SDK standard retries](https://docs.aws.amazon.com/sdk-for-rust/latest/dg/retries.html).
Persistent throttling and server failures are temporary errors. Diagnostics
retain the service code and omit the response body. Several [key states](https://docs.aws.amazon.com/kms/latest/developerguide/key-state.html)
can cause `KMSInvalidStateException`. If the diagnostic `DescribeKey` call
fails, check the key state separately before retrying.

`scripts/check aws` runs [the KMS tests](../crates/spelter-aws/tests/kms.rs)
against AWS Emulator and a loopback error server. Only the fixture creates
keys. These tests do not establish live policy enforcement.

## Not yet verified on AWS

The emulator and the tests here do not show these. Each needs a check
against a live account.

- **KMS policy enforcement.** In a disposable account, grant a role only
  the scoped cryptographic permissions above. Create a stage, reopen and rotate it.
  Check that changing or omitting either pair or adding another pair is denied.
  Grant `Encrypt` and `Decrypt` on a second key, rewrap to it, then confirm
  that reopening succeeds with access to that key alone.
- **In-flight invocations finish on the old version after the alias
  moves.** Invoke, through the alias, a function that sleeps 20 seconds
  and returns `AWS_LAMBDA_FUNCTION_VERSION`; move the alias during the
  sleep; the reply should name the old version.
- **What deleting a version does to an invocation still running on it.**
  Start the same invocation on version N, move the alias, and delete
  version N during the sleep: see whether the delete is refused, the
  invocation is cut off, or it finishes.
- **`logs:CreateLogGroup` is not needed when the group exists.** Deploy a
  function whose role has only `logs:CreateLogStream` and
  `logs:PutLogEvents` on its existing group, invoke it, and find its
  events in the group and no access error in them.
- **The wording of the two IAM-propagation messages** that
  [`waits_for_iam`](../crates/spelter-aws/src/aws.rs) reads: call
  `CreateFunction` right after `CreateRole`, and `CreateEventSourceMapping`
  right after `PutRolePolicy`, and compare Lambda's messages with "cannot
  be assumed by Lambda" and "execution role does not have permissions".
- **What S3 answers where the emulator and the documentation differ.**
  The [differential test](../examples/jobs/tests/differential.rs) gives
  the form in memory the documented answer in two cases: a suffix range
  such as `bytes=-1` on an empty object, which
  [RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html#name-byte-ranges)
  calls satisfiable (the emulator answers `InvalidRange`), and a failed
  `If-Match` with a range past the end, where `Range` "is evaluated after
  evaluating the precondition header fields"
  ([RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html#name-range); the
  emulator answers `InvalidRange`, not `PreconditionFailed`). Where the
  documents allow either answer the form in memory follows the emulator,
  and these too want a check on S3: two ranges or an invalid one read the
  whole object, `If-Match` takes one ETag (not a list, a weak one or `*`)
  and `If-None-Match` takes a list, a weak ETag or `*`, and a version ID
  S3 could not have given is `InvalidArgument`. The emulator's rule for
  such IDs is not documented, so a bucket in memory takes only its own
  IDs and `null`.
- **Which bodies a function URL hands over in base64.** Send a URL bodies
  of each content type in [the local list](../crates/spelter-aws/src/lambda/testing/url.rs),
  one of another type, one of none and one with a `Content-Encoding`, to a
  handler that returns `isBase64Encoded`, and compare.

## Deploy to a dedicated account

Run `cargo spelter doctor aws` to check which AWS CLI your shell finds.
Use v2 for sign-in and for the Lambda package checks.
With the AWS CLI installed, `cargo run -p notes -- auth profiles aws`
lists local profile names. Use `aws configure sso` to create a profile.
For an existing SSO profile, `cargo run -p notes -- auth login aws --profile sandbox`
starts [AWS CLI sign-in](https://docs.aws.amazon.com/cli/latest/reference/sso/login.html).
The AWS CLI owns the session.

To verify your identity before deploying, run
`cargo run -p notes -- --profile sandbox auth status aws`. The check calls
STS and reports the caller ARN and the same destination used by a plan.
`--profile` takes precedence over `SPELTER_PROFILE`. Both explicitly
select a profile's credential chain, even if ambient keys exist. With
neither, the standard SDK chain applies, including `AWS_PROFILE` and
environment credentials. Set the region with `AWS_REGION` or in the profile.
To pin a named configuration in Rust, use
`.provide_as("north", Aws::profile("sandbox", "eu-north-1"))`.

The deployed Notes URL is public.
`PUT` stores a note if the request carries the write token. It needs AWS
credentials (`AWS_PROFILE`, SSO, or environment variables), a region, a
write token, and a tool to build for Lambda's Linux:
[Cargo Lambda](https://www.cargo-lambda.info), or `cargo-zigbuild` with zig.

```sh
# Set NOTES_WRITE_TOKEN and STATE_PASSPHRASE outside the repository before planning.
cargo run -p notes -- plan      # builds the function, changes nothing
cargo run -p notes -- deploy
```

To run the same HTTP checks against this stage, export `NOTES_WRITE_TOKEN`
and run `scripts/notes-check "$NOTES_URL"` with the deployed HTTPS URL.
This writes one new note under a random key. Run `cargo run -p notes -- destroy`
to remove the demo stage and its notes.

To test **both examples in a disposable AWS stage**, use a dedicated test
profile and an explicit region. This creates billable resources and a public
Notes URL. Jobs stays private. The runner rotates a random write token,
checks the old token is rejected, invokes Jobs and waits for the consumer's
retry in CloudWatch. It destroys the stage on exit and checks the AWS APIs
for leftover resources. Allow several minutes for the queue visibility timeout.

```sh
scripts/verify-aws --profile my-test-profile --region eu-north-1
```

If interrupted during cleanup, keep the printed `verify_…` stage and the
matching `.spelter/<stage>` directory. To resume, set `AWS_PROFILE`,
`AWS_REGION`, `SPELTER_STAGE` and `SPELTER_DIR` to those same values and
run `cargo run --locked -p <example> -- destroy` for the interrupted example.
