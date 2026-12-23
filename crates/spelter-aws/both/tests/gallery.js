import assert from "node:assert";

const held = new Map();
let busy = 0;
let log = [];

const refused = (code, status) =>
  new Response(`<Error><Code>${code}</Code><Message>no &amp; no</Message></Error>`, { status });

function list(query) {
  const all = [...held.keys()].sort().filter((key) => key.startsWith(query.get("prefix")));
  const from = Number(atob(query.get("continuation-token") ?? btoa("0")));
  const written = (key) => encodeURIComponent(key).replace(/%20/g, "+");
  const keys = all.slice(from, from + 2).map((key) => `<Contents><Key>${written(key)}</Key></Contents>`);
  const more = from + 2 < all.length;
  const next = more ? `<NextContinuationToken>${btoa(String(from + 2))}</NextContinuationToken>` : "";
  return new Response(`<ListBucketResult>${keys.join("")}${next}</ListBucketResult>`);
}

const sum = (bytes) => {
  let crc = ~0;
  for (const byte of bytes) {
    crc ^= byte;
    for (let bit = 0; bit < 8; bit++) crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0);
  }
  return ~crc >>> 0;
};

const frame = (event, json) => {
  const text = (value) => [value.length >> 8, value.length & 255, ...new TextEncoder().encode(value)];
  const header = (name, value) => [...text(name).slice(1), 7, ...text(value)];
  const headers = [...header(":event-type", event), ...header(":message-type", "event")];
  const body = new TextEncoder().encode(JSON.stringify(json));
  const frame = new Uint8Array(headers.length + body.length + 16);
  const view = new DataView(frame.buffer);
  view.setUint32(0, frame.length);
  view.setUint32(4, headers.length);
  view.setUint32(8, sum(frame.subarray(0, 8)));
  frame.set(headers, 12);
  frame.set(body, 12 + headers.length);
  view.setUint32(frame.length - 4, sum(frame.subarray(0, -4)));
  return frame;
};

let goOn;

function asked(path) {
  if (path.endsWith("/converse")) {
    const message = { role: "assistant", content: [{ text: "Hel" }, { text: "lo" }] };
    return Response.json({ output: { message }, stopReason: "end_turn", usage: {} });
  }
  const said = (text) => frame("contentBlockDelta", { contentBlockIndex: 0, delta: { text } });
  const [first, second] = [said("Hel"), said("lo")];
  const read = new Promise((resolve) => (goOn = resolve));
  return new Response(new ReadableStream({
    async start(to) {
      to.enqueue(first);
      to.enqueue(second.slice(0, 20));
      await read;
      to.enqueue(second.slice(20));
      to.enqueue(frame("messageStop", { stopReason: "end_turn" }));
      to.close();
    },
  }));
}

export const aws = {
  async fetch(request) {
    const url = new URL(request.url);
    const body = await request.arrayBuffer();
    const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", body));
    const hash = request.headers.get("x-amz-content-sha256");
    if (hash !== null) assert.strictEqual(hash, digest.toHex());
    const cache = request.headers.get("cache-control");
    log.push(`${request.method} ${request.url} ${cache} ${hash !== null} ${request.redirect}`);
    if (busy > 0) {
      busy -= 1;
      if (url.host.startsWith("photos.")) return refused("SlowDown", 503);
      return Response.json({ __type: "x#ThrottlingException", message: "no" }, { status: 400 });
    }
    const json = () => JSON.parse(new TextDecoder().decode(body));
    if (url.host.startsWith("bedrock-runtime.")) {
      assert.deepStrictEqual(json(), { messages: [{ role: "user", content: [{ text: "why" }] }] });
      return asked(url.pathname);
    }
    if (url.host.startsWith("sqs.")) return Response.json({ MessageId: JSON.parse(json().MessageBody).key });
    if (url.host.startsWith("lambda.")) {
      if (json().key !== "bad") return Response.json(42);
      const failed = { errorType: "NotFound", errorMessage: "no such photo" };
      return Response.json(failed, { headers: { "x-amz-function-error": "Unhandled" } });
    }
    if (url.searchParams.has("list-type")) return list(url.searchParams);
    const key = decodeURIComponent(url.pathname.slice(1));
    if (key === "denied") return refused("AccessDenied", 403);
    if (key === "moved") return Response.redirect("https://elsewhere.example/", 307);
    if (key === "unsigned") throw new Error("aws_assume_role_denied: AccessDenied");
    if (request.method === "PUT") return held.set(key, body) && new Response(null);
    if (request.method === "DELETE") return held.delete(key) && new Response(null, { status: 204 });
    return held.has(key) ? new Response(held.get(key)) : refused("NoSuchKey", 404);
  },
};

