# Research: Rust MCP SDK landscape for a proxy-shaped server+client

Answers [#6](https://github.com/emanb29/do-the-mcp-shuffle/issues/6); input to decision ticket #5.
Researched 2026-12-20. Version numbers and counts are a snapshot as of that date.

**Question.** Which Rust MCP SDK can carry Shuffle? Shuffle is an MCP *server* toward
Clients (stdio and streamable HTTP) and an MCP *client* toward Backends (streamable HTTP),
forwarding tools whose list is only known at runtime, plus progress and cancellation.

## TL;DR

- **`rmcp` (modelcontextprotocol/rust-sdk) is the recommended base.** It is the official SDK,
  listed as **Tier 1** on modelcontextprotocol.io. It is the only candidate with a formal SemVer,
  MSRV and dependency policy published by the MCP organization, and it speaks **both** the current
  stateless `2026-07-28` revision and `2025-11-25` and earlier. That dual support matters for a
  proxy: Shuffle sits between Clients and Backends that may be on different revisions.
- The **main risk is churn**. `rmcp` shipped majors 1.0 (2026-03), 2.0 (2026-06) and 3.0
  (2026-07-28), so pin a major and budget for migrations. Its proxy-specific edge cases are still
  being found (see "Known issues" below).
- **`turbomcp`** is the most proxy-ready alternative: it ships an embeddable gateway crate
  (`turbomcp-proxy`) with aggregation and revision bridging. But it is effectively a
  single-maintainer project and is not an official SDK.
- **`rust-mcp-sdk` 2.x supports `2026-07-28` only.** Its older-revision support lives on a separate
  1.x LTS branch, so it cannot bridge revisions in one binary. It is out for a proxy.
- **`pmcp`** is capable, but it has a small contributor base and no official status. It offers
  nothing the official SDK lacks for this use.

## Context: the spec moved under our feet

MCP `2026-07-28` is a large break from `2025-11-25`
([changelog](https://modelcontextprotocol.io/specification/2026-07-28/changelog)):

- The `initialize` handshake and protocol sessions (`Mcp-Session-Id`) are gone. Every request
  carries its version and capabilities in `_meta`. A new `server/discover` RPC is added.
- `tools/list` no longer varies per connection. Change notifications move to a
  `subscriptions/listen` stream.
- `notifications/progress` still flows on the response stream of the request it belongs to.
- Cancellation is now transport-specific
  ([cancellation](https://modelcontextprotocol.io/specification/2026-07-28/basic/utilities/cancellation)):
  - over streamable HTTP, **closing the response stream is the cancel signal**;
  - over stdio, the client sends `notifications/cancelled`.
- Results carry a required `resultType`. List results carry `ttlMs` and `cacheScope`.

Revision support at each end of Shuffle:

- **Client side.** Claude Code negotiates `2026-07-28` by default for stdio and HTTP servers. An
  environment opt-out returns it to the legacy revision
  ([Claude Code changelog](https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md)).
- **Backend side.** The Firecrawl MCP server is built on the TypeScript SDK `1.32.x`
  ([package.json](https://github.com/firecrawl/firecrawl-mcp-server/blob/main/package.json)).
  Which revision a hosted Firecrawl endpoint negotiates was **not verified**. Assume Shuffle must
  talk to Backends on either revision.

**Implication:** Shuffle's SDK must serve `2026-07-28` Clients and must also handle older peers.
Cancellation forwarding means translating between "stream closed" on HTTP and
`notifications/cancelled` on stdio.

## Candidates at a glance

| | `rmcp` | `turbomcp` | `rust-mcp-sdk` | `pmcp` |
|---|---|---|---|---|
| Repo | [modelcontextprotocol/rust-sdk](https://github.com/modelcontextprotocol/rust-sdk) | [Epistates/turbomcp](https://github.com/Epistates/turbomcp) | [rust-mcp-stack/rust-mcp-sdk](https://github.com/rust-mcp-stack/rust-mcp-sdk) | [paiml/rust-mcp-sdk](https://github.com/paiml/rust-mcp-sdk) |
| Latest (crates.io) | 3.16.0 | 3.7.3 (README already describes v4) | 2.1.2 | 2.27.0 |
| Governance | MCP org; official SDK, Tier 1 ([SDK list](https://modelcontextprotocol.io/docs/sdk)) | company org, 1 dominant committer | small org, 1 dominant committer | company org, 2 main committers |
| Contributors (GitHub API) | 100+; top 5 fairly spread | 3 (one has about 99% of commits) | 13 (one has about 85%) | 7 |
| Spec revisions | `2026-07-28` + `2025-11-25` and earlier, negotiated | `2025-06-18`, `2025-11-25`, `2026-07-28` behind version-neutral handler types | `2026-07-28` only on 2.x; `2025-11-25` on the 1.x LTS branch | `2024-11-05` through `2025-11-25` by default; `2026-07-28` opt-in |
| Conformance | 100% server and client on both dated suites ([ROADMAP](https://github.com/modelcontextprotocol/rust-sdk/blob/main/ROADMAP.md)) | self-reported tier-check pass | self-reported Tier 1, 100% | not stated in README |
| Server transports | stdio, streamable HTTP (tower service; stateful or stateless) | stdio, streamable HTTP (axum), WebSocket | stdio, streamable HTTP, legacy SSE; axum, actix, warp, rocket, poem | stdio, streamable HTTP, WebSocket, WASM |
| Client transports | stdio child process, streamable HTTP (reqwest or custom HTTP client), unix socket | stdio, HTTP, WebSocket | stdio, streamable HTTP | stdio, HTTP, WebSocket |
| Runtime | tokio (hard dependency) | tokio | tokio | tokio (WASM targets separate) |
| MSRV | 1.88 | in workspace | 1.89 | 1.91 |
| Majors so far | 1.0 2026-03, 2.0 2026-06, 3.0 2026-07 | 1.0 2025-08, 2.0 2025-10, 3.0 2026-03, v4 pending | 1.0 2026-07, 2.0 2026-08 | 1.0 2025-08, 2.0 2026-03 |
| License | Apache-2.0 (moving off MIT) | MIT | MIT | MIT |

Others were seen on crates.io and dismissed: `mcp-sdk-rs`, `mcpr`, `mcp-attr` and
`ultrafast-mcp` are all stale (last release 2025) or have negligible use.

## `rmcp` in detail (recommended)

Sources: the repo [README](https://github.com/modelcontextprotocol/rust-sdk/blob/main/README.md),
[VERSIONING.md](https://github.com/modelcontextprotocol/rust-sdk/blob/main/VERSIONING.md), and
source under `crates/rmcp/src/` (`service.rs`, `handler/server.rs`,
`handler/client/progress.rs`, `transport/`).

### Maintenance and governance

- Lives in the `modelcontextprotocol` GitHub org and is listed as Tier 1 under SEP-1730.
- Maintainers triage on a weekly rotation.
- Releases are automated with release-plz, and `cargo-semver-checks` runs in CI.
- Bumping the MSRV counts as a breaking change.
- The project publishes a dependency policy and a roadmap.
- It is by far the most used option: about 40M recent downloads on crates.io, against about 0.1M
  for the next one.

### Spec support

- The current revision is `2026-07-28`, while it stays compatible with `2025-11-25`.
- `ClientLifecycleMode::Auto` probes `server/discover` and falls back to legacy `initialize`.
- Server-side result shaping adapts the wire format to the peer's revision, for example by
  stripping or filling `resultType` and cache hints.

### Transports

- Server:
  - stdio, via `(stdin(), stdout())`;
  - `StreamableHttpService`, a tower service that mounts in axum or hyper. It supports stateful
    sessions through `LocalSessionManager` or a custom manager, and stateless mode.
- Client:
  - `TokioChildProcess` for stdio;
  - streamable HTTP over reqwest (rustls or native-tls), a pluggable HTTP client, or a unix socket.
- All of these sit behind cargo features (`transport-streamable-http-client-reqwest`,
  `server-side-http`, and so on).

### Proxy shape

- **Dynamic tools.** `ServerHandler::list_tools` and `call_tool` are plain trait methods returning
  runtime-built `ListToolsResult` and `CallToolResult`. The `#[tool]` macros are optional, so a
  forwarder can serve a tool union it computes at runtime. The `Peer` API covers
  `tools/list_changed` notifications.
- **Cancellation, inbound.** Each inbound request's `RequestContext` carries a `CancellationToken`
  (`ct`) that fires on Client cancel.
- **Cancellation, outbound.** `Peer::send_cancellable_request` returns a `RequestHandle` with
  `cancel(reason)` and a `progress_token`. Forwarding a cancel is therefore "when `ct` fires, call
  `handle.cancel()`".
- **Progress.** Outbound requests get SDK-minted progress tokens. A `ProgressDispatcher`
  (`subscribe(token)`) lets the client side receive progress per request, and
  `Peer::notify_progress` re-emits it toward the Client. Shuffle must **remap tokens** between the
  Client's token and the Backend's. That is ordinary glue code, not an SDK gap.
- **Timeouts.** `PeerRequestOptions` supports `reset_timeout_on_progress` and
  `max_total_timeout`, which suits long Backend calls.

### Runtime

tokio is a hard dependency. The `local` feature relaxes `Send` bounds.

### API stability

- There have been three majors in five months, plus 17 breaking 0.x minors before 1.0. The 3.x
  migration guide is [discussion #969](https://github.com/modelcontextprotocol/rust-sdk/discussions/969).
- Breaking changes track spec revisions. Expect another major when the next spec revision lands.
- Public structs are `#[non_exhaustive]`, which limits churn within a major.

### Known issues relevant to a proxy (open or recent)

- [#1682](https://github.com/modelcontextprotocol/rust-sdk/issues/1682), open: with
  `LocalSessionManager`, one unread SSE stream stalls other requests in the same session.
- [#1683](https://github.com/modelcontextprotocol/rust-sdk/issues/1683), open: reconnects of the
  streamable HTTP client can retry without bound.
- [#1605](https://github.com/modelcontextprotocol/rust-sdk/issues/1605), closed 2026-12-15:
  forwarded legacy results lacked `resultType` toward `2026-07-28` peers. This was found by
  exactly our use case.
- [#1437](https://github.com/modelcontextprotocol/rust-sdk/issues/1437), open: a request for
  tool-exposure modes and client-side aggregation. Upstream has no built-in aggregator yet.

### Proxies and gateways built on `rmcp` (from the README "Built with" list)

- [McpMux](https://github.com/mcpmux/mcp-mux): a local gateway that connects many clients to many
  servers.
- [MCPMate](https://github.com/loocor/MCPMate): multi-client profiles and tool unification.
- [hyper-mcp](https://github.com/hyper-mcp-rs/hyper-mcp): a plugin host.
- [goose](https://github.com/block/goose): consumes rmcp on the client side at scale.

## Alternatives in brief

### `turbomcp`

[README](https://github.com/Epistates/turbomcp/blob/main/README.md);
[turbomcp-proxy README](https://github.com/Epistates/turbomcp/blob/main/crates/turbomcp-proxy/README.md).

- Provides `RemoteServer`, which wraps an upstream over stdio, HTTP or WebSocket as if it were a
  local server.
- A `Composite` mounts several upstreams under prefixes, or flat.
- `forward_changes_to` propagates list changes.
- It explicitly bridges `2025-11-25` and `2026-07-28`, and its middleware is tower-shaped.
- That is the closest off-the-shelf match to a Backend Pool. But a Routing Rule that picks among
  Backends offering the *same* tool, with Quota failover, would still be custom.
- Risks:
  - about 99% of commits come from one author;
  - the README already documents an unreleased v4, after three majors in about seven months;
  - it is not an official SDK.

### `rust-mcp-sdk`

[UPGRADING](https://github.com/rust-mcp-stack/rust-mcp-sdk/blob/main/UPGRADING.md);
[v1 to v2 migration](https://github.com/rust-mcp-stack/rust-mcp-sdk/blob/main/doc/migration/v1.x-to-v2.0.0.md).

- 2.x is `2026-07-28` only. Sessions, `initialize`, batching and server-to-client RPCs were
  removed with no replacement.
- `2025-11-25` stays on a separate 1.x LTS line, so one binary cannot serve both revisions.
- It has good HTTP framework coverage. It is concentrated on one maintainer.

### `pmcp`

[README](https://github.com/paiml/rust-mcp-sdk/blob/main/README.md).

- Negotiates `2024-11-05` through `2025-11-25`, with `2026-07-28` as an opt-in.
- Offers broad transports, including WebSocket and WASM, and Lambda-oriented docs.
- It has a small contributor base, and nothing in it is specific to proxying.

## Recommendation for #5

1. Adopt **`rmcp`**, pinned to the current major (`3.x`). Use these features: `server`, `client`,
   `transport-async-rw` (stdio), `server-side-http`, and `transport-streamable-http-client-reqwest`.
2. Implement `ServerHandler` by hand, without the `#[tool]` macros, so the Backend Pool's tool
   union, routing and failover live in Shuffle's own code.
3. Keep rmcp types behind Shuffle's transport seam so that a future major only touches the
   adapter layer.
4. Record the churn risk in the ADR. Re-check `turbomcp-proxy` only if the hand-written forwarding
   layer grows large. Its aggregation model, using prefixes or flat mounts, does not cover
   same-tool routing on its own anyway.

## Open questions and gaps

- Which MCP revision the hosted Firecrawl endpoint negotiates. Check with a live
  `server/discover` probe during implementation; no credits are needed.
- Whether rmcp's stateless streamable HTTP mode or `LocalSessionManager` suits Shuffle's remote
  mode, given #1682.
- Contributor and download figures come from the GitHub and crates.io APIs. They are indicators,
  not audits.
