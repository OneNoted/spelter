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
For edits use `NOTES_WRITE_TOKEN=local-notes cargo run --locked -p notes -- dev Api`.
The URL and bucket survive a rebuild. Compilation failure leaves the
last version running. Use this token only locally.

### Variables and secrets

Variables are public Lambda environment values. Use ASCII letters, digits
and underscores, at least two characters starting with a letter. Avoid
[reserved names](https://docs.aws.amazon.com/lambda/latest/dg/configuration-envvars.html#configuration-envvars-runtime),
`SPELTER_` and [runtime settings](../crates/spelter-aws/src/lambda/function.rs).
Use `Function::env` for intentional runtime settings. Duplicate names fail.
Planning checks the 4 KB JSON budget including escaping, stage, function,
bindings and a one-digit parameter version. Deploy checks resolved values again.

The deployer sends secrets to an encrypted Parameter Store parameter.
The role can read it. Each cold start reads the pinned version.
A changed secret triggers an update without showing the value.

### Testing handlers

Enable `testing` on the same SDK source as the app. See [native tests](../examples/notes/src/lib.rs)
and [emulator comparisons](../examples/jobs/tests/differential.rs).
The latter cover specific S3, SQS and Lambda operations. Check
[known differences](#not-yet-verified-on-aws). A dev child inherits the
emulator SDK configuration, certificate and temporary state location.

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

[Jobs](../examples/jobs/src/lib.rs) uses [features](../examples/jobs/Cargo.toml)
`invoke` and `sqs`. Run `scripts/check aws` to test delivery locally.

`Submit` calls `Publish`, which sends the message to SQS. The HTTP response
is `202` with the message ID. Look for that ID in the `[Consume]` log.
Only `Publish` gets the send grant, and only `Consume` may poll the queue.

A consumer gets poll and delete access and an event source mapping.
Expect duplicate delivery. Make processing idempotent. Batch processing
retries malformed messages and individual failures. The first explicit
acknowledgement or retry wins. A handler failure retries unacknowledged
messages. With no acknowledgements the invocation fails. Keep existing
mappings with `.subscription_renamed_from("Delivery")`. A timeout above
queue visibility is refused. Allow six times the timeout plus the batch
window. Tune batch size, window and concurrency for downstream capacity.

An invoked handler can return its error kind and message to the caller.
Avoid private diagnostics. Throttling may warrant retry. A timeout does
not prove nothing ran. Requests and replies are limited to 6 MB each.
Check [caller grants](../examples/jobs/tests/calls.rs) when switching
between a function and direct queue access.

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
`read.request(key).version_id(id)`, give it an explicit
`s3::GetObjectVersion<Notes>` history field.
Use `history.get(key, id).await?` for bytes, or `history.request(key, id)`
to add a range or a condition before `send()`.

The history field only requests `s3:GetObjectVersion`. Supply a version ID
from the upload or another trusted source. A missing version returns an
error. If the handler also needs the current value, keep a separate
`GetObject` field. Check the [permission report](approvals.md#what-the-policy-permits)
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

Give the deployer these permissions for a function.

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

Direct Lambda uploads must fit the 50 MB limit. Keep the packages in
`.spelter/artifacts` available when applying a plan.

## How a deploy reaches callers

New URLs and typed invokes target the
`live` alias. [Unqualified callers](#what-still-reaches-latest) can still
reach mixed code and configuration. Review queue mappings separately. During an upgrade the provider
publishes the current version and moves matching queue mappings before
changing the function. Deleting the alias can interrupt service until
it is recreated. The URL changes when moving to the alias. Update clients.
Old and removed URLs stop serving.

The [release sequence](../crates/spelter-aws/src/lambda/deploy/release.rs)
checks the combined policy against IAM's 10,240-character limit before
writes. During transition both versions have their combined permissions.
Unmanaged statements can disappear. The provider publishes code and
configuration together before moving the alias. At most three published
versions are needed for serving, draining and staging. Cleanup drops old
versions, unused permissions, legacy managed logging and obsolete parameters.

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

### Queue mapping ownership

When changing a function, the alias migration checks the queues it consumes now and those
it consumed at the last confirmed deploy. A mapping of one of those queues
must carry this stack, this stage and a nonempty instance tag. A
subscription keeps the ID it had when it was created, even if the
function changed names before or since. The function cannot verify that ID
or the subscription's instance. A second mapping of the same queue with
matching tags will also move. The plan names each mapping left on
`$LATEST` and gives the alias to point it at.

A subscription update checks the mapping separately. If it starts a
different function or version, the plan names both the current target
and the declared one, even for a change to batch size alone.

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

This risk recurs on every code and configuration update. Check legacy
URLs, older callers, hand-made mappings and other stacks, rules, notifications
and clients. The plan can identify unqualified mappings, not arbitrary
callers. Invoke the `:live` ARN output or specify the `live` qualifier.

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

Configure the [KMS source](../crates/spelter-aws/src/kms.rs) with the
full key ARN. See [stage protection](stacks.md#protecting-a-stage).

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

Set `NOTES_WRITE_TOKEN` and a separate `STATE_PASSPHRASE` outside the
repository. Review `cargo run -p notes -- plan`, then use
`cargo run -p notes -- deploy`.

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
