# Prior art: MCP proxies, aggregators and gateways

Research for issue #8, feeding decision ticket #5. Snapshot taken in December 2026.
Sources are the projects' own repositories, docs and issue trackers, plus the MCP
specification repository. Where code is cited, the commit read is given.

## TL;DR

- **Nobody does Quota-aware Backend selection.** No open project found routes a tool
  call among several Backends that offer the *same* tool based on Quota or exhaustion.
  Aggregators either prefix names per Backend or drop/deduplicate colliding names.
- **Closest in shape:** `joshrotenberg/mcp-proxy` (Rust, TOML, ordered `failover_for`
  chains). It fails over per *namespace*, not per tool union, and does not fail over
  on tool results with `isError`.
- **Best Rust reference implementation:** `agentgateway/agentgateway` (Rust, rmcp,
  Apache-2.0, very active). Large platform; it rejects duplicate names rather than
  routing them, and fans client notifications out to every upstream.
- **Recommendation: build fresh**, in Rust on the SDK chosen in #5, copying a handful
  of patterns listed below. Neither adopting nor forking fits the settled constraints.
- **Spec shift to plan for:** MCP `2026-07-28` removes sessions and the initialize
  handshake and adds the `Mcp-Name` header. Much of the session complexity in existing
  proxies is legacy-protocol complexity.

## Landscape

Star counts and status from the GitHub API at the time of writing.

