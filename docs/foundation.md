# The foundation

A review of spelter's primitives and a proposal for the core they should
rest on. Written 2026-12-11 and revised the same day, after checking the
first draft against what Alchemy's author says Alchemy is for. The proposal
is not built. Three things are: the engine simulation, a throwaway
three-language prototype, and tests that pin the properties listed under
[What must not be lost](#what-must-not-be-lost).

## The short version

- **The program is the whole system.** It declares the resources, says what
  each function may touch, and holds the code that runs. The engine and the
  providers are libraries it links. `cargo run -- deploy` is all there is.
- **What a program declares is a stack document** with a written format. In
  Rust it is a value passed in memory. For Go and TypeScript later it is the
  seam: their SDKs produce the same document for the same engine.
- **A capability is ordinary code in the program.** One definition holds
  both halves: what to grant at deploy time and the client to build at run
  time.

**Existing code has no vote.** Every design choice below is argued from
what the result should be. Each piece of today's code is rebuilt to the
model or deleted. The tests pin behaviour, not code.

The first draft said something else: move the engine into a separate
`spelter` command and turn capabilities into data the engine resolves. That
made other languages cheap and gave up part of what makes Alchemy worth
copying. [What the first draft got wrong](#what-the-first-draft-got-wrong)
says what and why.

## What must not be lost

The measure for every design choice here. The words are Sam Goodwin's, from
[Syntax, 2 December 2026](https://youtu.be/vIJdaBr7K4s), and Alchemy's own
docs at 2.0.0-beta.88.

| # | Property | In Alchemy's words | spelter today |
| --- | --- | --- | --- |
| 1 | The code is the system | "You're not thinking about I'm writing code and then I'm deploying it to a system ... The code represents the whole thing." (06:05) | Yes. One Rust program |
| 2 | One line is the permission, the configuration and the client | "The binding is all three." (docs, Bindings) | Yes. One field of a struct |
| 3 | Least privilege falls out of the shape | "We guarantee you least privilege policies by combining the runtime code and the infrastructure code." (05:04) | Yes, and the compiler flags a grant no code uses |
| 4 | If it compiles, the infrastructure is sound | "There's no such thing as a missing IAM policy, a missing environment variable." (05:04) | Yes, for grants, configuration, handlers, providers and secrets |
| 5 | A service carries its own infrastructure, and can be swapped | "Providing the Layer is what brings the infrastructure in." (docs, Layers) | Yes. A trait and a type |
| 6 | Clients exist only at run time | Runtime code requires `RuntimeContext` (docs, Phases) | Yes. No value of the struct exists while planning |
| 7 | Take the code and deploy it yourself | "The only thing that should exist would be the code." (50:35) | Yes. Clone and run |
| 8 | The same program on your machine, in a preview, in production | "There's no difference between your local version and your deployed version." (07:06) | **No.** The pieces exist. The product does not |
| 9 | The function does not carry the deployer | "The provisioning lives behind the guard, never on the runtime path." (docs, Phases) | **No.** The function binary holds the engine |
| 10 | Anything with an API | "We're targeting anything with an API." (08:06) | Open to it. Two AWS resource types exist |

Rows 2 to 6 are held by tests, named under [Evidence](#the-properties-pinned).
Rows 1 and 7 hold because the engine is a library the program links. Rows 8
and 9 are work, and both are in the [order of work](#order-of-work).

Alchemy also has layers above infrastructure: a domain model, AI processes,
one program on several clouds. Those are out of scope for the foundation.
Nothing here is meant to block them.

## What the first draft got wrong

**It moved the engine out of the program.** Three costs. There would be
something outside the code to install and keep in step with it, which
weakens rows 1 and 7. A missing provider stopped being a compile error and
became a check before deploying, which weakens row 4. And closures had to
cross a process boundary, which the independent review called the riskiest
part of the design.

**It turned capabilities into data the engine resolves.** The two halves of
a binding would live in two places: the grant in a provider next to the
engine, the client in each language's SDK. A library could no longer ship a
service with its own capability as plain code. That weakens rows 2 and 5.
It is the shape Pulumi has: an engine, provider plugins and a host per
language. Alchemy's bindings and Layers work because the program holds both
halves.

**Neither was needed for other languages.** Go and TypeScript need a shared
format, a shared engine and shared providers. They do not need the engine
to sit outside a Rust program. And the deploy half of a capability is
small: Alchemy's own `S3.GetObject` is one call that names a tag, an
operation and two IAM actions. Writing that once per language, or
generating it, costs little.

## What is wrong today

Each item names what bothers, where to see it, and what it costs.

**1. One struct plays four roles.** A `#[spelter::resource]` struct is the
props schema, the declaration (a hidden `__meta` field holds the ID,
`spelter-macros/src/lib.rs:298`), a carrier for erased code
(`FunctionResource.code`), and what the provider receives. So a provider
sees `Input<T>` for values that are always resolved, and reading one that is
not panics (`output.rs:445`). Old props arrive as the same type with sealed
secrets, and `expose()` on those panics too (`output.rs:555`). Providers
write `(**value).clone()` to get a string out. The types allow states that
cannot happen and hide the ones that can.

**2. Two ways to declare a resource.** A value (`cx.add(s3::Bucket::new("Logs"))`)
or a type (`declare! { pub Notes: s3::Bucket = s3::Bucket::new("Notes"); }`).
Only the type form can be bound. The macro is custom syntax, repeats the
name, and its traits are called `Declare` and `Declaration<P>`
(`resource.rs:137,172`). A newcomer has to learn which is which.

**3. Five concepts answer "is the provider there".** `Scope<P>`, `Has`,
`ProviderSet`, `provider_set!`, `providers!`. The `P` leaks into every
helper that takes a scope. `provider_set!(Aws: s3::Bucket, lambda::FunctionResource)`
(`spelter-aws/src/lib.rs:61`) lists types by hand; leave one out and
deleting a resource of that type fails once nothing declares it.

**4. A binding derives the same name twice.** `s3.rs:261` names the
environment variable from the bucket's qualified name. `s3.rs:273` names it
from the bucket's ID. They agree only because bound resources are always
declared at the root. Every binding author must keep two derivations in
step.

**5. A function host is 80 lines of plumbing.** `lambda/function.rs` has
`Code`, `PlanFn`, `RunFn`, `Hooks`, and two types for one thing
(`Function<B>` and `FunctionResource`). The test host repeats all of it.
Core exports seven pieces of plumbing to make this possible.

**6. The function carries the deployer.** The binary Lambda runs contains
the command line, the engine and the IAM, Lambda, SSM and STS control-plane
SDKs. The first build of the example was 23.9 MB, 9.4 MB zipped. Every
function build compiles SDKs the function never calls.

**7. The internals are JSON with magic keys.** `$spelter.output`,
`$spelter.secret`, `$spelter.sealed`, found by a thread-local during
serialization (`output.rs:253`). It works. It is an accidental interchange
format that nobody specified.

**8. The plan is a preview, not a promise.** See the findings below. The
lifecycle is a status and some flags changed inside one 190-line function
(`engine.rs:601`). Errors are strings, so the Lambda provider detects a
role that is not ready by searching a message for "cannot be assumed"
(`lambda/function.rs:923`). There is no lock and no limit on concurrent
calls.

**9. Deleting needs what a crash loses.** See the findings below.

**10. There is no local loop.** The emulator is fetched by hand each
session. A function can run in-process against a stand-in for the Lambda
runtime, and four tests deploy to the emulator, but nothing ties them into
one command. A plan waits a minute for a cross-build before it shows
anything.

**11. How we work.** 11,000 lines of Rust and one commit. No checkpoints,
no diffs to review, no CI. The compile-fail tests compare compiler output
word for word.

## Evidence

### The properties, pinned

| Row | Test | What it shows |
| --- | --- | --- |
| 2, 6 | `spelter/tests/functions.rs`, `notes/tests/emulator.rs` | A field declares the resource, grants it, configures the function and becomes a client inside it |
| 3 | `spelter-aws/tests/ui/operation_not_granted.rs` | Calling an operation that was not granted does not compile |
| 3 | `spelter-aws/tests/ui/grant_never_used.rs` | Rust's unused-field lint names a grant no code uses. With the lint denied, the build fails |
| 4 | `tests/ui` in both crates, nine cases in all | Missing provider, missing handler, a secret printed or passed as a plain value, a handler given something that is not a binding |
| 5 | `a_service_carries_its_resources_and_swapping_it_swaps_them` | One type changes. The old resource and grant go, the new ones come, the handler is untouched |
| 5 | `spelter-aws/tests/services.rs` | The same shape compiles with real Lambda and S3 types and a plain `async fn` in the trait, and the handler runs against a store held in memory |

Two limits. The unused-grant lint only sees private fields; a `pub` field
in a library is never reported. And the service test deploys to the pretend
cloud; the AWS form is checked to compile, not deployed.

### The engine, killed at every point

`crates/spelter/tests/simulation.rs` generates random stacks and random
edits. For each edit it kills the deploy after every durable effect in turn,
then deploys again, and separately rolls the program back and deploys that.
60 seeds give 360 edits and 1,778 crash points.

- **Convergence holds.** No leak, no duplicate, no dangling reference, no
  unfinished state, in any of them, and planning again after each recovery
  finds nothing to do. The check can fail: removing the state write that
  precedes the first create in `engine.rs` produced 244 findings.
- **The plan disagrees with the deploy** in 9 cases. Twice the plan said "no
  change" for a resource the deploy then updated. Seven times it said
  "update" for one the deploy left alone. The plan compares a resource
  against its dependencies as they were, and the provider has no say in
  what an update changes. `SIM_SEED=6` and `SIM_SEED=10` reproduce them.
- **A provider that cannot look a resource up leaks it.** Kill a deploy
  after a create, roll back, deploy: 222 cases with objects left behind and
  22 with a reference to a deleted object. This was measured in the pretend
  cloud. The Lambda provider has no `read` either, so I expect the same for
  functions, their roles and their secrets, but that was not run.

The second and third are recorded as ignored tests that name the defect.

What the simulation does not cover: it uses one in-memory provider whose
writes are visible at once, which creates by a deterministic name and
reports everything it finds as owned. It does not run two deploys at the
same time, a provider call that half succeeds, a response that is lost, or
a cloud that takes time to show a write. The plan test compares the action
per resource, not the values.

### One document, three languages

`.audit/prototype` holds the notes app written three times against
hand-made sketches of an SDK. It is throwaway. `check.py` passes 13 checks:
Rust, Go and TypeScript emit the same document, answer a call for a
closure, run their handler from wiring alone, and reject an ungranted
operation at compile time. The apps are 42, 45 and 27 lines.

What it does not prove: the three SDKs are written by hand. No engine plans
or applies from the document; the check script plays the engine. The
clients are stubs. The one closure captures nothing. The Go sketch decodes a
callback argument by asserting its Go type, which fails for numbers.

It was built for the first draft. What still stands is that one document
can be produced from idiomatic code in all three languages.

## The model

### Nouns

The same in every language and in the command line.

| Noun | What it is |
| --- | --- |
| Stack, stage | A program's resources, and one isolated copy of them |
| Resource | A typed thing with props you set and attributes you get back |
| Output | A value that exists once a resource does |
| Function | A resource that runs your code |
| Capability | One operation on one resource, given to a function |
| Secret | A named value read at deploy time and never stored |
| Provider | What manages a kind of resource |

A service needs no noun. It is a struct of capabilities with methods, and a
trait when there is more than one way to provide it.

### Who owns what

| | Owns |
| --- | --- |
| Program | Declarations, capabilities, handlers, closures. It links everything below |
| SDK, one per language | Typed declarations, capabilities, the function runtime, producing the document |
| Engine, a library | Plan, apply, state, locking, retries, sealing secrets |
| Provider, a library | For each resource type: observe, plan, apply, delete. For each kind of function: turning grants and wiring into a role and configuration |

In Rust the engine and the providers are crates in `Cargo.lock`. For
another language they are the same code, packaged inside that language's
SDK so there is still nothing to install.

### What linking the engine costs

Measured on the notes example, which uses two resource types, on a 32-core
machine:

| | Today |
| --- | --- |
| Build from nothing | 41 s. 302 crates. Four AWS SDK crates are 79 of 178 CPU-seconds |
| Rebuild after a one-line edit | 1.7 s |
| Debug binary | 550 MB |

Every cloud service a stack uses adds a crate of that weight to the user's
build. So a provider must be lean: it needs a handful of operations per
resource type, not a whole SDK. And the build is the first thing a user
feels, so it gets a budget: a one-line edit to a plan on screen in under two
seconds.

If linking cannot hold that budget as providers grow, the Rust SDK loads
the same packaged engine the other languages use. Programs do not change,
because the engine only ever sees the document. That is a measured decision
for later, not a second mode to build now.

### A capability, defined once

Today a capability author writes `attach` and `connect` and must make both
invent the same environment variable name. In the model there is one
definition and no name to invent:

```rust
impl<B: Declare<Resource = Bucket>> Capability<lambda::Function> for GetObject<B> {
    /// What the client needs at run time.
    type Wiring = BucketRef;

    /// At deploy time: what to allow, and the wiring to hand over.
    fn grant(bucket: &Handle<Bucket>) -> Grant<BucketRef> {
        Grant::allow(["s3:GetObject"], bucket.objects())
            .wire(BucketRef::of(bucket))
    }

    /// Inside the function: the same wiring comes back.
    async fn connect(wiring: BucketRef, env: &lambda::Env) -> Result<Self> {
        Ok(GetObject::new(env.s3(), wiring))
    }
}
```

spelter stores the wiring under the path of the field that holds the
capability and reads it back from there. This is a sketch, not built.

Both halves stay in the program, so anyone can write a capability in their
own crate, and a library can ship a service with the infrastructure and
permissions it needs.

### A service that carries its infrastructure

This compiles today (`spelter-aws/tests/services.rs`):

```rust
/// The contract. It says nothing about where notes are kept.
trait NoteStore: Sized + 'static {
    async fn find(&self, name: &str) -> Result<Option<String>>;
}

/// One way to keep them. The type owns its bucket and its grant.
#[derive(Bindings)]
struct NotesInS3 {
    read: s3::GetObject<Notes>,
}

impl NoteStore for NotesInS3 {
    async fn find(&self, name: &str) -> Result<Option<String>> {
        self.read.get_string(name).await
    }
}

#[derive(Bindings)]
struct Api<S> {
    notes: S,
}

async fn serve<S: NoteStore>(api: &Api<S>, request: Request) -> ... {
    api.notes.find(name).await
}
```

Declare `lambda::Function<Api<NotesInS3>>` and the stack gains the bucket
and the role its grant. Change the type parameter and both change. The
handler does not. A unit test hands `serve` a store that lives in memory
and never touches a cloud.

### The stack document

What the notes app declares, in any language:

```json
{
  "spelter": 1,
  "stack": "notes",
  "resources": [
    { "id": "Notes", "type": "AWS.S3.Bucket", "props": { "forceDestroy": true } },
    { "id": "Api", "type": "AWS.Lambda.Function", "props": { "url": true },
      "given": {
        "read": {
          "capability": "AWS.S3.GetObject", "on": ["Notes"],
          "allow": [{ "actions": ["s3:GetObject"], "resources": [{ "$ref": ["Notes", "objects"] }] }],
          "wiring": { "bucket": { "$ref": ["Notes", "name"] } }
        },
        "token": { "capability": "AWS.Lambda.Secret", "secret": "NOTES_WRITE_TOKEN" }
      } }
  ],
  "outputs": { "url": { "$ref": ["Api", "url"] } }
}
```

`$ref` is an attribute of another resource. What a function is given is
keyed by the field that will hold the client. The program has already
worked out the grant and the wiring. The engine does not know what
`GetObject` means; the function's provider turns `allow` into a role and
`wiring` into configuration. The capability's name is kept so a plan can
say "Api may now read Notes" instead of printing a policy diff.

The format replaces the magic keys. It is also everything the engine
receives from a program, besides a way to call it back for a closure, a
build, or a provider the program defines itself. In Rust those calls are
function calls. For another language they are messages.

### The compile-time guarantees

| Guarantee | Today | In the model |
| --- | --- | --- |
| Ungranted operation | Compile error | Compile error |
| Function without a handler | Compile error | Compile error |
| Secret printed or passed as a plain prop | Compile error | Compile error |
| Client used while planning | Impossible | Impossible |
| Capability on a host that cannot hold it | Compile error | Compile error |
| Missing provider | Compile error | Cannot happen for what the program declares |
| Grant no code uses | Lint | Lint |

On the provider row. A resource type names its provider, and depending on
the crate links it. So the plan is to build a provider from the environment
the first time one of its resources is declared, and let a program replace
it with `stack.provide(...)`. Then there is nothing to hand over and nothing
to forget, and the five concepts in problem 3 go away. One case remains: a
type that only state knows, because the program stopped depending on its
crate. The engine checks for that before any write and names the crate to
add back.

### Closures

In Rust a closure runs in the process that holds the engine, as today.
There is no boundary to cross. For another language the engine asks the
program for a closure's value, and that needs rules: the same process and
the same run, a pure function, and state that stores the value, never the
closure. Those rules are untested and belong to the first step that adds a
second language.

### An engine better than Alchemy's

1. **The plan is a promise.** A value that will only exist after the apply
   is marked unknown and shown as such. The provider says what an update
   changes. Approval covers the actions shown. If an unknown value turns
   out to need more, for example an update that must become a replacement,
   the engine stops before that resource and asks again. The ignored test
   `the_deploy_does_what_the_plan_said` becomes a permanent one.
2. **The plan shows permissions in words.** Grants are data in the
   document, so a change reads "Api may now write Notes".
3. **The lifecycle is a state machine.** Every transition is data, recorded
   before its effect. The simulation runs it at every crash point for every
   provider shape.
4. **Observing is required.** A provider can always find a resource from
   its identity. Deleting and adopting never depend on attributes a crash
   can lose.
5. **Errors have kinds.** Not found, conflict, not ready yet, invalid. The
   engine retries by kind. No provider searches a message.
6. **A lock and a limit.** One deploy per stage at a time, and a bound on
   concurrent calls.
7. **Secrets.** Fingerprints in state exist. Encrypted state for secrets a
   provider generates does not.

### What gets deleted

`Scope<P>`, `Has`, `ProviderSet`, `provider_set!`, `providers!`,
`Declaration`, `Hooks`, `PlanHook`, `RuntimeHook`, `Captured`,
`plan_bindings`, `connect_bindings`, `Input`'s panicking deref, the sealed
variant of `Secret` in what a program handles, the thread-local capture,
the split between `Function<B>` and `FunctionResource`, the environment
variable names inside every capability, and the engine inside the function
binary.

## Order of work

Each step ends in a check that can fail.

| # | Step | Check |
| --- | --- | --- |
| 0 | Commit what exists as a baseline, on a branch | `git log` shows it |
| 1 | The document as types, replacing the magic keys. The engine takes a document and a way to call the program back | Every existing test passes through it; a bad document is rejected with a reason |
| 2 | The engine: state machine, plan as a promise, error kinds, lock | The simulation passes with no ignored test |
| 3 | The primitives: one way to declare, honest prop types, a capability defined once, providers built from the environment | The property tests above pass unchanged; the notes example loses its plumbing |
| 4 | The function build leaves the deployer out. Providers move to lean clients | The function binary links no control-plane SDK, and its size is measured against 23.9 MB. Build from nothing is measured against 41 s, a rebuild against 1.7 s |
| 5 | The local loop: one command starts the emulator, deploys into it and serves the functions; one flag points the same tests at a deployed stage | The notes tests pass both ways from a clean checkout |
| 6 | A Go SDK for one bucket, one function, one capability, with the engine packaged inside it | The Go and Rust programs emit the same document and both deploy to the emulator; the closure rules pass through the real boundary |
| 7 | Encrypted state for generated secrets | A provider that returns a secret deploys, and state does not contain it |

Step 6 is the first real test that other languages cost nothing. The
prototype only shows it is plausible.

## Open questions

1. **Declaring a resource as a type in Rust.** A trait impl is eight lines
   and plain Rust. A macro is three and is custom syntax. I lean towards the
   trait, with a derive for the case with no props.
2. **Providers from the environment.** It removes a whole layer of types.
   The cost is that configuration becomes implicit unless a program
   overrides it.
3. **How the engine reaches another language.** A binary the SDK starts, or
   WebAssembly the SDK loads. Try both in step 6.
4. **How the plan handles a function's code.** A plan should not wait for a
   cross-build. Hashing the sources for the plan and building at apply would
   make it instant.
5. **Nothing to register.** spelter could discover functions and resources
   from attributes, so a small app has no stack program at all. I would keep
   the explicit program until an example shows the need.
