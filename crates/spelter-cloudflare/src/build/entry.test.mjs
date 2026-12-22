import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { pathToFileURL } from "node:url";

const dir = mkdtempSync(join(tmpdir(), "spelter-entry-"));
after(() => rmSync(dir, { recursive: true, force: true }));

const entry = readFileSync(new URL("./entry.mjs", import.meta.url), "utf8");
writeFileSync(join(dir, "entry.mjs"), entry.replace('"cloudflare:workers"', '"./workers.mjs"'));
writeFileSync(
  join(dir, "workers.mjs"),
  `export class WorkerEntrypoint {
  constructor(ctx, env) { this.ctx = ctx; this.env = env; }
}
export class DurableObject {
  constructor(ctx, env) { this.ctx = ctx; this.env = env; }
}`,
);
writeFileSync(
  join(dir, "bindings.js"),
  `const state = { criticalError: false, instanceId: 0 };
export const calls = { starts: 0, resets: 0 };
export function __worker_init_state() { return state; }
export function __wbg_reset_state() { calls.resets++; }
function hang() {
  state.criticalError = true;
  return new Promise(() => {});
}
export async function fetch(event) {
  return event === "panic" ? hang() : "fetched";
}
export async function spelter_workflow_run(name, env, event, step, NonRetryable) {
  if (event.payload === "panic") return hang();
  return name + " ran " + event.payload + " in " + env.SPELTER_FUNCTION + " with " + step + " and " + NonRetryable.name;
}
export async function spelter_worker_call(entrypoint, env, name, args, build) {
  if (name === "hang") return hang();
  return entrypoint + " " + name + " " + args + " in " + env.SPELTER_FUNCTION + " from " + build;
}
export async function spelter_durable_start() {
  calls.starts++;
  if (globalThis.startFails) throw new Error("the start failed");
  const made = state.instanceId;
  await new Promise((resolve) => setTimeout(resolve, 20));
  return {
    async fetch(request) {
      if (made !== state.instanceId) throw new Error("an object of reset memory was called");
      if (request === "panic") throw new WebAssembly.RuntimeError("unreachable");
      return "served by instance " + made;
    },
    async spelterCall(name, args) {
      if (name === "hang") return hang();
      return name + " " + args + " answered by instance " + made;
    },
  };
}`,
);

test("events that arrive during a restart all wait for the same new object", async () => {
  const { durable } = await import(pathToFileURL(join(dir, "entry.mjs")));
  const { calls } = await import(pathToFileURL(join(dir, "bindings.js")));
  const Room = durable("Room");
  const ctx = { blockConcurrencyWhile: (start) => start() };
  const room = new Room(ctx, {});
  assert.equal(await room.fetch("hello"), "served by instance 0");
  await assert.rejects(room.fetch("panic"), WebAssembly.RuntimeError);
  const answers = await Promise.all([room.fetch("one"), room.fetch("two"), room.fetch("three")]);
  assert.deepEqual(answers, Array(3).fill("served by instance 1"));
  assert.deepEqual(calls, { starts: 2, resets: 1 });
});

test("an object whose start failed starts again on its next event", async () => {
  const { durable } = await import(pathToFileURL(join(dir, "entry.mjs")));
  const Room = durable("Room");
  globalThis.startFails = true;
  const room = new Room({ blockConcurrencyWhile: (start) => start() }, {});
  await assert.rejects(room.fetch("hello"), /the start failed/);
  globalThis.startFails = false;
  assert.equal(await room.fetch("hello"), "served by instance 1");
});

test("a call reaches the object's call through the same start", async () => {
  const { durable } = await import(pathToFileURL(join(dir, "entry.mjs")));
  const Room = durable("Room");
  const room = new Room({ blockConcurrencyWhile: (start) => start() }, {});
  assert.equal(await room.spelterCall("say", '["hello"]'), 'say ["hello"] answered by instance 1');
});

test("a stub reaches only the class's entry points, nothing of its own", async () => {
  const { durable } = await import(pathToFileURL(join(dir, "entry.mjs")));
  const Room = durable("Room");
  const room = new Room({ blockConcurrencyWhile: (start) => start() }, {});
  await room.fetch("hello");
  const entries = ["alarm", "constructor", "fetch", "spelterCall", "webSocketClose", "webSocketError", "webSocketMessage"];
  assert.deepEqual(Object.getOwnPropertyNames(Room.prototype).sort(), entries);
  assert.deepEqual(Object.keys(room).sort(), ["ctx", "env"]);
});

test("a panic settles every event waiting on the code with an error that names it", async () => {
  const entry = await import(pathToFileURL(join(dir, "entry.mjs")));
  const Room = entry.durable("Room");
  const room = new Room({ blockConcurrencyWhile: (start) => start() }, {});
  await assert.rejects(room.spelterCall("hang", "[]"), {
    message: "the call hang of the Durable Object class Room stopped because the Worker's code panicked; it starts again with its next event",
  });
  assert.match(await room.spelterCall("say", "[]"), /^say \[\] answered by instance \d+$/);
  const worker = new entry.default({}, { SPELTER_FUNCTION: "Api" });
  await assert.rejects(worker.fetch("panic"), {
    message: "the fetch handler of the Worker Api stopped because the Worker's code panicked; it starts again with its next event",
  });
  assert.equal(await worker.fetch("hello"), "fetched");
});

test("a workflow's run reaches the code with its name, its Worker's env, the event, the step and the error that stops retries", async () => {
  const { workflow } = await import(pathToFileURL(join(dir, "entry.mjs")));
  class WorkflowEntrypoint {
    constructor(ctx, env) { this.ctx = ctx; this.env = env; }
  }
  class NonRetryableError extends Error {}
  const Checkout = workflow("Checkout", WorkflowEntrypoint, NonRetryableError);
  const flow = new Checkout({}, { SPELTER_FUNCTION: "Shop" });
  assert.ok(flow instanceof WorkflowEntrypoint);
  assert.equal(await flow.run({ payload: "o-1" }, "step"), "Checkout ran o-1 in Shop with step and NonRetryableError");
  await assert.rejects(flow.run({ payload: "panic" }, "step"), {
    message: "the run of the workflow Checkout stopped because the Worker's code panicked; the instance fails and is not tried again, and the Worker's code starts again with its next event",
  });
  assert.equal(await flow.run({ payload: "o-2" }, "step"), "Checkout ran o-2 in Shop with step and NonRetryableError");
});

test("an entrypoint answers only its calls, with its name, its Worker's env and the caller's build", async () => {
  const { entrypoint } = await import(pathToFileURL(join(dir, "entry.mjs")));
  const { WorkerEntrypoint } = await import(pathToFileURL(join(dir, "workers.mjs")));
  const Accounts = entrypoint("Accounts");
  const accounts = new Accounts({}, { SPELTER_FUNCTION: "Api" });
  assert.ok(accounts instanceof WorkerEntrypoint);
  assert.deepEqual(Object.getOwnPropertyNames(Accounts.prototype).sort(), ["constructor", "spelterCall"]);
  assert.equal(await accounts.spelterCall("balance", '["ada"]', "b1"), 'Accounts balance ["ada"] in Api from b1');
  await assert.rejects(accounts.spelterCall("hang", "[]", null), {
    message: "the call hang of the Worker entrypoint Accounts stopped because the Worker's code panicked; it starts again with its next event",
  });
  assert.equal(await accounts.spelterCall("balance", "[]", null), "Accounts balance [] in Api from null");
});