| Project | Lang | Status | Class | Same-tool routing / failover? |
|---|---|---|---|---|
| [agentgateway/agentgateway](https://github.com/agentgateway/agentgateway) | Rust | ~6.9k★, active, Apache-2.0 | Full agent/LLM/MCP gateway (xDS, k8s, standalone) | No. Duplicates dropped or rejected; `failureMode` open/closed only |
| [joshrotenberg/mcp-proxy](https://github.com/joshrotenberg/mcp-proxy) | Rust | 26★, 2 contributors, active, MIT/Apache-2.0 | Config-driven MCP reverse proxy on tower | Yes, per-namespace ordered failover, canary, hedging, circuit breakers |
| [stacklok/toolhive](https://github.com/stacklok/toolhive) (vMCP) | Go | ~2.4k★, active | Platform; "virtual MCP" aggregator | No. Conflict strategies prefix / priority / manual; failover listed as future |
| [IBM/mcp-context-forge](https://github.com/IBM/mcp-context-forge) | Python | ~5k★, active | Registry + federation platform | Not a routing feature |
| [microsoft/mcp-gateway](https://github.com/microsoft/mcp-gateway) | C# | ~950★, active | Kubernetes tool router | Routes by tool definition; now `2026-07-28`-only |
| [tbxark/mcp-proxy](https://github.com/tbxark/mcp-proxy) | Go | ~760★, active, MIT | Aggregator, one HTTP entrypoint | No; per-server filters |
| [1mcp-app/agent](https://github.com/1mcp-app/agent) | TS | ~550★, active | Local aggregating runtime + stdio shim | No |
| [igrigorik/MCProxy](https://github.com/igrigorik/MCProxy) | Rust | 22★, idle since mid-2025 | Aggregator, middleware hooks, rmcp 0.2 | No |
| [tidewave-ai/mcp_proxy_rust](https://github.com/tidewave-ai/mcp_proxy_rust) | Rust | archived | stdio⇄HTTP bridge | n/a |
| [sparfenyuk/mcp-proxy](https://github.com/sparfenyuk/mcp-proxy), [supercorp-ai/supergateway](https://github.com/supercorp-ai/supergateway) | Py / TS | active | Transport bridges | n/a |
| [metatool-ai/metamcp](https://github.com/metatool-ai/metamcp), [docker/mcp-gateway](https://github.com/docker/mcp-gateway) | TS / Go | **archived** | Aggregator / desktop gateway | n/a |

Excluded: several tiny "MCP load balancer / key pool" repos turned up in search. The one
that matched our use case most literally had a templated README linking to a ZIP inside
`src/`, which is a common lure pattern; it was not evaluated or run.

## Deep dives

### agentgateway (Rust)

Code read at commit `a097970`, `crates/agentgateway/src/mcp/`. Uses `rmcp` 3.x.

**Tool-list merge and collisions.** `prefixMode` has three values ([`types/agent.rs`](https://github.com/agentgateway/agentgateway/blob/main/crates/agentgateway/src/types/agent.rs)):
conditional (prefix `<target>_<tool>` only when multiplexing), `always`, and `never`.
With `never`, a call is routed by listing every target *at call time* and finding the one
that serves the name. A name served by more than one target is an error at call time
("served by multiple targets") and is **dropped from `tools/list`**
(`per_target_deduped` in `handler.rs`). This is the opposite of what the Shuffle needs,
and upstream has an open request for it: identical tool sets on many targets should be
one virtual tool with a selector ([#3382](https://github.com/agentgateway/agentgateway/issues/3382)).
Resources are multiplexed by rewriting URIs to `service+<uri>`; task IDs as `<target>+<id>`.

**Sessions.** The client-facing session holds one upstream session per target. The
session ID is an encoded, encrypted blob of the upstream session IDs, so another replica
can resume it (`SessionManager::get_or_resume_session`, `http::sessionpersistence`). A
stateless mode sends a synthetic `initialize` before each forwarded request to legacy
servers. Known gap: when one upstream's session expires, the gateway relays an opaque
error. It neither re-initializes that upstream nor returns 404 to the client, so half the
tools fail for the rest of the session ([#3622](https://github.com/agentgateway/agentgateway/issues/3622)).

**Notifications, progress, cancellation.** Client notifications, including
`notifications/cancelled` and progress, are **fanned out to every upstream**. A TODO in
`session.rs` says it has no way yet to map a notification to the right target. The same
path skips the policy checks that requests get ([#4715](https://github.com/agentgateway/agentgateway/issues/4715)).
Server-to-client streams from several targets are merged (`mergestream.rs`).

**Config shape.** YAML: `binds → listeners → routes → backends → mcp.targets[]`, where
each target is `stdio` / `sse` / `mcp` (streamable HTTP) / `openapi`
([example](https://github.com/agentgateway/agentgateway/blob/main/examples/mcp-multiplex/config.yaml)).
Rate limiting exists, but it limits *clients*, not upstream Quota
([example](https://github.com/agentgateway/agentgateway/tree/main/examples/mcp-keyed-rate-limit)).

**Failure handling.** `failureMode: failOpen | failClosed` for targets that fail during
initialize or fan-out. With the default (closed), one broken target fails `initialize`
for the whole multiplexed backend; the multiplex example config warns about this.

**Fit.** Serves HTTP listeners only, with no stdio toward the Client. It is a whole
platform (xDS, CEL, LLM routing, k8s), far beyond the Shuffle's scope.

### joshrotenberg/mcp-proxy (Rust)

Code read at commit `626cb95`. Built on `tower-mcp`, a separate MCP SDK by the same
author (14★), **not** the official `rmcp`.

**Tool-list merge and collisions.** Every Backend is a namespace: `<backend><sep><tool>`,
with a configurable separator (default `/`). Per-backend allow/deny filters and aliases.
Collisions cannot happen because everything is prefixed.

**Failover / routing** ([`src/failover.rs`](https://github.com/joshrotenberg/mcp-proxy/blob/main/src/failover.rs)).
A Backend declares `failover_for = "<primary>"` and a `priority`. A call to
`primary/tool` that hits a *backend failure* (internal, server or transport error) is
retried as `fallback/tool` down the chain. Failover Backends' tools are hidden from
`tools/list`. Client errors (`-32602`) and **tool results with `isError` do not fail
over**. Non-idempotent "write" calls fail over only if they were rejected before they
were sent. Per-backend tower layers add timeouts, rate limits, retries with budgets,
circuit breakers, hedging and outlier ejection.

**Notifications.** Backend `notifications/tools/list_changed` triggers a refresh of the
discovery catalog. Rerouted calls keep the caller's request context, so cancellation
follows the failover attempt. Mirrored copies get a fresh context so that client
cancellation does not reach them.

**Config shape.** TOML: `[proxy]`, `[proxy.listen]`, `[[backends]]` with per-backend
sub-tables (`timeout`, `rate_limit`, `circuit_breaker`, `cache`, …). Env interpolation
uses `${VAR}`. This is close to the shape the Shuffle has already settled on.

**Fit.** It serves HTTP only toward the Client. The failover unit is a whole Backend
namespace, not "any Backend that offers this tool". There is no persistent Quota state,
so a primary is re-tried on every call unless the circuit breaker opens. The README states
an "intentionally stable scope". With one maintainer and a non-official SDK, the bus
factor is low.

### ToolHive vMCP (Go)

[`cmd/vmcp/README.md`](https://github.com/stacklok/toolhive/blob/main/cmd/vmcp/README.md).
The cleanest statement of collision policy found. `aggregation.conflictResolution` is one of:

- `prefix`: `prefixFormat: "{workload}_"`;
- `priority`: `priorityOrder: [...]`, where the first wins and conflicting tools from the
  others are dropped;
- `manual`: per-workload override of name and description.

It forwards `_meta` both ways, including `progressToken`. "Load balancing, failover
strategies" are listed as future work. Its `priority` strategy is what the Shuffle's
union looks like when the Routing Rule is "first Backend only".

### 1MCP (TypeScript)

Relevant mainly to the shared local process (#9). `1mcp serve` is one long-running HTTP
runtime. `1mcp proxy` is a thin **stdio shim** that finds the running server (user URL,
then a PID file, then a port scan) and forwards to it
([`src/commands/proxy/proxy.ts`](https://github.com/1mcp-app/agent/blob/main/src/commands/proxy/proxy.ts)).
It does not start the server itself. Names use a `_1mcp_` separator.

## Patterns worth copying

1. **Union with an explicit collision policy, chosen in config.** ToolHive's
   prefix/priority/manual triad, extended with a fourth mode the Shuffle needs: *merge*,
   where one public tool is backed by N Backends and the Routing Rule chooses among them.
   Keep a *public tool → set of (Backend, backend tool name)* map, so that later
   heterogeneous Backends can map different backend names to one public tool.
2. **Route by a cached index, not by listing at call time.** agentgateway's `never` mode
   lists every target on every call. Build the index from `tools/list` results and
   refresh it on `list_changed` (mcp-proxy's discovery catalog does this).
3. **Ordered fallback with a narrow trigger classification** (mcp-proxy): retry only
   on failures that mean "this Backend cannot serve", and never retry non-idempotent
   work that may already have run. The Shuffle needs one more class, *Quota exhausted*,
   which must be detectable even when it arrives as an `isError` tool result (see #7).
4. **Per-Backend resilience as composable tower layers** (mcp-proxy): timeouts and
   circuit breaker per Backend, configured in that Backend's TOML table.
5. **Keep request context through reroutes** so that cancellation and progress follow
   whichever Backend currently serves the call (mcp-proxy).
6. **A stdio shim in front of one shared HTTP process** for local mode (1MCP), with
   discovery by a well-known file. #9 decides the details, including autostart, which 1MCP
   does not do.
7. **Name hygiene from the spec.** Tool names SHOULD be 1–128 characters of
   `[A-Za-z0-9_.-]`. Aggregators SHOULD disambiguate, and SHOULD NOT rely on `serverInfo.name`
   for it ([spec `server/tools.mdx`](https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/docs/specification/2026-07-28/server/tools.mdx)).
   1MCP hit invalid names from hyphenated server names ([1mcp#263](https://github.com/1mcp-app/agent/issues/263))
   and complaints about long prefixes ([1mcp#461](https://github.com/1mcp-app/agent/issues/461)).

## Pitfalls seen in their issue trackers

- **One bad Backend takes the whole endpoint down.** agentgateway fails `initialize` by
  default if any target fails. 1MCP returns 503 for new sessions while other backends are
  fine ([1mcp#798](https://github.com/1mcp-app/agent/issues/798)). One legacy target broke
  `server/discover` for the whole gateway ([agentgateway#3995](https://github.com/agentgateway/agentgateway/issues/3995)).
  Degrade per Backend.
- **Half-dead composite sessions.** An expired upstream session is surfaced as an opaque
  error, with no re-init and no 404 to the client ([agentgateway#3622](https://github.com/agentgateway/agentgateway/issues/3622)).
  The proxy must own upstream session recovery.
- **Notifications broadcast to every upstream** because the proxy cannot map a request ID
  to a Backend ([agentgateway#4715](https://github.com/agentgateway/agentgateway/issues/4715)).
  Keep an in-flight map of *client request ID → (Backend, upstream request ID,
  progress token)*. Use it to route `notifications/cancelled` and to rewrite progress
  notifications on the way back. Under `2026-07-28` streamable HTTP, cancellation is
  closing the response stream, so a dropped client stream must cancel the upstream call.
- **Unbounded session tables.** Sessions never expired, and 1024 abandoned ones blocked
  every new initialize ([1mcp#743](https://github.com/1mcp-app/agent/issues/743)).
- **Forwarding a notification to a Client that lacks the capability** crashed the hub
  ([1mcp#339](https://github.com/1mcp-app/agent/issues/339)). Gate forwarding on the
  capabilities the Client negotiated.
- **Duplicate names silently dropped** ([agentgateway#3382](https://github.com/agentgateway/agentgateway/issues/3382)).
  The Shuffle's core feature must never degrade into this.
- **Failover that ignores `isError`.** This is correct for generic proxies but wrong for the
  Shuffle if Firecrawl reports Quota exhaustion as a tool-level error. Depends on #7.
- **Archived projects.** MetaMCP and Docker's gateway are archived, and the Rust Tidewave
  bridge is too. Do not depend on young single-vendor MCP tooling without checking its status.

## Spec changes that affect the design

From the `2026-07-28` [changelog](https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/docs/specification/2026-07-28/changelog.mdx):
protocol sessions and `Mcp-Session-Id` are removed, and so is `initialize`. Version and
capabilities travel in each request's `_meta`. A new `server/discover` RPC is added.
`subscriptions/listen` replaces the GET stream; progress stays on the request's own
response stream. Results carry `resultType`. POSTs must carry `Mcp-Method` / `Mcp-Name`
headers that match the body, so **a proxy that renames tools must rewrite `Mcp-Name`**.
List results carry `ttlMs` / `cacheScope` freshness hints.
Microsoft's gateway has already dropped legacy clients. agentgateway supports both
generations. Which revision Claude Code speaks determines how much legacy session
machinery the Shuffle needs (#5/#6).

## Adopt / fork / build-fresh

- **Adopt agentgateway: no.** It is too large, has no stdio toward the Client, has no
  shared-local-process story, rejects duplicate names, and has no upstream Quota concept.
  Adding union-and-route would mean carrying a fork of a fast-moving platform.
- **Fork joshrotenberg/mcp-proxy: no, but it is the closest reference.** Its failover
  chain could fake v1 (keyed Backend `failover_for` keyless). However, it is namespace-
  rather than tool-based, ignores `isError`, has no Quota state, serves HTTP only, is
  built on a non-official SDK, and has one maintainer. That conflicts with the
  long-term-maintenance note in #1.
- **Build fresh: yes.** Use the SDK chosen in #5. Borrow the patterns above: the
  collision-policy enum with a merge mode, the cached tool index, the failure
  classification, per-Backend tower layers, the in-flight request map for cancel and
  progress, and the stdio shim to one shared process. The Apache-2.0 sources may be
  read for reference. Copying code from them would need their notices to be kept.

## Open questions passed on

- How does Firecrawl signal Quota exhaustion: HTTP status, JSON-RPC error, or `isError`
  result? → #7.
- Which MCP revision(s) must the Client side and the Backend side speak? → #5/#6.
- Stdio shim autostart and discovery for the shared local process → #9.
