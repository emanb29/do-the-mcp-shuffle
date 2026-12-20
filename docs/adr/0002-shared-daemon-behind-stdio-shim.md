# One shared daemon per config, reached through a stdio shim

Several local Clients must share one Shuffle process, but Claude Code only auto-starts stdio servers and gives up on an HTTP server that isn't already running. So in local mode the Client runs `shuffle stdio`, a thin shim that connects to a per-user Unix socket, auto-spawns a detached `shuffle serve` daemon if none is listening, and then pipes bytes. Remote mode is the same `shuffle serve` binary run in the foreground with its HTTP listener on. The socket name is a hash of (binary version, canonical config path): a shim of a new version gets a new daemon while the old one drains and idles out, and a different config path gets its own daemon. Config edits are hot-reloaded in place rather than spawning a new daemon.

## Considered Options

- **Loopback HTTP only**: rejected as the default. It needs a launchd/systemd user service to be running before the Client connects, plus `Origin` checks and a bearer token on the port. It still works, because the HTTP listener exists for remote mode, but it is not the documented local path.
- **One daemon per user that refuses or replaces on version mismatch**: rejected. It needs a kill-and-restart protocol and cuts off other connected Clients.
- **In-process stdio mode (no daemon)**: rejected. All local serving goes through the daemon.

## Consequences

- Auto-spawned daemons exit after a configurable idle period, so in-memory Quota state can be lost. This is acceptable only because Quota exhaustion is detected reactively and a rejected call is transparently retried: a forgotten exhaustion costs one wasted call. Any future counted, non-reactive Quota tracking must revisit this.
- During a version changeover, two daemons briefly hold separate Quota state for the same Backends.
- Listener settings are not hot-reloadable. Changing them needs a restart.
