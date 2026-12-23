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
    throw new Error(`No recorded call for ${service} with these arguments. Add it to ${fixtureFile}.`);
  }
  if ("error" in call) throw new Error(call.error);
  if ("bytes" in call) return new Response(new Uint8Array(call.bytes)).body;
  return structuredClone(call.output);
}

class LocalFiles {
  held = new Map();

  async upload(key, content) {
    await new Response(content).arrayBuffer();
    const file = { id: crypto.randomUUID(), key, status: "completed" };
    this.held.set(key, file);
    return { id: file.id, key };
  }

  async list({ page = 1, per_page = 20, search = "" }) {
    const found = [...this.held.values()].filter((file) => file.key.includes(search));
    const result = found.slice((page - 1) * per_page, page * per_page);
    return { result, result_info: { count: result.length, total_count: found.length, page, per_page } };
  }

  async delete(id) {
    const file = [...this.held.values()].find((file) => file.id === id);
    if (!file) throw new Error("Unknown AI Search item");
    this.held.delete(file.key);
  }
}

class LocalSearch {
  constructor(name) {
    this.calls = Object.hasOwn(fixtures.searches, name) ? fixtures.searches[name] : [];
    this.items = new LocalFiles();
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
    return reply(call, model);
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

// workers-rs hands out an AI client only for an object whose constructor is named `Ai`.
// https://docs.rs/worker/0.9.0/src/worker/ai.rs.html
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
