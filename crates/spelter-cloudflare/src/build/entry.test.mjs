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
