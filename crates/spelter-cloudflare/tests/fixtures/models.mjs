import { RpcTarget, WorkerEntrypoint } from "cloudflare:workers";
import Inbox from "./index.js";

const messages = [{ role: "system", content: "Answer briefly." }, { role: "user", content: "Hi" }];
const chat = { messages, stream: false };
const stream = { messages, stream: true };
const search = query => ({ query, ai_search_options: { retrieval: { max_num_results: 2 } } });
const chunk = { id: "entry", type: "text", score: 0.9, text: "You have 30 days.", item: { key: "returns.md" } };
const seats = { id: "1", key: "seats.md", status: "completed", chunks_count: 1 };
const index = vectorCount => ({ dimensions: 2, vectorCount });
const nearest = { topK: 1, returnMetadata: "none" };
const billing = { id: "billing", score: 0.98 };
const top = { matches: [billing] };
const metadata = { slug: "receipt" };
const record = { id: "billing", values: [1, 0.1], metadata };
const vector = [1, 0.25];
const vectors = [
  { id: "exact", values: [Math.fround(0.1), 1] },
  { id: "billing", values: [Math.fround(0.4), Math.fround(0.4)] },
];

function run(model, inputs, reply, gateway) {
  const options = gateway ? { gateway: { id: gateway } } : {};
  const path = gateway ? "/ai-gateway/run" : "/run";
  return [`POST ${path} ${model}`, { inputs, options }, reply];
}

const calls = [
  ["GET /ai-api/models/search", { search: "embed" }, { result: [{ id: "1", name: "embed", description: "local" }] }],
  run("embed", { text: ["hi"] }, Error("gateway required")),
  run("embed", { text: ["hi", "bye"] }, { data: [[1, 0], [0, 1]] }),
  run("embed", { text: ["bad", "batch"] }, { data: [[1, 0], [0]] }),
  run("other", { prompt: "Hello" }, { response: "world" }),

  ["info", null, { id: "help-center", type: "r2", paused: false }],
  ["stats", null, { completed: 21, error: 2, queued: 0 }],
  ["search", search("returns"), { search_query: "return policy", chunks: [chunk] }],
  ["search", search("unknown"), Error("expected AI Search RPC failure for the unknown query")],
  ["search", search("invalid score"), { search_query: "bad", chunks: [{ ...chunk, score: 2 }] }],
  ["chatCompletions", chat, { chunks: [chunk], choices: [{ message: { role: "assistant", content: "30 days." } }] }],
  ["chatCompletions", stream, "data: 30 days.\n\n"],

  ["list", { page: 1, per_page: 50 }, { result: [] }],
  ["upload", { key: "seats.md", text: "A seat.", options: { metadata: { team: "desk" } } }, { id: "1", key: "seats.md" }],
  ["upload", { key: "seats.md", text: "Another.", options: { metadata: {} } }, { id: "1", key: "seats.md" }],
  ["list", { page: 1, per_page: 50 }, { result: [seats] }],
  ["list", { page: 1, per_page: 50, search: "seats.md" }, { result: [{ ...seats, id: "2", key: "old-seats.md" }, seats] }],
  ["delete", "1", null],
  ["list", { page: 1, per_page: 50, search: "seats.md" }, { result: [] }],

  run("chat", chat, { response: "hello" }),
  run("chat", stream, "data: hello\n\ndata: [DONE]\n\n", "demo"),
  run("embed", { text: ["hi"] }, { data: [vector] }, "demo"),

  ["POST /query", { vector, ...nearest }, top],
  ["GET /info", {}, index(2)],
  ["POST /getByIds", { ids: ["missing", "billing"] }, [record]],
  ["POST /query", { vectorId: "billing", ...nearest }, top],
  ["POST /query", { vector, topK: 2, returnMetadata: "all" },
    { matches: [{ ...billing, metadata }, { id: "unrelated", score: 0.1 }] }],
  ["POST /query", { vector: [1], ...nearest }, Error("wrong dimension")],
  ["POST /insert", [{ id: "partial", values: vector }, { id: "wrong", values: [Math.fround(0.2)] }], Error("wrong dimension")],
  ["GET /info", {}, index(2)],
  ["POST /insert", vectors, { mutationId: "inserted" }],
  ["GET /info", {}, index(3)],
  ["POST /getByIds", { ids: ["billing"] }, [record]],
  ["POST /upsert", [{ id: "exact", values: vector, metadata: {} }], { mutationId: "updated" }],
  ["POST /query", { vector, ...nearest }, { matches: [{ id: "exact", score: 1 }] }],
  ["POST /deleteByIds", { ids: ["exact"] }, { mutationId: "deleted" }],
  ["POST /getByIds", { ids: ["exact"] }, []],
  ["POST /query", { vector, ...nearest }, top],

  run("binary", "hi", new Uint8Array([0, 128, 255])),
  run("denied", "hi", Error("quota exceeded")),
];

function same(actual, expected) {
  if (actual === expected) return true;
  if (!actual || !expected || typeof actual !== "object" || typeof expected !== "object") return false;
  return Array.isArray(actual) === Array.isArray(expected)
    && Object.keys(actual).length === Object.keys(expected).length
    && Object.keys(expected).every(key => Object.hasOwn(actual, key) && same(actual[key], expected[key]));
}

let next = 0;
let mismatch;
function expect(method, actual) {
  const [expected, args, reply] = calls[next++] ?? [];
  if (method !== expected || !same(actual, args)) {
    mismatch ??= Error(`Call ${next} expected ${expected} ${JSON.stringify(args)}, got ${method} ${JSON.stringify(actual)}`);
    throw mismatch;
  }
  return reply;
}

class Items extends RpcTarget {
  async upload(key, content, options) {
    return expect("upload", { key, text: await new Response(content).text(), options });
  }
  list(asked) { return expect("list", asked); }
  delete(id) { return expect("delete", id); }
}

export class Backend extends WorkerEntrypoint {
  get items() { return new Items(); }
  info() { return expect("info", null); }
  stats() { return expect("stats", null); }
  search(args) {
    const reply = expect("search", args);
    if (reply instanceof Error) throw reply;
    return reply;
  }
  chatCompletions(args) {
    const reply = expect("chatCompletions", args);
    return args.stream ? new Response(reply).body : reply;
  }
  async fetch(request) {
    const url = new URL(request.url);
    const model = request.headers.get("cf-consn-model-id");
    const method = `${request.method} ${url.pathname}` + (model ? " " + model : "");
    let args;
    if (request.method === "GET") {
      args = Object.fromEntries(url.searchParams);
    } else if (request.headers.get("content-type") === "application/x-ndjson") {
      const body = new TextDecoder().decode(await request.arrayBuffer());
      args = body.trim().split("\n").map(line => JSON.parse(line));
    } else {
      args = await request.json();
    }
    const reply = expect(method, args);
    if (reply instanceof Error) return Response.json({ error: reply.message }, { status: 400 });
    if (typeof reply === "string" || reply instanceof Uint8Array) return new Response(reply);
    return Response.json(reply);
  }
}

export default class extends Inbox {
  async test() {
    const response = await this.fetch(new Request("https://test.invalid/", { method: "POST", body: "test" }));
    if (mismatch) throw mismatch;
    if (next !== calls.length) throw Error(`Received ${next} of ${calls.length} calls`);
    if (response.status !== 200 || await response.text() !== "ok") throw Error("The release handler failed");
    console.log("The production Wasm matched the Workers AI, AI Search and Vectorize test contracts.");
  }
}
