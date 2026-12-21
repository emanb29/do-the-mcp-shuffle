# Do the MCP Shuffle

**Shuffle** is an MCP server multiplexer. It presents one MCP server to your Client (for example Claude Code) and serves each tool call from one of several **Backends** — other MCP servers — chosen by a **Routing Rule**.

v1 ships one Routing Rule: use Backends in order, skipping any whose **Quota** is **Exhausted** until it Resets. The motivating setup is a keyless and an API-key [Firecrawl](https://firecrawl.dev) MCP Backend: calls go to the free keyless Backend until its daily allowance runs out, then transparently fall back to the keyed one.

Terms are defined in [`GLOSSARY.md`](GLOSSARY.md); design decisions are in [`docs/adr/`](docs/adr/).

## Install

Requires Rust 1.88 or newer.

```sh
cargo install --git https://github.com/emanb29/do-the-mcp-shuffle shuffle
```

## Configure

Copy [`examples/config.toml`](examples/config.toml) to `~/.config/shuffle/config.toml` (or `$XDG_CONFIG_HOME/shuffle/config.toml`) and edit it. The smallest useful config:

```toml
version = 1

[backends.keyless]
url = "https://mcp.firecrawl.dev/v2/mcp"
preset = "firecrawl"

[backends.keyed]
url = "https://mcp.firecrawl.dev/v2/mcp"
preset = "firecrawl"
credential = { file = "~/.config/shuffle/firecrawl.key" }   # or { env = "FIRECRAWL_API_KEY" }

[pools.web]
backends = ["keyless", "keyed"]
```

Secrets are never written in the config: it holds only an env var name or a file path. Key files are re-read when they change. Env vars are read from the daemon's environment, which is fixed when the daemon starts — prefer a key file if you rotate keys.

Check a config with `shuffle check`. Edits are hot-reloaded; only `[listeners.*]` changes need a restart.

## Use with Claude Code (local mode)

```sh
claude mcp add shuffle -- shuffle stdio
```

`shuffle stdio` is a thin shim. The first one starts a shared background daemon for your config; every Claude Code session then shares it, so Quota state is shared too. The daemon exits after `daemon.idle_exit` (default 30 min) with no Clients. Its log is under `$XDG_STATE_HOME/shuffle/logs/` (default `~/.local/state/shuffle/logs/`).

## Remote mode

Add an HTTP listener and run the daemon in the foreground behind a reverse proxy, which owns TLS and authentication ([ADR-0001](docs/adr/0001-single-tenant-behind-reverse-proxy.md)):

```toml
[listeners.http]
bind = "127.0.0.1:8787"
path = "/mcp"
```

```sh
shuffle serve
```

## What happens when a Backend runs out

- A Quota refusal (recognised by the preset's matchers) marks the Backend Exhausted and the call is retried on the next Backend in the same request.
- Exhausted Backends are skipped until their predicted Reset, which Shuffle learns from real traffic (or you can pin it with `quota = { daily_at = "00:00", tz = "UTC" }` or `quota = { cooldown = "1h" }`).
- If every Backend is Exhausted, the Client gets a tool error listing each Backend and when it is expected back.
- Network failures fail over too; a call that may already have run is only retried elsewhere for tools marked retry-safe.

State that should survive a restart (Exhausted marks, learned Reset times, last-known tool lists) lives in `$XDG_STATE_HOME/shuffle/state.json`.

## Development

```sh
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

CI runs one job, `build`: format check, clippy, tests and an MSRV (1.88) check.

## License

[MITNC-1.0](LICENSE).
