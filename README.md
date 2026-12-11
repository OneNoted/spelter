<img src="assets/icon.svg" width="64" height="64" alt="">

# spelter

Infrastructure as Rust. spelter brings the idea behind
[Alchemy](https://alchemy.run) to Rust: your infrastructure and the Rust code
that runs on it are one program, type-checked together and deployed together.

```rust
use spelter::prelude::*;
use spelter_aws::lambda::{self, Body, Request, Response};
use spelter_aws::s3;

spelter::declare! {
    /// Where notes are stored.
    pub Notes: s3::Bucket = s3::Bucket::new("Notes");
}

spelter::secret! {
    /// Whoever sends this token may write notes.
    pub WriteToken = "NOTES_WRITE_TOKEN";
}

/// Everything the API is given. The function's role may do what these
/// fields say and nothing else.
#[derive(Bindings)]
pub struct Api {
    read: s3::GetObject<Notes>,
    write: s3::PutObject<Notes>,
    token: lambda::SecretValue<WriteToken>,
}

/// Runs once per request, inside Lambda.
async fn serve(api: &Api, request: Request) -> Result<Response<Body>, lambda::Error> {
    let name = request.uri().path().trim_start_matches('/');
    match api.read.get_string(name).await? {
        Some(note) => Ok(Response::new(note.into())),
        None => Ok(Response::builder().status(404).body("no such note".into())?),
    }
}

pub fn api() -> lambda::Function<Api> {
    lambda::Function::new("Api").url(true).http(serve)
}
```

That is the whole backend. The `Api` struct is read twice. When you deploy,
its fields say what the function needs: the bucket to create, the IAM
statements, where the secret goes. Inside Lambda it is built, one client per
field, and passed to `serve`. Nobody writes a policy, an environment variable
or a client.

The stack is the same crate's `main`:

```rust
fn main() -> std::process::ExitCode {
    Stack::new("notes")
        .providers(Aws::from_env())
        .program(|cx| async move {
            let api = cx.add(notes::api());
            let bucket = cx.add(notes::Notes);
            Ok(outputs! { url: api.url, bucket: bucket.name })
        })
        .main()
}
```

This is a deploy of that program to a local AWS emulator, which is why the
URL is on `127.0.0.1`:

```console
$ cargo run -p notes -- deploy --stage demo --yes
notes stage demo
Plan: 2 to create

+ Api (AWS.Lambda.Function)
+ Notes (AWS.S3.Bucket)

✓ Notes (AWS.S3.Bucket) created 0.0s
✓ Api (AWS.Lambda.Function) created 1.1s
{
  "bucket": "notes-notes-demo-bkagi4awa5xu",
  "url": "https://127.0.0.1:39223/_aws/lambda-url/9d60817b6a2e4b2ebc17da31a43d91a6/"
}
```

The binary that deploys is the binary Lambda runs. Deploying builds it for
Lambda's Linux and uploads it. Started by Lambda, it serves the `Api`
function instead of the command line.

## What the compiler checks

Each of these is a mistake that does not compile. Every row is a test: a
small program under `tests/ui` with the error the compiler must give.

| Mistake | The error (paths shortened) |
| --- | --- |
| Declaring a resource on a stack that was not given its provider | ``this stack has no provider for `Aws` `` |
| A function whose bindings name a resource the stack has no provider for | `` `Function<Api>` cannot be declared on this stack `` |
| Declaring a function that has no handler | `` `Function` cannot be declared on this stack `` |
| A handler whose first parameter is not a set of bindings | `` `Function<Settings>` cannot be declared on this stack `` |
| Calling an operation that was not granted, such as `put` on a `GetObject` | ``no method named `put` found for struct `GetObject<B>` `` |
| Printing a secret | `` `spelter::Secret` doesn't implement `std::fmt::Display` `` |
| Passing a secret to a prop that holds an ordinary value | ``the trait bound `Input<String>: From<Secret>` is not satisfied`` |

One more holds by construction and needs no error: no client exists while
the stack is planned. A client is a field of the bindings struct, and that
struct is only ever built inside the deployed function, so nothing can call
AWS through one from your machine during a deploy.

## Secrets

A program names a secret; it never contains one. The value is read when you
deploy, from the environment or `.env`, and a missing one fails the plan
before anything changes.

- **Not in state.** spelter never writes a secret value to state. State
  keeps a salted fingerprint, enough to tell that a secret changed and not
  enough to read it. There is no key to manage and nothing to decrypt.
- **Not in the function's configuration.** On Lambda, environment variables
  are readable by anyone who can read the function. A `lambda::SecretValue`
  is stored in an encrypted Parameter Store parameter instead. The
  function's role may read that one parameter, and the function fetches it
  once per cold start.
- **Not in output.** Plans, diffs and `{:?}` show `<secret>`. A rotated
  secret plans as `"<secret>" → "<secret>"`.
- **Not by accident.** The only way to a value is `.expose()`.

A provider that *generates* a secret, such as a database password, is
refused for now: a fingerprint cannot give the value back, and encrypted
state does not exist yet.

## Status

Early. What exists is tested; what does not exist is listed below.

| Works | How it was checked |
| --- | --- |
| The engine: plan, create, update, replace, delete in dependency order, resume after a failed deploy, adoption, `retain`, stages, sealed secrets | 26 tests against an in-memory cloud |
| The compile-time guarantees above | 8 programs that must fail to compile |
| `AWS.S3.Bucket` and `AWS.Lambda.Function` lifecycles, the role and policy a function's bindings add up to, function URLs, secrets in Parameter Store and their rotation | Tests against the [AWS Emulator](https://github.com/aws/aws-emulator) |
| The runtime half: the deployed program serving requests with the clients and the secret it was given | The real binary, started the way Lambda starts it, against the emulator. Also by hand: the cross-built artifact inside AWS's `provided:al2023` Lambda image |

**It has not been deployed to a real AWS account.** The emulator does not
enforce IAM policies and does not run Rust functions, so two things are
still unproven: that AWS accepts the generated policy as written, and how a
new role's propagation delay behaves.

### Not here yet, compared with Alchemy

The engine:

- Shared state stores and a lock. State is local files, so two people must
  not deploy the same stage at once.
- Encrypted state, needed for secrets a provider generates.
- Drift detection, renaming a resource without replacing it, `protect`,
  references to other stacks and stages, looking up resources spelter does
  not manage, deploy-time actions, bindings that form a cycle.

The tooling:

- A `dev` mode, log tailing, credential profiles, a standalone CLI. You run
  `cargo run -- deploy`.
- Secret sources beyond the environment and `.env`, such as Doppler,
  Infisical and 1Password.
- A test harness that deploys a stage per test, per-pull-request previews,
  telemetry.

The runtime:

- Event sources, calls between functions, queues, workflows, containers.
- Stripping deploy-time code from the function. The binary carries it; the
  example comes to 9 MB zipped.
- A function's zip must fit Lambda's 50 MB direct upload, and built zips
  pile up in `.spelter/artifacts`.

Coverage: two AWS resources and five bindings, where Alchemy has hundreds
across many clouds. And nothing of Alchemy's domain modelling or AI
processes.

## Try it

**Without an account.** The `files` example is a provider written from
scratch that manages files on disk:

```sh
cargo run -p files -- deploy
cargo run -p files -- destroy
```

**On AWS.** The `notes` example is a fuller version of the program above:
`PUT` stores a note if the request carries the write token. It needs AWS
credentials (`AWS_PROFILE`, SSO, or environment variables), a region, a
write token, and a tool to build for Lambda's Linux:
[Cargo Lambda](https://www.cargo-lambda.info), or `cargo-zigbuild` with zig.

```sh
echo 'NOTES_WRITE_TOKEN="pick something long"' >> .env
cargo run -p notes -- plan      # builds the function, changes nothing
cargo run -p notes -- deploy
cargo run -p notes -- destroy
```

Every program has the same commands: `deploy`, `plan`, `destroy`, `outputs`
and `state`. `--stage` selects the stage, which defaults to `$SPELTER_STAGE`
and then `dev_$USER`. Without a terminal, `deploy` and `destroy` refuse to
run unless you pass `--yes`.

## How it works

**A program declares what should exist.** `cx.add(Notes)` touches nothing.
It registers the bucket on the stack and returns a handle. `deploy` compares
everything declared with the state of the last deploy, shows the plan, and
applies the difference. A resource that is no longer declared is deleted.

**Outputs order the deploy.** A handle's fields are `Output<T>`: typed values
that exist once the resource does. Passing one to another resource is what
makes the second wait for the first.

```rust
let bucket = cx.add(s3::Bucket::new("Logs"));
let name = bucket.name.map(|name| name.to_uppercase());   // Output<String>
let arn = interpolate!("{}/*", bucket.arn);                // Output<String>
```

**Stages are separate copies.** Each stage has its own state and its own
physical names (`notes-Api-prod-…`, `notes-Api-dev-sam-…`), so `dev` and
`prod` never touch each other.

**Bindings are types.** `s3::GetObject<Notes>` is the permission and the
client at once. A struct of them composes: one that derives `Bindings` can be
a field of another, so a service can own its infrastructure and a function
only needs to hold the service. Both the deploy and the running function
derive names from the same types, which is why nothing has to be kept in
sync.

**Failures are safe to retry.** State records what was in progress. Physical
names are derived from an instance ID that is saved before the cloud is
called, so a retried create finds what the first attempt made instead of
making a second one.

## Anything with an API

A provider is a struct for the props, a struct for the attributes, and a
type with two functions. This is the provider from the `files` example:

```rust
#[spelter::resource("Example.File", attrs = FileAttrs, provider = Files)]
pub struct File {
    /// Changing the path replaces the file.
    #[prop(required, immutable)]
    pub path: Input<String>,
    pub content: Input<String>,
}

#[spelter::attrs]
pub struct FileAttrs {
    pub path: String,
    pub bytes: u64,
}

/// A real provider would hold an API client.
#[derive(Clone)]
pub struct Files;

spelter::provider_set!(Files: File);

impl Provider<File> for Files {
    /// Called for creates and updates alike. Look at what exists, then
    /// change only what differs. It must be safe to run twice.
    async fn reconcile(&self, request: Reconcile<'_, File>) -> Result<FileAttrs> {
        let path = Path::new(request.news.path.as_str());
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let existing = std::fs::read_to_string(path).ok();
        if existing.as_deref() != Some(request.news.content.as_str()) {
            std::fs::write(path, request.news.content.as_bytes())?;
        }
        Ok(FileAttrs {
            path: std::path::absolute(path)?.to_string_lossy().into_owned(),
            bytes: request.news.content.len() as u64,
        })
    }

    /// A file that is already gone counts as deleted.
    async fn delete(&self, request: Delete<'_, File>) -> Result<()> {
        match std::fs::remove_file(&request.output.path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}
```

`#[spelter::resource]` generates `File::new(id, path)`, a setter per optional
prop, and the typed handle. `#[prop(immutable)]` is all it takes for a change
to replace the resource instead of updating it. A provider can also implement
`diff`, to decide that itself, and `read`, so the engine can find a resource
that exists but is missing from state.

A stack takes one with `Stack::new("app").providers(Files)`. To use several
in one stack, name them:

```rust
spelter::providers! {
    pub struct Clouds { pub aws: Aws, pub files: Files }
}
```

## Coming from Alchemy

| Alchemy | spelter |
| --- | --- |
| `alchemy.run.ts` exporting `Alchemy.Stack(...)` | A binary whose `main` is `Stack::new(...).program(...).main()` |
| `export const Photos = S3.Bucket("Photos")` | `declare! { pub Photos: s3::Bucket = s3::Bucket::new("Photos"); }` |
| `yield* S3.Bucket("Logs", { ... })` | `cx.add(s3::Bucket::new("Logs").tags(...))` |
| `Output.map`, `Output.interpolate` | `output.map(...)`, `interpolate!(...)` |
| `yield* AWS.S3.GetObject(Photos)` in the constructor | A field `photos: s3::GetObject<Photos>` |
| A Layer that owns its resources | A struct that derives `Bindings`, used as a field |
| Constructor Effect returning `{ fetch }` | `.http(serve)` with `async fn serve(api: &Api, request)` |
| `RuntimeContext` marks what only works inside a handler | Clients exist only inside the deployed function |
| A missing provider is a type error | A missing provider is a compile error |
| `Config.Redacted("API_KEY")` bound as a secret | `secret! { pub ApiKey = "API_KEY"; }` and a `lambda::SecretValue<ApiKey>` field |
| Secrets in state are encrypted if you configure it | Secrets are never in state |
| The bundler ships the same file to the function | Cargo builds the same binary for the function |
| `alchemy deploy --stage prod` | `cargo run -- deploy --stage prod` |

## Testing

```sh
cargo test --workspace
```

The tests that create AWS resources run only when `AWS_ENDPOINT_URL` points
at this machine, and skip otherwise. To run them, start the
[AWS Emulator](https://docs.aws.amazon.com/emulator/latest/userguide/getting-started.html),
set the variables from
[its guide](https://docs.aws.amazon.com/emulator/latest/userguide/point-sdk-to-emulator.html)
(including `SSL_CERT_FILE` for the AWS SDK for Rust), and set
`NOTES_WRITE_TOKEN` to anything.

The compile-fail tests compare compiler output word for word, so a compiler
upgrade can change them. Regenerate with `TRYBUILD=overwrite` and read the
diff.

`spelter_aws::lambda::testing::LocalLambda` is a small stand-in for the Lambda
runtime interface. A test can start your program as Lambda would and send it
events or HTTP requests; see `examples/notes/tests/emulator.rs`.

## Layout

| Path | What it is |
| --- | --- |
| `crates/spelter` | The engine: outputs, resources, providers, bindings, plan and apply, state, secrets, the command line. It knows no cloud. |
| `crates/spelter-macros` | `#[spelter::resource]`, `#[spelter::attrs]` and `#[derive(Bindings)]` |
| `crates/spelter-aws` | S3 buckets, Lambda functions, and the bindings between them |
| `examples/files` | A provider from scratch; runs without an account |
| `examples/notes` | A bucket, a Lambda function with a URL, and a secret |
