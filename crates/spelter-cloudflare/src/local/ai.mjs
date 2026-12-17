import Handler from "./handler.js";
export * from "./handler.js";

function same(a, b) {
  if (a === b) return true;
  if (!a || !b || typeof a !== "object" || typeof b !== "object") return false;
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  const keys = Object.keys(a);
  return keys.length === Object.keys(b).length &&
    keys.every((k) => Object.hasOwn(b, k) && same(a[k], b[k]));
}

function reply(call, service) {
  if (!call) {
    throw new Error("No matching local " + service + " call. Set SPELTER_AI_FIXTURES to a JSON fixture file.");
  }
  if ("error" in call) throw new Error(call.error);
  if ("bytes" in call) return new Response(new Uint8Array(call.bytes)).body;
  return structuredClone(call.output);
}

class LocalSearch {
  constructor(name) {
    this.calls = Object.hasOwn(fixtures.searches, name) ? fixtures.searches[name] : [];
  }

  async call(method, input = null) {
    return reply(this.calls.find((c) => c.method === method && same(c.input, input)), "AI Search");
  }

  info() { return this.call("info"); }
  stats() { return this.call("stats"); }
  search(input) { return this.call("search", input); }
  chatCompletions(input) { return this.call("chatCompletions", input); }
}

class Ai {
  async run(model, input, options) {
    const gateway = options?.gateway?.id ?? null;
    const call = fixtures.calls.find((c) =>
      c.model === model && c.gateway === gateway && same(c.input, input));
    return reply(call, "Workers AI");
  }

  async models(filter = {}) {
    const supported = ["search", "author", "task", "page", "per_page"];
    if (Object.keys(filter).some((key) => !supported.includes(key))) {
      throw new Error("Unsupported filter for the local Workers AI catalog");
    }
    const matches = fixtures.models.filter((m) =>
      (!filter.search || m.name.includes(filter.search)) &&
      (!filter.author || m.name.split("/")[1] === filter.author) &&
      (!filter.task || m.task?.name === filter.task));
    const count = filter.per_page ?? matches.length;
    const start = ((filter.page ?? 1) - 1) * count;
    return structuredClone(matches.slice(start, start + count));
  }
}

// Exact cosine similarity, scoped to this local isolate. Writes are immediately
// visible and reset on reload. Remote Vectorize indexing is asynchronous.
class LocalIndex {
  constructor(seed) {
    this.dimensions = seed?.dimensions;
    this.vectors = new Map(seed?.vectors.map((v) => [v.id, v]));
  }

  requireIndex() {
    if (!this.dimensions) throw new Error("Missing local Vectorize fixture for this binding");
  }

  check(values) {
    this.requireIndex();
    if (values.length !== this.dimensions || !values.every(Number.isFinite) || !Math.hypot(...values)) {
      throw new Error("Invalid vector for local cosine index");
    }
  }

  async describe() {
    this.requireIndex();
    return { dimensions: this.dimensions, vectorCount: this.vectors.size };
  }

  async getByIds(ids) {
    this.requireIndex();
    return structuredClone(ids.filter((id) => this.vectors.has(id)).map((id) => this.vectors.get(id)));
  }

  async queryById(id, options) {
    this.requireIndex();
    if (!this.vectors.has(id)) throw new Error("Unknown vector ID");
    return this.query(this.vectors.get(id).values, options);
  }

  async query(values, { topK, returnMetadata }) {
    this.check(values);
    const length = Math.hypot(...values);
    const ranked = Array.from(this.vectors.values(), (v) => {
      const dot = values.reduce((sum, x, i) => sum + x * v.values[i], 0);
      const score = dot / (length * Math.hypot(...v.values));
      const result = { id: v.id, score };
      if (returnMetadata === "all" && v.metadata) result.metadata = structuredClone(v.metadata);
      return result;
    });
    const matches = ranked.sort((a, b) => b.score - a.score).slice(0, topK);
    return { count: matches.length, matches };
  }

  async insert(vectors) {
    return this.write(vectors, false);
  }

  async upsert(vectors) {
    return this.write(vectors, true);
  }

  write(vectors, replace) {
    for (const { values } of vectors) this.check(values);
    for (const v of vectors) {
      if (replace || !this.vectors.has(v.id)) this.vectors.set(v.id, structuredClone(v));
    }
    return { mutationId: crypto.randomUUID() };
  }

  async deleteByIds(ids) {
    this.requireIndex();
    for (const id of ids) this.vectors.delete(id);
    return { mutationId: crypto.randomUUID() };
  }
}

// workers-rs checks the constructor name before handing out a client.
Object.defineProperty(Ai, "name", { value: "Ai" });
const local = Object.create(null);
for (const name of bindings.indexes) {
  local[name] = new LocalIndex(Object.hasOwn(fixtures.indexes, name) ? fixtures.indexes[name] : null);
}
for (const name of bindings.searches) local[name] = new LocalSearch(name);
if (bindings.ai) local[bindings.ai] = new Ai();
export default class extends Handler {
  constructor(ctx, env) {
    super(ctx, { ...env, ...local });
  }
}
