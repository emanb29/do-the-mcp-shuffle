# Build on rmcp, confined to an adapter crate; speak only the latest MCP revision

Shuffle is both an MCP server (toward Clients) and an MCP client (toward Backends), so its MCP SDK is deep lock-in. We build on `rmcp`, the official Rust SDK, pinned to one major (3.x), on tokio. `ServerHandler` is written by hand, without the `#[tool]` macros, so that the Backend Pool's tool union, routing and failover stay in Shuffle's own code. Remote mode mounts rmcp's streamable HTTP service in axum. Backends are reached through rmcp's reqwest client with rustls. rmcp has shipped three majors in five months (1.0, 2.0, 3.0 in 2026), so churn is the expected case. The workspace is therefore split: a **core crate** (Backend Pool, Routing Rule, Quota, Affinity) has no rmcp dependency and defines its own types for calls, results, progress and cancellation, and an **adapter crate** maps those types to and from rmcp. The compiler enforces the boundary, and an rmcp major bump touches only the adapter.

Shuffle speaks only MCP `2026-07-28`, on both sides. Toward Clients this is a requirement: Claude Code defaults to it. Toward Backends it is the default: hosted Firecrawl reports `2026-07-28` from `server/discover` and serves stateless requests on it (probed 2026-12-20). Older revisions are added only when a real Backend needs one. Remote mode is stateless streamable HTTP, with no session manager.

## Considered Options

- **turbomcp**: it ships a gateway crate, but nearly all commits come from one author and an unreleased v4 is pending. Its prefix/flat aggregation also cannot route the same tool across Backends.
- **rust-mcp-sdk**: it carries one spec revision per major line. Rejected on maintenance concentration.
- **pmcp**: small contributor base and no advantage for a proxy.
- **Implement the protocol layer directly**: that means owning the wire format, both transports and both roles. This is too much surface for a project an agent maintains long-term.
- **A module boundary in one crate, or no seam**: rejected because nothing would stop rmcp types from leaking into the core, so every major bump would ripple through the codebase.
- **Also speaking `2025-11-25`**: dropped. No current Client or Backend needs it. Speaking it would require stateful sessions, which brings in rmcp's `LocalSessionManager` and its open stall bug ([#1682](https://github.com/modelcontextprotocol/rust-sdk/issues/1682)).

## Consequences

- Expect an rmcp major roughly with each new MCP spec revision. Budget the migration in the adapter crate.
- Progress tokens must be remapped between Client and Backend in the adapter. Cancellation maps from the inbound request's token onto the outbound request handle.
- Firecrawl strictly validates `2026-07-28` requests: it requires the full `_meta` envelope and an `Mcp-Method` header that matches the body. The adapter needs an integration test that covers this.
- rmcp's MSRV (1.88 at 3.x) is a floor for Shuffle's MSRV.
- rmcp issue [#1683](https://github.com/modelcontextprotocol/rust-sdk/issues/1683) is open: its streamable HTTP client can retry reconnects without bound. Backend calls must carry their own time bounds.