export default {
  async test(_, env) {
    const ask = async (method, path, status, said, body) => {
      const answer = await env.GALLERY.fetch(`https://gallery.example/${path}`, { method, body });
      assert.deepStrictEqual([answer.status, await answer.text()], [status, said], `${method} ${path}`);
      const sent = log;
      log = [];
      return sent;
    };
    const s3 = "https://photos.s3.eu-north-1.amazonaws.com";
    const sqs = "https://sqs.eu-north-1.amazonaws.com";
    const lambda = "https://lambda.eu-north-1.amazonaws.com/2015-03-31/functions";

    assert.deepStrictEqual(await ask("GET", "a%20cat", 404, "missing"), [`GET ${s3}/a%20cat no-cache false manual`]);
    assert.deepStrictEqual(await ask("PUT", "a%20cat", 200, "a cat", "h\u00e9"), [
      `PUT ${s3}/a%20cat null false manual`,
      `POST ${sqs}/ null true manual`,
    ]);
    const [kept] = await ask("PUT", "kept", 200, "kept", "1");
    assert.strictEqual(kept, `PUT ${s3}/kept max-age=60 false manual`);
    await ask("GET", "a%20cat", 200, "h\u00e9");
    await ask("PUT", "a/x", 200, "a/x", "1");
    await ask("PUT", "a/y", 200, "a/y", "1");
    assert.strictEqual((await ask("GET", "a*", 200, "a cat a/x a/y")).length, 2);
    await ask("DELETE", "a/x", 200, "gone");
    await ask("GET", "a*", 200, "a cat a/y");
    const arn = encodeURIComponent("arn:aws:lambda:eu-north-1:1:function:resize:live");
    assert.deepStrictEqual(await ask("POST", "kept", 200, "42"), [`POST ${lambda}/${arn}/invocations null true manual`]);
    const failed = "the handler failed (NotFound): Resize failed (Unhandled): no such photo";
    await ask("POST", "bad", 502, failed);
    await ask("GET", "denied", 502, "getting s3://photos/denied: AccessDenied: no & no");
    await ask("GET", "moved", 502, "getting s3://photos/moved: S3 answered 307 Temporary Redirect");
    for (const [method, answer] of [["GET", "1"], ["POST", "42"]]) {
      busy = 2;
      const [first, second, third, ...more] = await ask(method, "kept", 200, answer);
      assert.deepStrictEqual([second, third, more], [first, first, []]);
    }
    const bedrock = "https://bedrock-runtime.eu-north-1.amazonaws.com/model/eu.amazon.nova-micro-v1%3A0";
    assert.deepStrictEqual(await ask("POST", "ask/why", 200, "Hello"), [`POST ${bedrock}/converse null true manual`]);
    const streamed = await env.GALLERY.fetch("https://gallery.example/ask/why");
    assert.strictEqual(streamed.headers.get("content-type"), "text/plain; charset=utf-8");
    const pieces = streamed.body.pipeThrough(new TextDecoderStream()).getReader();
    assert.strictEqual((await pieces.read()).value, "Hel");
    goOn();
    assert.strictEqual((await pieces.read()).value, "lo");
    assert.strictEqual((await pieces.read()).done, true);
    assert.deepStrictEqual(log.splice(0), [`POST ${bedrock}/converse-stream null true manual`]);

    busy = 3;
    const slow = "getting s3://photos/kept: SlowDown: no & no";
    assert.strictEqual((await ask("GET", "kept", 502, slow)).length, 3);
    assert.strictEqual(busy, 0);
    const unsigned = "getting s3://photos/unsigned: the other cloud did not let this Worker take its role: aws_assume_role_denied: AccessDenied";
    await ask("GET", "unsigned", 502, unsigned);
  },
};
