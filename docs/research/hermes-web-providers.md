# Research: Hermes Agent's web-search providers

Context: [Decide Backend tool-list fetching and freshness](https://github.com/emanb29/do-the-mcp-shuffle/issues/12). Prior art for the later effort that adds heterogeneous search/scrape Backends. Read 2026-12-20 at commit [`5ed9f859`](https://github.com/NousResearch/hermes-agent/tree/5ed9f859d02d6cf711a23576700905dc7d913ae4); user docs: [Web Search & Extract](https://hermesagent.com/docs/user-guide/features/web-search).

B = `https://github.com/NousResearch/hermes-agent/blob/5ed9f859d02d6cf711a23576700905dc7d913ae4`

## Shape

- Two provider-neutral tools, `web_search` and `web_extract`, with Hermes-owned schemas (B/tools/web_tools.py). Lowest-common-denominator: query passed verbatim; unknown extract kwargs ignored by providers.
- About a dozen providers under `plugins/web/<vendor>/` implementing `WebSearchProvider` (`is_available`, `supports_search`/`supports_extract`, `search`, `extract`); each normalizes its response into shared shape builders (B/plugins/web/_common.py).
- Capabilities are coarse per-capability booleans. Search-only providers pinned for extract give a typed error. Provider-unique features become separate tools registered only when that provider is configured (e.g. xAI `x_search`).

## Selection

- Config per capability (`web.search_backend`, `web.extract_backend`) or shared (`web.backend`).
- Precedence: explicit pin (fails loudly if unavailable) → sole available provider → fixed preference walk (env-var availability check, no network) → keyless free-tier ring, round-robin → error.
- Per-vendor `web.provider_tier.<name>: free|paid|auto`.

## Fallback

- Configured/keyed provider failing → one-shot, stateless rescue through the keyless ring; next call retries the primary; rescued results never cached.
- Ring advances on rate-limit-looking errors and on 401/402/403/5xx; other errors stop the walk. Extract rescues only when the whole batch failed; target-site errors never trigger failover.
- Results record `served_by`, `rescued_from`, `backend_error`.

## MCP surface

- `agent/transports/hermes_tools_mcp_server.py`: a stdio MCP server built for Hermes's Codex runtime, exposing a hard-coded tool subset (web, vision, image, TTS, skills, kanban). Internal, not a documented public interface.

## Relevance to Shuffle

- **Not a replacement for v1.** Routing is the reverse of Shuffle's Routing Rule (keyed preferred, keyless last resort; a free-tier pin never falls through to paid), there is no Exhausted state, provider tools are collapsed into two neutral tools (losing e.g. `firecrawl_parse` and the keyed Firecrawl tools), and the MCP server is stdio-only and per-process.
- **Ideas for the heterogeneous-Backend effort:** Shuffle-owned public schemas with per-Backend argument/result mapping; keep "fail over to next" separate from "the call itself failed" and classify on structured status; never let free-tier availability outrank a keyed route by accident; record which Backend served and why the preferred one was skipped; an explicit pin to a broken Backend fails loudly; provider-unique features as their own tools.
- **Possible future Backend:** Hermes's tools MCP server could sit behind Shuffle as one Backend offering neutral search/extract.
