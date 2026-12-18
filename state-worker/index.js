// One protected GitHub environment, one stage and one D1 binding.
// SQL and Cloudflare credentials never cross the client boundary.
import { createRemoteJWKSet, jwtVerify } from "jose"
import queries from "../crates/spelter-cloudflare/src/remote/d1/queries.json" with { type: "json" }

const issuer = "https://token.actions.githubusercontent.com"
const keys = createRemoteJWKSet(new URL(issuer + "/.well-known/jwks"))
const operations = new Map([
  ["read", 2], ["read_locked", 3], ["claim", 3], ["write", 4], ["release", 3],
])

async function authorized(request, env, keySet) {
  const match = /^Bearer ([^ ]+)$/.exec(request.headers.get("authorization"))
  if (!match) return false
  try {
    const { payload: token } = await jwtVerify(match[1], keySet, {
      issuer,
      audience: new URL(request.url).origin,
      algorithms: ["RS256"],
      maxTokenAge: "5m",
      requiredClaims: ["exp", "nbf", "iat", "repository", "repository_id",
        "repository_owner_id", "ref", "ref_type", "workflow_ref", "environment", "event_name"],
    })
    return token.repository === env.REPOSITORY &&
      token.repository_id === env.REPOSITORY_ID &&
      token.repository_owner_id === env.OWNER_ID &&
      token.ref === "refs/heads/main" &&
      token.ref_type === "branch" &&
      token.workflow_ref === env.REPOSITORY + "/.github/workflows/deploy.yml@refs/heads/main" &&
      token.environment === "production" &&
      ["push", "workflow_dispatch"].includes(token.event_name)
  } catch {
    return false
  }
}

function valid({ op, params }, env) {
  if (!operations.has(op) || !Array.isArray(params) ||
      params.length !== operations.get(op) ||
      !params.every(p => typeof p === "string")) return false
  const [stack, stage, owner, data] = params
  if (stack !== env.STACK || stage !== env.STAGE) return false
  if (op !== "read" && !/^[0-9a-f]{32}$/.test(owner)) return false
  if (op === "write") {
    const archive = JSON.parse(data)
    if (archive.format !== (archive.key ? "protected-v3" : 1) || archive.stack !== stack || archive.stage !== stage ||
        !archive.rows || Array.isArray(archive.rows) ||
        typeof archive.rows !== "object") return false
    if (Object.hasOwn(archive, "key") && !archive.key) return false
    if ((archive.key || Object.keys(archive.rows).length === 0) &&
        (!archive.key || typeof archive.key.source !== "string" ||
         !Number.isSafeInteger(archive.key.wrapped_at) || archive.key.payload == null)) return false
  }
  return true
}

function error(status) {
  return Response.json({ success: false }, { status })
}

export async function handle(request, env, keySet) {
  if (request.method !== "POST" || new URL(request.url).pathname !== "/v1") return error(404)
  if (!await authorized(request, env, keySet)) return error(401)
  let body
  try {
    body = await request.json()
    if (!valid(body, env)) return error(400)
  } catch {
    return error(400)
  }
  try {
    const { op, params } = body
    // The stored envelope is the protection record. SQLite checks it,
    // the owner and the last-row rule together. Only the direct D1 client
    // has authority to rotate or rewrap. Never accept an override from CI.
    const sql = queries[op === "write" ? "worker_write" : op]
    const result = await env.DB.prepare(sql).bind(...params).all()
    if (!result.success) return error(500)
    if (op === "write" && !result.results.length) {
      // Classify a rejected write without disclosing any other lock ID.
      const current = await env.DB.prepare(queries.read_locked).bind(...params.slice(0, 3)).all()
      if (!current.success) return error(500)
      if (current.results.length) return error(409)
    }
    // Only the local administrator can discover another session's lock ID.
    const results = op === "read" ? result.results.map(({data}) => ({data})) : result.results
    return Response.json({ success: true, result: [{ success: true, results }] },
      { headers: { "cache-control": "no-store" } })
  } catch {
    return error(500)
  }
}

export default {
  fetch(request, env) { return handle(request, env, keys) },
}
