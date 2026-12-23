# Rust on AWS

## Notes

[Notes](../examples/notes/src/lib.rs) reads and writes objects through a
public Lambda URL. Use a disposable stage. Its bucket has `force_destroy(true)`.

With [AWS Emulator](https://docs.aws.amazon.com/emulator/latest/userguide/getting-started-linux.html)
on PATH or in `AWS_EMULATOR_BIN`, run this at the repository root.

```sh
scripts/aws-local --stage preview_42 --check
```

This checks authenticated writes and reads on a free port, then stops.
While editing, run `NOTES_WRITE_TOKEN=local-notes cargo run --locked -p notes -- dev Api`.
The URL and bucket survive a rebuild, and a failed compile leaves the last
version running. Use this token only locally.

### Variables and secrets

Variables are public Lambda environment values:

- Names use ASCII letters, digits and underscores, start with a letter and
  have at least two characters. Duplicates fail.
- Avoid [reserved names](https://docs.aws.amazon.com/lambda/latest/dg/configuration-envvars.html#configuration-envvars-runtime),
  `SPELTER_` and [runtime settings](../crates/spelter-aws/src/lambda/function.rs).
  Set runtime settings on purpose with `Function::env`.
- Planning checks the 4 KB JSON budget, counting escaping, stage, function,
  bindings and a one-digit parameter version. Deploy checks the resolved
  values again.

Secrets go to an encrypted Parameter Store parameter the role can read.
Each cold start reads the pinned version. A changed secret triggers an
update without showing the value.

### Testing handlers

Enable `testing` on the same SDK source as the app. See [native tests](../examples/notes/src/lib.rs)
and [emulator comparisons](../examples/jobs/tests/differential.rs) of
specific S3, SQS and Lambda operations, and the
[known differences](#not-yet-verified-on-aws). A dev child inherits the
emulator's SDK configuration, certificate and temporary state location.

If several providers supply a dev service, pick one with `--provider aws`.
The HTTP server rejects explicit remote resources; for a mixed deployment
use `--local deploy` with configured local providers. Commands after `--`
run normally, with everything that process can reach.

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

[Jobs](../examples/jobs/src/lib.rs) uses [features](../examples/jobs/Cargo.toml)
`invoke` and `sqs`. Run `scripts/check aws` to test delivery locally.

`Submit` calls `Publish`, which sends the message to SQS and answers `202`
with the message ID; look for that ID in the `[Consume]` log. Only `Publish`
may send, and only `Consume` may poll the queue.

A consumer gets poll and delete access and an event source mapping:

- Expect duplicate delivery and make processing idempotent.
- Batch processing retries malformed messages and single failures. The
  first explicit acknowledgement or retry wins. A handler failure retries
  unacknowledged messages, and with no acknowledgements the invocation fails.
- Keep existing mappings with `.subscription_renamed_from("Delivery")`.
- A timeout above the queue's visibility timeout is refused. Allow six times
  the timeout plus the batch window, and tune batch size, window and
  concurrency to downstream capacity.

An invoked handler can return its error kind and message to the caller, so
keep private diagnostics out of them. Throttling may warrant a retry. A
timeout does not prove nothing ran. Requests and replies are limited to
6 MB each. Check [caller grants](../examples/jobs/tests/calls.rs) when
switching between a function and direct queue access.

`dev` starts every function and gives each public function URL a local
listener, on the requested port for a named function and on free ports for
the rest. It polls the emulator queue and hands batches to the handler, so
a local retry exercises the poller and handler. The live test below checks
AWS delivery.

## Asking a model

A function or a [Worker](cloudflare.md#aws-from-a-worker) can ask a model on
[Amazon Bedrock](https://docs.aws.amazon.com/bedrock/latest/userguide/model-cards.html)
without a key. This Worker sends an answer on while the model writes it:

```rust
use spelter::prelude::*;
use spelter_aws::bedrock::{self, Message};
use spelter_cloudflare::worker::{Body, Request, Response, StatusCode, Worker};

declare! {
    pub Claude: bedrock::Model = bedrock::Model::new("Claude", "anthropic.claude-sonnet-5-5");
    pub Chat: Worker<ChatDeps> = Worker::new("Chat").handler(chat);
}

#[derive(Bindings)]
pub struct ChatDeps {
    claude: bedrock::Converse<Claude>,
}

async fn chat(deps: &ChatDeps, request: Request) -> Result<Response> {
    let question = request.text().await?;
    let answer = deps.claude.stream(&[Message::User(&question)]).await?;
    Ok(Response::new(
        StatusCode::OK,
        Body::from_stream(answer.text()),
    ))
}
```

The program looks the model up with `cx.lookup(Claude)`. Spelter creates
nothing for it.

- `chat` waits for the whole answer. `converse` and `converse_stream` take
  [Bedrock's own JSON](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html),
  for tools, images and settings.
- **Where it answers.** Spelter takes the model in the stack's region if it
  runs there, and otherwise the one [profile](https://docs.aws.amazon.com/bedrock/latest/userguide/cross-region-inference.html)
  for that part of the world. The plan lists the regions. Without exactly one
  such profile the plan stops and names the choices, such as
  `.through("global")`, with which any commercial region may answer. The newest
  models often have no other.
- **The terms.** Somebody has to accept a provider's terms once for the
  account, by asking the model something in the
  [playground](https://console.aws.amazon.com/bedrock/home). For a Claude
  before Opus 4.7, Anthropic also asks there what it is for. Spelter never
  accepts them, and the role of a function or Worker cannot. The plan says when
  nobody has, and does not stop. AWS refuses the calls until then.
- **Rights.** The role may call the model and its profile, in the regions the
  plan lists, and nothing else. A model that also runs in one of those regions
  by itself can be called there directly. A policy file asks for it with
  `stack.holders .converse (.resource "Claude")`.
- The deployer needs `bedrock:GetFoundationModel`,
  `bedrock:ListInferenceProfiles` and
  `bedrock:GetFoundationModelAvailability`.
- A call that AWS refuses because it is busy is tried again, up to three times
  in all. Once an answer has begun nothing is repeated, and a stream that breaks
  off ends with an error.
- `cargo spelter dev` has no models: a call from a local function fails. In a
  native test, `bedrock::Converse::answering` stands in for the model.

## Reading object versions

`s3::GetObject<B>` reads the current value. It requests `s3:GetObject` on
objects and `s3:ListBucket` on the bucket, so `get` can return `None` for a
missing key. See the [S3 permission rules](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html).

**Upgrading a versioned reader.** Earlier versions granted
`s3:GetObjectVersion` to every `GetObject` binding. If a handler used
`read.request(key).version_id(id)`, give it an explicit
`s3::GetObjectVersion<Notes>` history field.
Use `history.get(key, id).await?` for bytes, or `history.request(key, id)`
to add a range or a condition before `send()`.

The history field requests only `s3:GetObjectVersion`. Take the version
ID from the upload or another trusted source; a missing version is an
error. Keep a separate `GetObject` field if the handler also needs the
current value. Review the changed statements in the
[permission report](approvals.md#what-the-policy-permits) before deploying.

## What gets deployed

Functions built from the same package and binary with identical build
options share one package per stack evaluation. A new review checks the
source again, even in a long-lived Rust host. A change to a shared binary
updates every function using it; to ship functions separately, give them
their own binaries with `lambda::Build::bin`.

A function, its execution role and its optional SecureString each carry a
`spelter:instance` tag, and Spelter checks all three before writing or
deleting, including after an interrupted deployment. A matching name alone
never authorizes adopting them. The log group is a resource of its own;
see [Lambda logs](#lambda-logs).

Give the deployer these permissions for a function:

- Lambda: `GetFunction` and `ListTags`, `GetFunctionConfiguration`,
  `ListFunctions`, `CreateFunction` with `TagResource`,
  `UpdateFunctionCode`, `UpdateFunctionConfiguration`, `DeleteFunction`,
  `PublishVersion`, `ListVersionsByFunction`, `GetAlias`, `CreateAlias`,
  `UpdateAlias`, `GetFunctionUrlConfig`, `CreateFunctionUrlConfig`,
  `DeleteFunctionUrlConfig`, `GetPolicy`, `AddPermission` and
  `RemovePermission`. Without `ListTags`, Lambda leaves the function's tags
  out and the deploy stops, unable to confirm whose the function is.
- Lambda, for a queue's mapping: `CreateEventSourceMapping`,
  `GetEventSourceMapping`, `ListEventSourceMappings`,
  `UpdateEventSourceMapping` and `DeleteEventSourceMapping`. Every plan and
  deploy that changes a function lists what starts it unqualified and reads
  the tags of mappings from the queues it consumes, stopping if it cannot.
  That takes `ListEventSourceMappings`, `ListTags` on
  `arn:aws:lambda:REGION:ACCOUNT:event-source-mapping:*`, and
  `UpdateEventSourceMapping` to point one of the stage's at the alias.
- IAM: `CreateRole` with `TagRole`, `GetRole`, `PassRole`,
  `GetRolePolicy`, `PutRolePolicy`, `DeleteRolePolicy` and `DeleteRole`,
  and `ListRolePolicies` and `ListAttachedRolePolicies` to see
  [what somebody added by hand](#what-somebody-added-to-a-role-by-hand).
- Systems Manager: `PutParameter` with `AddTagsToResource`, `GetParameter`
  with decryption, `ListTagsForResource` and `DeleteParameter`.
- CloudWatch Logs: `DescribeLogGroups`, `CreateLogGroup` with
  `TagResource`, `ListTagsForResource`, `PutRetentionPolicy`,
  `DeleteRetentionPolicy`, `DeleteLogGroup`, and `FilterLogEvents` to
  read logs.

For an existing untagged Lambda deployment, check each ARN and its history
against the state record before giving all its components that record's
`current.instance`. Never hand over an unknown object to get past an
ownership conflict. Spelter refuses to adopt a bucket, queue or log group
whose `spelter:stack` or `spelter:stage` tag names another stack or stage,
even with `--adopt`. Older S3 and SQS records can use the existing stack,
stage and ID tags until the next update. New buckets set tags in
[CreateBucket](https://docs.aws.amazon.com/AmazonS3/latest/API/API_CreateBucketConfiguration.html),
which needs `s3:TagResource`.

The handler receives the parameter's name and version. A cold start
[reads that version](https://docs.aws.amazon.com/systems-manager/latest/APIReference/API_GetParameter.html)
and rejects a missing version or an unexpected value type. A deploy keeps
the parameter until the version that reads it has drained, so rotation
never rewires an older function. The execution role can still read the
parameter.

Direct Lambda uploads must fit the 50 MB limit. Keep the packages in
`.spelter/artifacts` available when applying a plan.

### What somebody added to a role by hand

Every plan and `drift` name what somebody did to the role of a function or of
a [Worker](cloudflare.md#aws-from-a-worker) outside Spelter, with the command
that undoes it:

- an inline policy that Spelter did not write, or an attached managed policy
- for a function, a changed trust. A Worker's role with a changed trust is
  replaced by the next deploy

Spelter never removes such a policy, not with `--force` either, and `drift`
then exits with 2. AWS does not delete a role while it has one, so a deploy or
destroy that would delete the role is refused before it changes anything.
Remove the policy and run it again. A deployer without the two list
permissions can still plan and deploy, and is told that nobody looked.

## How a deploy reaches callers

New URLs and typed invokes target the `live` alias.
[Unqualified callers](#what-still-reaches-latest) can still reach mixed code
and configuration. Deleting the alias can interrupt service until it is
recreated. Old and removed URLs stop serving.

The [release sequence](../crates/spelter-aws/src/lambda/deploy/release.rs)
checks the combined policy against IAM's 10,240-character limit before any
write. During the transition both versions hold their combined permissions,
and unmanaged statements can disappear. Code and configuration are
published together before the alias moves. At most three published
versions are needed, for serving, draining and staging. Cleanup drops old
versions, unused permissions and obsolete parameters.

Before removing what the old version needs, a deploy waits the old
version's timeout, at most a minute. A longer invocation on the old version
may lose a permission the new program dropped, or the version itself; AWS
does not document what deleting a version does to a running invocation.
The plan says when this can happen. `.let_old_invocations_finish()` waits
the whole timeout, up to Lambda's 1,800 seconds. A deploy that removes
nothing does not wait. A deploy stopped during the wait leaves the time on
the alias, and the next deploy of the stage waits only for what remains.

A rollback is an ordinary deploy of the earlier program, published again as
a new version.

### Queue mapping ownership

A subscription keeps the ID it was created with, even if the function was
renamed before or since.

A subscription update checks the mapping separately. If the mapping starts
another function or version, the plan names both targets, even for a batch
size change.

- If the recorded UUID is gone, Spelter looks for mappings from the queue
  to the alias. With none, the plan makes one again. One in its place needs
  adoption, even with identical tags, and a removal forgets the subscription
  and leaves that mapping alone.
- Without a recorded UUID, as after a create whose reply was lost, the
  mapping carrying this instance's tag is the one made for it.
- An update never creates a mapping. If its mapping is gone when it
  writes, it asks for a new plan.
- A subscription never takes over a mapping tagged for another stack or
  stage, and a changed UUID stops adoption. Check the UUID and owner before
  `--adopt`.
- Removing a recorded subscription deletes only its recorded mapping, after
  checking ownership. A copy with identical tags survives.

### What still reaches `$LATEST`

Lambda changes `$LATEST`'s code and configuration in two calls and runs the
new code with the old configuration in between. If the deploy also changes
what the handler is given, such as a new variable, an invocation in that
window fails to start. The window normally lasts seconds; a deploy killed
between the calls leaves it open until the next deploy of the stage, which
makes the second call first.

This recurs on every code and configuration update. Check legacy URLs,
older callers, hand-made mappings and other stacks, rules, notifications
and clients, and have them invoke the `:live` ARN output or the `live`
qualifier.

## Lambda logs

Every function declares its log group, an `AWS.Logs.LogGroup` with the
function's ID followed by `Logs`: `ApiLogs` for `Api`. The group is named
`/aws/lambda/` plus a name from the stack, its ID, the stage and its own
instance, such as `/aws/lambda/notes-ApiLogs-prod-abcdefghijkl`, not after
the function. It is deployed before the function, and the function's
[logging configuration](https://docs.aws.amazon.com/lambda/latest/api/API_LoggingConfig.html)
sends logs there. `cargo spelter logs` and the Lambda console's
[Live Tail](https://docs.aws.amazon.com/lambda/latest/dg/monitoring-cloudwatchlogs-view.html)
follow that configuration. A command that names `/aws/lambda/FUNCTION` by
hand, such as `aws logs tail`, finds nothing; `cargo spelter state show ApiLogs`
gives the group's name.

The function's role may write only to its own group: `logs:CreateLogStream`
and `logs:PutLogEvents` on it, without `logs:CreateLogGroup`. A plan shows
the grant `Api may write logs to ApiLogs`. Drift finds the group missing or
with another retention. It follows the function's removal policy,
protection and renames, so destroying or replacing a function deletes its
log history and retaining a function keeps it. Set retention with
`.log_retention(days)`, one of the values
[CloudWatch Logs accepts](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_PutRetentionPolicy.html);
without it events are kept for ever.

A group is the stack's by evidence, never by name: its `spelter:instance`
tag, or its state record, which holds the
[creation time](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_LogGroup.html)
CloudWatch Logs reports, so an applied group stays the stack's after its
tags are removed. A group tagged by another instance is someone else's:
drift reports it `unowned`, and deploy and destroy refuse to touch it. Give
it back by removing that tag, or forget it with `cargo spelter state delete ApiLogs`,
which leaves the group in place even though `Api` depends on it; the next
deploy makes a new group under a new name and points `Api` at it. Any other
group, such as one a person tagged, is taken over only with `--adopt`, and
nothing deletes it when its function goes.

A stage deployed before groups were named this way has its function's
group at `/aws/lambda/FUNCTION`. Its next plan replaces `ApiLogs` and says
that this deletes the log history in it; to keep that history, retain the
function first, and the old group is then forgotten instead of deleted.

Run `cargo spelter logs --stage NAME -r Api --since 15m --limit 50` in
`examples/notes`. Spelter checks the recorded function, then reads its log
group with [FilterLogEvents](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_FilterLogEvents.html).
History defaults to the last hour and includes the function's earlier
versions. `--tail` polls every five seconds and deduplicates event IDs in a
30-second overlap, so late arrivals outside it can be missed.

## Stage keys in AWS KMS

Configure the [KMS source](../crates/spelter-aws/src/kms.rs) with the full
ARN of a symmetric encryption key in the client's Region. The client
rejects aliases, since an alias can change targets. Only the deployer needs
the permissions below, not the Lambda execution role. See
[stage protection](stacks.md#protecting-a-stage).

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

- KMS policy enforcement, including missing, altered and extra context
  pairs, cross-key rewrap and reopening with only the new key.
- Alias moves during invocation, deletion of a still-running version,
  IAM propagation diagnostics, denial of ungranted operations, and log
  delivery without group creation. There is no distributed tracing.
  The examples cover HTTP, invocation and SQS, not arbitrary event sources.
- [S3 differences](../examples/jobs/tests/differential.rs) include suffix
  ranges on empty objects and preconditions with unsatisfiable ranges.
  Memory follows documented semantics there. Also check invalid and multiple
  ranges, ETag lists, weak tags, wildcards and impossible version IDs.
  Memory accepts its own IDs and `null`.
- Function URL text and base64 handling across content types and encodings.
  Check sign-in, delivery timing, retries and cleanup on the target account.

## Deploy to a dedicated account

Run `cargo spelter doctor aws` to check which AWS CLI your shell finds.
Use v2 for sign-in and for the Lambda package checks.
With the AWS CLI installed, `cargo run -p notes -- auth profiles aws`
lists local profile names. Use `aws configure sso` to create a profile.
For an existing SSO profile, `cargo run -p notes -- auth login aws --profile sandbox`
starts [AWS CLI sign-in](https://docs.aws.amazon.com/cli/latest/reference/sso/login.html).
The AWS CLI owns the session.

To check your identity before deploying, run
`cargo run -p notes -- --profile sandbox auth status aws`. It calls STS and
reports the caller ARN and the destination a plan uses. `--profile` wins
over `SPELTER_PROFILE`; both select a profile's credential chain even when
ambient keys exist. With neither, the standard SDK chain applies, including
`AWS_PROFILE` and environment credentials. Set the region with `AWS_REGION`
or in the profile. To pin a named configuration in Rust, use
`.provide_as("north", Aws::profile("sandbox", "eu-north-1"))`.

The deployed Notes URL is public, and `PUT` stores a note when the request
carries the write token. Deploying needs AWS credentials (`AWS_PROFILE`,
SSO or environment variables), a region, a write token, and a tool that
builds for Lambda's Linux: [Cargo Lambda](https://www.cargo-lambda.info), or
`cargo-zigbuild` with zig.

Set `NOTES_WRITE_TOKEN` and a separate `STATE_PASSPHRASE` outside the
repository. Review `cargo run -p notes -- plan`, then use
`cargo run -p notes -- deploy`.

To run the same HTTP checks against this stage, export `NOTES_WRITE_TOKEN`
and run `scripts/notes-check "$NOTES_URL"` with the deployed HTTPS URL.
This writes one new note under a random key. Run `cargo run -p notes -- destroy`
to remove the demo stage and its notes.

To test **both examples in a disposable AWS stage**, use a dedicated test
profile and an explicit region. This creates billable resources and a
public Notes URL; Jobs stays private. The runner rotates a random write
token, checks the old one is rejected, invokes Jobs and waits for the
consumer's retry in CloudWatch. On exit it destroys the stage and checks
the AWS APIs for leftovers. Allow several minutes for the queue visibility
timeout.

```sh
scripts/verify-aws --profile my-test-profile --region eu-north-1
```

If interrupted during cleanup, keep the printed `verify_…` stage and the
matching `.spelter/<stage>` directory. To resume, set `AWS_PROFILE`,
`AWS_REGION`, `SPELTER_STAGE` and `SPELTER_DIR` to those same values and
run `cargo run --locked -p <example> -- destroy` for the interrupted example.
