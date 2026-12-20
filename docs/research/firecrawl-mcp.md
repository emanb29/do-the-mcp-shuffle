# Research: Firecrawl hosted MCP behaviour, keyless Quota and exhaustion signals

Answers issue #7. Feeds #3 (Quota tracking) and #4 (affinity for stateful calls).

**Method.** Read Firecrawl's public docs and the source of its open-source MCP
server, `firecrawl/firecrawl-mcp-server` at commit
[`ea0bad1`](https://github.com/firecrawl/firecrawl-mcp-server/tree/ea0bad168a7f42a89092c698315457594ab30beb)
(package `firecrawl-mcp` 3.46.0, December 2026), plus the JS SDK it depends on
(`firecrawl` 4.61.0 from npm). No live calls were made to any Firecrawl endpoint, and
no account figures are recorded here.


## Caveat: the hosted service is only partly open

The hosted endpoints run this server with deployment hooks
([`src/service/index.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/service/index.ts) says it holds "deployment-specific
behaviour of the Firecrawl-operated MCP service"). But the open hosted `authenticate`
hook *rejects* requests with no credential
([`src/service/auth.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/service/auth.ts), `authenticateRequest`). So the code
that admits **keyless** sessions on `https://mcp.firecrawl.dev/v2/mcp`, decides
eligibility and tells the API which client IP to count against, is not public. The
core server exposes hooks for exactly that (`authenticate` returning
`authType: 'keyless'`, `beforeKeylessRequest`, `outboundRequest` headers;
[`src/server.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/server.ts) `FirecrawlMcpServerHooks`). Everything downstream
of that (how a 429 becomes a tool result) is in the open core and tested.

The hosted deployment can also run a different version than the repo's HEAD. Treat
exact message strings as observed at this commit, not as a contract.

## Endpoints and auth

| Surface | URL | Auth |
|---|---|---|
| Keyless | `https://mcp.firecrawl.dev/v2/mcp` | No credential at all |
| API key | `https://mcp.firecrawl.dev/v2/mcp` (same URL) | `Authorization: Bearer <key>`; `x-firecrawl-api-key` / `x-api-key` also accepted |
| OAuth (account) | `https://mcp.firecrawl.dev/v2/mcp-oauth` | MCP OAuth, `fco_…` access tokens |
| Search-only | `https://mcp.firecrawl.dev/v2/mcp-search` | OAuth; fixed set of 12 tools |

Sources: [README "Hosted MCP"](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/README.md),
[docs: MCP server](https://docs.firecrawl.dev/mcp-server),
[docs: keyless](https://docs.firecrawl.dev/mcp-server/keyless.md). Never put the key
in the URL (README).

- Transport is **streamable HTTP, started `stateless: true`** for every hosted
  surface ([`src/index.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/index.ts)). There is no MCP session state on the
  server side to pin a Client to.
- Keyless and keyed are the **same URL**. A Backend's identity is "URL + credential",
  not the URL alone.
- An *invalid* key on `/v2/mcp` does not fail the connection. The session is admitted
  with a `credentialError`, lists only the three keyless tools, and every call returns
  an `isError` result with text starting "The Firecrawl API key is invalid or revoked."
  ([`src/service/tool-guard.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/service/tool-guard.ts),
  [`src/recovery.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/recovery.ts)). The OAuth and search surfaces return a
  hard HTTP 401 instead.

## Tool lists

- **Keyless:** exactly `firecrawl_scrape`, `firecrawl_search`, `firecrawl_parse`
  (`KEYLESS_TOOL_NAMES` in [`src/recovery.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/recovery.ts); README; docs).
  Keyless `firecrawl_search` strips the search `id` from results
  ([`src/server.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/server.ts), search tool).
- **API key:** the full profile. The README says 34 tools with default settings, but the
  list varies per session. Feedback tools can be turned off. Some tools (Alexandria, Vault,
  monitors) depend on team entitlements or rollout cohorts. The keyless three are a
  subset of it, by name.
- The tool list is **per session**, so `tools/list` must be fetched with the Backend's
  own credential. A keyless Backend and a keyed Backend at the same URL list different
  tools.

## Keyless Quota

From [docs: rate limits](https://docs.firecrawl.dev/rate-limits) and
[docs: billing](https://docs.firecrawl.dev/billing.md):

- Keyed on **IP address**: "capped per IP address per day by **two limits**", a daily
  request cap and a daily credit cap. Exceeding either returns HTTP 429 from the API.
- Heavier options (for example JSON extraction) use the credit cap faster. So the Quota
  is not a simple call count.
- No numbers are recorded here.

Source agrees: the API's 429 body carries `reason: "requests" | "credits"`
(`keylessQuotaReason` in [`src/recovery.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/recovery.ts)), and a code comment
says use without an account "is capped per IP each day".

**Could not establish:**

- **Reset time.** The docs say "per day" but name no reset instant for keyless. The Gov
  and Research indexes say "Counts reset at 00:00 UTC". The keyless tier does not say
  this. The 429 body can carry `retry_after_seconds`, but see below: it does not reach
  an MCP Client.
- **Which IP counts on the hosted endpoint.** The hosted MCP server calls the API
  itself. The code that forwards the caller's IP (or another identity) is not public.
  The working assumption is that it is the IP that connects to `mcp.firecrawl.dev`.
  For a remote Shuffle, that is Shuffle's egress IP, shared by all its Clients.
  Unverified.
- **Whether a rolling window or a fixed day is used.** Not documented.

## How keyless Quota exhaustion is signalled

Path: API answers 429 → `keylessPost` throws a `UserError` with a recovery payload
([`src/server.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/server.ts) `keylessPost`, [`src/recovery.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/recovery.ts)
`recoveryPayload`) → the tool result is rendered.

What the **Client** receives:

- An ordinary JSON-RPC **success** (HTTP 200) whose `CallToolResult` has
  **`isError: true`** and one text block. There is no JSON-RPC error and no HTTP error
  status at the MCP layer.
- The text begins with one of two fixed English sentences:
  - `reason` is `requests` or `credits` (code `KEYLESS_QUOTA_EXHAUSTED`):
    **"Firecrawl's daily limit without an account was reached."**
  - 429 with no known reason (code `KEYLESS_LIMIT_REACHED`; may be transient):
    **"Firecrawl limited this request made without an account."**
  Both continue with a sign-up "Fix" text and a signup link.
- The machine code (`KEYLESS_QUOTA_EXHAUSTED` etc.), `retry_after_seconds` and
  `signup_url` are in the payload, but **they do not reach the Client**. The
  server trims `structuredContent` on errors down to keys the tool's `outputSchema`
  declares (`deliverError` in [`src/server.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/server.ts); rationale in
  [`src/tool-output.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/tool-output.ts) header). The repo's own test pins the
  result: `firecrawl_scrape` returns `structuredContent: { message: <same text> }`, and
  `firecrawl_search` returns no `structuredContent`
  ([`tests/mcp-error-output-schema.test.mjs`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/tests/mcp-error-output-schema.test.mjs)).

Other keyless refusals that use the same `isError`-plus-text shape (source:
[`src/recovery.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/recovery.ts)):

- "This tool needs a Firecrawl account." Shown for a non-keyless tool.
- "Anonymous keyless access is unavailable for this request." Shown when the hosted
  eligibility check refuses. That check is closed source.
- "The anonymous keyless eligibility check is temporarily unavailable. Retry shortly."

**Is it stable enough to detect by machine?** Only by text match today. The sentences
are pinned by Firecrawl's own tests and documented intent ("end your final answer with
the line it provides"). But they are prose, not a contract, and could change with any
release. Recommended detector: `isError == true` and the text starts with one of the two
sentences above. Also treat a text containing `utm_source=keyless` as a secondary
signal. If neither matches, treat the result as an ordinary error. Raise this upstream:
a declared `code` key in the output schemas would make it robust.

## How API-key credit exhaustion is signalled

From [docs: billing](https://docs.firecrawl.dev/billing.md): when credits run out (free
plan, or paid without pay-as-you-go), credit-consuming requests return **HTTP 402**
until the monthly reset or the next billing cycle. With pay-as-you-go on, the API
charges a top-up and continues, and no signal is sent.

What the Client receives (test: [`tests/mcp-error-output-schema.test.mjs`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/tests/mcp-error-output-schema.test.mjs),
mapping: [`src/core-http-error.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/core-http-error.ts)):

- Again JSON-RPC success, **`isError: true`**, and text
  `Tool '<name>' execution failed: <API message>`. The API message in the test fixture is
  "Insufficient credits to perform this request. …".
- For tools that go through the SDK (e.g. `firecrawl_scrape`):
  **`structuredContent: { success: false, error: { code: "insufficient_credits", status: 402, message } }`**.
  `code` is the API's own code when it sends one, otherwise a name for the status. This
  part is machine-readable.
- For some tools (the test uses `firecrawl_crawl`), `structuredContent` is dropped, and
  only the text remains.
- The keyed per-minute rate limit is the same shape with `code: "rate_limited"`,
  `status: 429` and an optional `retryAfterSeconds`. This is **not** Quota exhaustion:
  it clears within a minute, per [docs: rate limits](https://docs.firecrawl.dev/rate-limits).
- A rejected key (401) becomes the `CREDENTIAL_INVALID` text "The Firecrawl API key is
  invalid or revoked." ([`src/recovery.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/recovery.ts) `runWithCredentialRecovery`).
- The SDK retries only HTTP 502 internally (`firecrawl` 4.61.0 `HttpClient.request`).
  So 402 and 429 surface on the first try.

## Backend-side state across calls

There is no MCP-session state (stateless transport). The state that does exist lives in the
**Firecrawl account (team) behind the credential**. A follow-up call must therefore go to
a Backend with the same credential, not just any Backend that lists the tool.

| Flow | Handle | First call → follow-up | Available keyless? |
|---|---|---|---|
| Hosted parse of a local file | `uploadRef` | `firecrawl_parse{filePath}` → upload → `firecrawl_parse{uploadRef}` | **Yes** |
| Crawl | job `id` | `firecrawl_crawl` → `firecrawl_check_crawl_status` | No |
| Agent | job id, `threadId` | `firecrawl_agent` → `firecrawl_agent_status` (and threaded follow-ups) | No |
| Browser interact | `scrapeId` | `firecrawl_scrape` / `firecrawl_interact` → `firecrawl_interact` / `firecrawl_interact_stop` | No (`interact` needs a key) |
| Batch jobs, monitors | job / monitor ids | `firecrawl_job_*`, `firecrawl_monitor_*` | No |
| Search feedback | search `id` | `firecrawl_search` → feedback tool | No (id stripped for keyless) |
| MCP Tasks (protocol 2026-07-28) | task id | `firecrawl_crawl` / `firecrawl_agent` as tasks → `tasks/get` / `tasks/cancel` | No |

Sources: [`src/server.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/server.ts) (parse two-phase flow, crawl/agent/interact
tools, keyless search), [README](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/README.md) (crawl, interact, parse sections),
[`src/tasks.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/tasks.ts).

- **The only stateful flow inside the keyless tool set is the two-phase hosted parse.**
  If phase 1 runs keyless and Quota runs out before phase 2, the fallback Backend
  receives an `uploadRef` minted under a different identity. Whether that works is
  **unknown**: it depends on how the API scopes upload refs, and that is not public.
- `conversationId` / `objective`: the open-source server *accepts and drops* these
  on several tools (README, "fields agents carry between Firecrawl tools";
  `dropSessionFields` in [`src/enrich.ts`](https://github.com/firecrawl/firecrawl-mcp-server/blob/ea0bad168a7f42a89092c698315457594ab30beb/src/enrich.ts)). The open source never
  generates one. Hosted deployments may issue them and describe them as something to
  pass on later calls. Nothing in the public source makes a call depend on one. Treat
  it as opaque correlation, not as required affinity. Not fully established.

## Implications for Shuffle

For #3 (Quota tracking):

- Keyless exhaustion is a **tool result**, not a transport or JSON-RPC error. Detect it
  per call by `isError` plus a text prefix match. Keep the patterns in config or near the
  Backend definition, not hard-coded deep in the router, because they are prose.
- Count `KEYLESS_LIMIT_REACHED` (no reason given) as "retry on the next Backend for this
  call" without necessarily marking the keyless Backend exhausted for the day. Mark it
  exhausted only on the daily-limit sentence.
- There is no reset time in the signal. Pick a policy, for example re-probe after next
  00:00 UTC or after a fixed back-off. Flag it as an assumption, because keyless reset is
  undocumented.
- The Quota is per IP and partly credit-weighted, so Shuffle cannot predict it by
  counting calls. React to the signal instead of pre-counting.
- Keyed 402 is machine-readable on SDK-backed tools (`error.code == "insufficient_credits"`),
  and text-only on others. Keyed 429 `rate_limited` is a short-term throttle, not a
  Quota.
- Keyless and keyed share one URL, so a Backend is identified by URL plus credential.

For #4 (affinity):

- With the Backend set implied by #1 (keyless only serves scrape, search and parse),
  only `firecrawl_parse{uploadRef}` needs affinity. Pin phase 2 to the Backend that
  served phase 1. If that Backend is now out of Quota, the safest move is to surface the
  error or restart from phase 1 on the fallback, rather than send a foreign `uploadRef`.
- All other stateful flows exist only on keyed Backends. With one keyed Backend they
  are trivially pinned. With N keyed Backends on different teams, follow-ups by job id,
  `scrapeId`, `threadId` or task id must be routed to the Backend that issued the id.
  These ids are opaque strings in tool arguments, so a generic router needs a per-tool
  rule ("this argument refers to a prior result from tool X").

## Open questions (not established)

1. The keyless reset instant, and whether the window is fixed or rolling.
2. Which IP the hosted endpoint counts for keyless (the closed hook).
3. Whether an `uploadRef` from a keyless session is accepted by a keyed session.
4. Whether hosted deployments add a state-bearing `conversationId`.
5. Whether the hosted service runs the exact strings at this commit.
