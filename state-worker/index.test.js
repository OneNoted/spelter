import { test } from "node:test"
import assert from "node:assert/strict"
import { DatabaseSync } from "node:sqlite"
import { generateKeyPair, SignJWT } from "jose"
import { handle } from "./index.js"
import queries from "../crates/spelter-cloudflare/src/remote/d1/queries.json" with { type: "json" }

const db = new DatabaseSync(":memory:")
db.exec(queries.init)
const env = {
  REPOSITORY: "acme/site", REPOSITORY_ID: "23", OWNER_ID: "42", STACK: "site", STAGE: "prod",
  DB: { prepare(sql) {
    return { bind(...args) {
      // D1 binds ?1 to the first argument even when ?2 appears first in the SQL.
      // https://developers.cloudflare.com/d1/worker-api/prepared-statements/#bind
      const params = Object.fromEntries(args.map((v, i) => ["?" + (i + 1), v]))
      return { all: () => ({ success: true, results: db.prepare(sql).all(params) }) }
    } }
  } },
}
const { privateKey, publicKey } = await generateKeyPair("RS256")
const origin = "https://state.acme.workers.dev"
const time = Math.floor(Date.now()/1000)
async function token(overrides = {}, key = privateKey) {
  return new SignJWT({
    repository: env.REPOSITORY, repository_id: env.REPOSITORY_ID,
    repository_owner_id: env.OWNER_ID, environment: "production",
    ref: "refs/heads/main", ref_type: "branch", event_name: "push",
    workflow_ref: env.REPOSITORY + "/.github/workflows/deploy.yml@refs/heads/main",
    iss: "https://token.actions.githubusercontent.com", aud: origin,
    iat: time, exp: time + 300, nbf: time - 5, ...overrides,
  }).setProtectedHeader({ alg: "RS256" }).sign(key)
}
const jwt = await token()
const stage = [env.STACK, env.STAGE]
const owner = "a".repeat(32), other = "b".repeat(32)
function request(op, params, bearer = jwt) {
  return handle(new Request(origin + "/v1", { method: "POST",
    headers: { authorization: "Bearer " + bearer }, body: JSON.stringify({ op, params }) }), env, publicKey)
}
test("checks the signature, audience, freshness, repository identity and workflow", async () => {
  const forged = await generateKeyPair("RS256")
  for (const bad of [await token({}, forged.privateKey), "", "invalid"]) {
    assert.equal((await request("read", stage, bad)).status, 401)
  }
  for (const claim of [{ iss: "another" }, { aud: origin + ".evil" }, { iat: time - 600 },
    { exp: time - 60 }, { nbf: time + 100 }, { environment: "staging" }, { event_name: "pull_request" },
    { workflow_ref: "another" }, { ref: "refs/heads/other" }, { ref_type: "tag" },
    { repository: "fork/site" }, { repository_id: "99" }, { repository_owner_id: "100" }]) {
    assert.equal((await request("read", stage, await token(claim))).status, 401, JSON.stringify(claim))
  }
})
test("rejects cross-stage access, SQL, ownerless writes and resets", async () => {
  for (const [op, args] of [["init", []], ["stages", ["site"]], ["constructor", stage],
    ["read", ["another", "prod"]], ["read", ["site", "preview"]], ["claim", [...stage, 2]],
    ["write", [...stage, owner, ""]], ["write", [...stage, owner, "{}"]], ["release", stage]]) {
    assert.equal((await request(op, args)).status, 400)
  }
})
test("the SQL fences every write, hides the owner and releases by exact ID", async () => {
  async function run(op, ...args) {
    const response = await request(op, [...stage, ...args])
    assert.equal(response.status, 200)
    return (await response.json()).result[0].results
  }
  const data = JSON.stringify({ format: 1, stack: "site", stage: "prod", rows: { Site: {} } })
  assert.deepEqual(await run("claim", owner), [{owner}])
  assert.deepEqual(await run("claim", other), [])
  assert.deepEqual(await run("read_locked", other), [])
  assert.deepEqual(await run("write", other, data), [])
  const keyOnly = JSON.stringify({ format: "protected-v3", stack: "site", stage: "prod", rows: {},
    key: { source: "raw", wrapped_at: 1, payload: "wrapped" } })
  for (const bad of [{...JSON.parse(keyOnly), format: 1}, {...JSON.parse(data), format: "protected-v3"}]) {
    assert.equal((await request("write", [...stage, owner, JSON.stringify(bad)])).status, 400)
  }
  const nullKey = JSON.stringify({ ...JSON.parse(data), key: null })
  assert.equal((await request("write", [...stage, owner, nullKey])).status, 400)
  const duplicate = data.replace('"format":1', '"format":1,"format":1')
  assert.equal((await request("write", [...stage, owner, duplicate])).status, 409)
  assert.deepEqual(await run("read"), [{data: null}])
  assert.deepEqual(await run("write", owner, keyOnly), [{owner}])
  assert.deepEqual(await run("read"), [{data: keyOnly}])
  const protectedData = JSON.stringify({ ...JSON.parse(keyOnly), rows: { Site: {} } })
  const replaced = JSON.stringify({ ...JSON.parse(protectedData),
    key: { source: "raw", wrapped_at: 1, payload: "different" } })
  assert.deepEqual(await run("write", owner, protectedData), [{owner}])
  assert.deepEqual(await run("read_locked", owner), [{data: protectedData, owner}])
  for (const refused of [data, replaced, keyOnly]) {
    assert.equal((await request("write", [...stage, owner, refused])).status, 409)
    assert.deepEqual(await run("read"), [{data: protectedData}])
  }
  assert.deepEqual(await run("release", other), [])
  assert.deepEqual(await run("release", owner), [{stage:"prod"}])
  assert.deepEqual(await run("claim", other), [{owner:other}])
  assert.deepEqual(await run("write", owner, data), [])
  assert.equal((await request("write", [...stage, other, data])).status, 409)
  assert.deepEqual(await run("release", other), [{stage:"prod"}])
})
