# Research: serving several local Clients from one shared Shuffle process

Ticket: #9 (input to decision ticket #2, process topology). Researched 2026-12.

**Question.** How can several local Clients on one machine be served by one
shared Shuffle process? Three parts: (1) can Claude Code reach a localhost
HTTP MCP server directly, and with what caveats; (2) if a stdio entry point is
still needed, how do established tools build a thin front end that finds or
auto-spawns a shared daemon; (3) the macOS and Linux constraints.

Sources are primary: Claude Code's MCP docs, the MCP specification, and the
source or manual of each daemon-pattern tool. Source links are pinned to the
commit that was read.

---

## TL;DR

- **Direct HTTP works.** Claude Code accepts `"type": "http"` entries with any
  URL, so `http://127.0.0.1:<port>/mcp` is valid. But Claude Code **never
  starts** an HTTP server. If Shuffle is not already running, the first
  connection is retried three times and then marked failed, and the user has
  to reconnect it from `/mcp`. Something else has to own the daemon's
  lifecycle: a launchd or systemd user service, or the user.
- **The stdio shim with auto-spawn is the established pattern** (sccache,
  gpg-agent). A thin `shuffle` stdio process connects to a per-user Unix
  socket. If nothing is listening, it takes a file lock, spawns the daemon
  detached, waits for it to become ready and then pipes bytes. It needs no
  setup and works with every stdio Client.
- **The newest MCP spec (2026-07-28) favours the shim.** It says custom
  transports over a byte stream such as a Unix domain socket SHOULD reuse the
  stdio framing. The shim can therefore be a byte pump between stdio and the
  socket, and the daemon serves each socket connection as one stdio-style
  Client.
- **Version mismatch** has three precedents. sccache does nothing and surfaces
  a confusing I/O error. gpg-agent only warns that the server is older and
  tells the user to kill it. Bazel restarts the server. A shared multi-Client
  daemon cannot restart freely without cutting off the other Clients.
- **Idle shutdown** is universal: sccache 600 s, ssh `ControlPersist <time>`,
  lspmux 300 s, Bazel 3 h. For Shuffle this conflicts with keeping Quota
  state in memory, which ticket #2 has to settle.
- **Cross-platform traps:** `sun_path` is limited to 104 bytes on macOS and
  108 on Linux. macOS has no `XDG_RUNTIME_DIR`. Claude Code sends signals to
  the stdio server at session end, so the daemon must start its own session
  and must not hold the Client's stdio. On Windows (out of scope), Claude Code
  kills the server's whole process tree.

---

## 1. Claude Code and a localhost HTTP MCP server

Source: Claude Code MCP docs, <https://code.claude.com/docs/en/mcp> (read
2026-12).

**Configuration.** Add a server with
`claude mcp add --transport http <name> <url>`, or in JSON
(`.mcp.json`, `~/.claude.json`) with `{"type": "http", "url": "..."}`.
`streamable-http` is accepted as an alias for `http`. An entry with a `url`
but no `type` is a configuration error, because an entry without a `type` is
read as stdio. Static `headers` and a `headersHelper` command are supported,
and environment-variable expansion is supported in config fields. The docs
show no localhost example, but nothing restricts the URL. Localhost is named
explicitly only for OAuth: token endpoints may use plain `http://` only on
`localhost` or a loopback address. OAuth starts only when a server answers
401 or 403, so an unauthenticated loopback server never enters the OAuth flow.
The docs imply this but do not state it directly.

**Startup ordering.** Per the docs:

- First connection to an HTTP or SSE server: "Claude Code retries up to three
  times. If the connection still fails, Claude Code marks the server as
  failed." These retries cover 5xx responses, refused connections and
  timeouts.
- Claude Code does not launch HTTP servers. Only stdio entries carry a
  `command`.
- `MCP_TIMEOUT` sets the startup timeout. The docs also describe it as the
  per-request response timeout for HTTP servers (default 60 s) and do not
  reconcile the two descriptions.

The consequence is that an HTTP-only topology needs the daemon running
**before** Claude Code starts, or a manual reconnect after it starts. A
launchd or systemd user service would provide that. lspmux does the same and
ships example `lspmux.service` and `lspmux.plist` files.

**Reconnect.** A remote server that drops mid-session gets five reconnect
attempts with exponential backoff (starting at 1 s and doubling). After that
it is marked failed and can be reconnected from `/mcp`, or with
`/mcp reconnect all` (v2.1.284 or later). An interactive session may show
`retrying` for up to about a day. In `claude -p`, the run continues without
the server's tools. A daemon restart therefore costs about 31 s of backoff
before tools come back. If the daemon is down for longer, the user must
reconnect by hand.

**Stdio for comparison.** In an interactive session, a stdio server that
fails is marked failed until it is reconnected from `/mcp`. In `claude -p`,
Claude Code starts the server again the next time one of its tools is called.
At session end on macOS and Linux, Claude Code sends `SIGINT` to the server,
then `SIGTERM` 100 ms later, then `SIGKILL` 400 ms after that. On Windows it
closes stdin and then ends the server's **process tree** after 300 ms.

**`list_changed`.** Claude Code refetches lists when a server sends
`list_changed`. This works on both transports. In `-p` mode only the tool
list is refetched.

**Security of a TCP localhost server.** The MCP spec (2025-11-25 and
2026-07-28 both say this) requires servers to validate `Origin` on every
connection, to prevent DNS rebinding. Servers SHOULD bind to 127.0.0.1
rather than 0.0.0.0 and SHOULD authenticate all connections
(<https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http>).
Any local user or process can reach a loopback TCP port. Restricting access
needs a bearer header, which Claude Code can send through `headers` with env
expansion. A Unix socket in a 0700 directory gets per-user access control
from the OS instead.

## 2. Stdio front end with a shared background daemon

### 2.1 Precedents

| Tool | Discovery | Single-instance start | Version mismatch | Idle shutdown |
|---|---|---|---|---|
| **sccache** | Fixed TCP port 4226 (`SCCACHE_SERVER_PORT`), or a Unix socket via `SCCACHE_SERVER_UDS` | Client tries to connect. On refused or not found it re-execs itself with `SCCACHE_START_SERVER=1`, and the server reports startup status over a one-shot notify socket (10 s timeout). If the server reports `AddrInUse`, the client assumes a parallel bootstrap and retries the connect. The server binds its UDS under an exclusive lock on `<sock>.lock`, and removes a stale socket only if the connect probe fails and the socket's owner matches the lock file's owner | None. Mismatched client and server show up as an I/O error that asks "Mismatch of client/server versions?" | `SCCACHE_IDLE_TIMEOUT`, default 600 s, `0` = never |
| **gpg-agent** | Fixed socket name in `/run/user/<uid>/gnupg/` (or `/var/run/...`), falling back to the GnuPG home dir when no per-user run dir exists, as on macOS. Non-default homedirs get a hashed subdirectory to keep the path short. XDG_RUNTIME_DIR is **deliberately ignored**, because its lifetime is tied to a login session | Autostarted on demand by `gpg`, `gpgconf` and `gpg-connect-agent`. The front end takes a dotlock, connects again, spawns `gpg-agent --daemon` if still needed, then polls the socket for up to 8 s and releases the lock. The agent refuses to start if another one is running, and periodically checks whether its socket was taken over, exiting if so | Warns "server is older than us" and suggests `gpgconf --kill all`. No automatic restart | None by default. It runs until killed |
| **ssh ControlMaster** | `ControlPath`, a socket path with tokens (`%C`, `%h`, `%p`, `%r`). The manual recommends a directory not writable by other users | `ControlMaster auto`: use the master if it is listening, otherwise become the master. Falls back to a normal connection if the socket is missing or dead | n/a | `ControlPersist <time>`: the backgrounded master exits after being idle, with no clients, for that long |
| **lspmux** (formerly ra-multiplex) | TCP `127.0.0.1:27631` by default, or a configured Unix socket path | **No auto-spawn.** The server is run separately, with example systemd and launchd user-service files. The client shim is the default subcommand and passes its workspace and environment in a handshake. Pure stdio to socket relay | n/a | `instance_timeout` (300 s) for idle language-server children |
| **Bazel** | One server per output base, derived from the workspace path and user id | Client starts the server when none is running | **Client compares versions and restarts the server on mismatch** | `--max_idle_secs`, default 3 h |

Sources:
- sccache `src/commands.rs` (`get_addr`, `run_server_process`,
  `connect_or_start_server`) and `src/server.rs` (`bind_unix_listener`,
  `get_idle_timeout`) at commit `86d5bf9`:
  <https://github.com/mozilla/sccache/blob/86d5bf9249cbc04027bb2a79968202b34603a4cb/src/commands.rs>,
  <https://github.com/mozilla/sccache/blob/86d5bf9249cbc04027bb2a79968202b34603a4cb/src/server.rs>;
  `docs/Configuration.md` for `SCCACHE_IDLE_TIMEOUT` and `SCCACHE_NO_DAEMON`.
- GnuPG `common/asshelp.c` (`lock_spawning`, `SECS_TO_WAIT_FOR_AGENT`,
  `warn_server_version_mismatch`) and `common/homedir.c`
  (`_gnupg_socketdir_internal`) at `a17cd7e`:
  <https://github.com/gpg/gnupg/blob/a17cd7e9089bb4b89cb0edc5731778c4d1906a0f/common/asshelp.c>,
  <https://github.com/gpg/gnupg/blob/a17cd7e9089bb4b89cb0edc5731778c4d1906a0f/common/homedir.c>.
  Manual: <https://www.gnupg.org/documentation/manuals/gnupg/Invoking-GPG_002dAGENT.html>,
  <https://www.gnupg.org/documentation/manuals/gnupg/Agent-Options.html>
  (`--steal-socket`, `--disable-check-own-socket`).
- OpenSSH `ssh_config(5)`: <https://man.openbsd.org/ssh_config.5>
  (`ControlMaster`, `ControlPath`, `ControlPersist`).
- lspmux README: <https://codeberg.org/p2502/lspmux> (the GitHub repo
  `pr2502/ra-multiplex` is archived and points there).
- Bazel client/server: <https://bazel.build/run/client-server>.

### 2.2 MCP-specific fit

- The MCP spec revision 2026-07-28 says custom transports "that run over a
  reliable bidirectional byte stream (e.g., Unix domain sockets or TCP)
  **SHOULD** reuse the stdio framing", meaning newline-delimited JSON-RPC
  (<https://modelcontextprotocol.io/specification/2026-07-28/basic/transports>).
  The shim can therefore splice stdin and stdout to the socket without
  parsing MCP. The daemon treats each accepted connection as one Client
  session over stdio framing, sharing one Backend Pool and its Quota state.
- The same revision removes protocol sessions, `initialize` and the HTTP GET
  stream, and moves change notifications to `subscriptions/listen`. Older
  Clients still use the `initialize`-based revisions, so the daemon serves
  whichever revision each connection speaks. The byte-pump shim does not need
  to know which one.
- If the shim needs to agree on a version with the daemon, the exchange has
  to happen **before** the splice: for example, one hello line each way, then
  raw MCP. This is the one place the custom transport departs from plain
  stdio framing.
- An existing stdio-to-HTTP bridge, the npm package `mcp-remote`, shows that
  a shim in front of a shared server is a familiar shape for MCP. Prior art
  is covered in more depth by #8.

### 2.3 The algorithm the precedents converge on

Front end (`shuffle`, run by the Client as a stdio server):

1. Compute the socket path. See §3.
2. `connect()`. On success go to step 6.
3. On `ECONNREFUSED` or `ENOENT`, take an exclusive lock on `<dir>/spawn.lock`,
   then `connect()` again in case another front end won the race.
4. If it still fails, spawn `shuffle daemon` **detached**: `setsid()`, stdin,
   stdout and stderr redirected to `/dev/null` or a log file, cwd set to a
   stable directory. It must never inherit the Client's stdout pipe, and it
   must leave the Client's process group so Claude Code's
   SIGINT/SIGTERM/SIGKILL at session end does not reach it.
5. Wait for readiness, then release the lock. Either use a startup-notify
   socket or pipe that also carries errors (sccache), or poll `connect()`
   with a deadline (gpg, 8 s). Report startup failure on stderr and exit
   non-zero, which Claude Code surfaces as a failed server.
6. Exchange the version handshake, then copy bytes both ways until either
   side hits EOF.

Daemon:

- Hold an exclusive lock on `<dir>/daemon.lock` for the whole process
  lifetime. The kernel releases it on crash, so whoever holds it is the live
  daemon, and stale pidfiles are never needed.
- Under that lock, remove a stale socket file (sccache checks that it is a
  socket owned by the same uid, and that a connect fails), then bind.
- Count connected Clients. Exit after N idle seconds with zero connections.

Version mismatch options for #2, from the precedents:

- **(a) Refuse:** the front end errors with a clear message ("daemon vX
  running, this is vY; run `shuffle stop`"). This is close to gpg's
  behaviour.
- **(b) Replace:** the front end asks the daemon to drain and exit, then
  spawns a new one, as Bazel does. This cuts off other Clients mid-session.
- **(c) Versioned socket name:** include the wire-protocol version in the
  socket path, so old and new daemons coexist briefly and the old one idles
  out. This needs no coordination, but it temporarily breaks the "one process"
  rule and splits Quota state between the two daemons.

A config-file change is a separate case from a binary change. A reload
(SIGHUP or a control request) avoids restarting the daemon for it.

## 3. Cross-platform constraints (macOS and Linux)

- **Socket path length.** `sun_path` is 104 bytes on macOS (XNU
  `bsd/sys/un.h`) and 108 on Linux (`unix(7)`). Deep paths under a home
  directory can exceed it. gpg hashes long or non-default paths into a short
  name, and sccache uses a `tempdir()` for its notify socket.
- **Runtime directory.**
  - Linux: `$XDG_RUNTIME_DIR` (`/run/user/<uid>`, 0700, tmpfs). The `dirs`
    crate's `runtime_dir()` returns it. gpg avoids it on purpose because its
    lifetime is tied to the login session, which matters only for daemons
    that must outlive the session.
  - macOS: `dirs::runtime_dir()` returns `None`
    (<https://docs.rs/dirs/latest/dirs/fn.runtime_dir.html>). Usable
    fallbacks are the per-user `$TMPDIR` (already private to the user) or a
    0700 subdirectory of the cache dir, provided the path still fits in 104
    bytes.
- **Abstract-namespace sockets** (no file, no stale cleanup) exist only on
  Linux (`unix(7)`: "a nonportable Linux extension"), so they are not usable
  for both platforms.
- **Peer credentials.** Linux uses `SO_PEERCRED` and macOS uses
  `LOCAL_PEERCRED` or `getpeereid`. The `interprocess` crate wraps both as
  `PeerCreds`. A 0700 socket directory is usually enough.
- **File locks.** `std::fs::File::lock` and `try_lock` have been stable since
  Rust 1.89, and are `flock`-style advisory locks on both platforms. `fs4`
  and `fd-lock` are mature alternatives.
- **Service managers.** These are an alternative or complement to
  auto-spawn: launchd agents on macOS and systemd user units on Linux, both
  with optional socket activation (`listenfd` or `tokio-listener` on the Rust
  side). The `service-manager` crate abstracts installation across both.
  lspmux uses this route instead of auto-spawn.
- **Windows** is not required. For the record: Claude Code kills the stdio
  server's process tree there, so an auto-spawned daemon would need to be
  created detached (gpg uses a detached-process flag), and local sockets
  would be named pipes (`interprocess` covers both).

### Rust crates (crates.io, 2026-12)

| Crate | Version | Role |
|---|---|---|
| `interprocess` | 2.4 | Cross-platform local sockets (UDS or named pipes), tokio support, peer credentials |
| `tokio::net::UnixListener` / `UnixStream` | (tokio) | Unix-only UDS. Enough for macOS and Linux |
| `std::fs::File::lock` | std ≥1.89 | Advisory exclusive and shared locks |
| `fs4`, `fd-lock` | 1.1, 4.0 | File-lock alternatives (async support in `fs4`) |
| `dirs` / `directories` / `etcetera` | 7.0 / 6.0 / 0.11 | Platform dirs. `runtime_dir` is Linux-only |
| `fork`, `daemonize` | 0.12, 0.5 | Detach helpers. A plain `Command` re-exec plus `setsid` via `pre_exec` is also enough, as sccache does |
| `service-manager` | 0.11 | Install launchd or systemd user services |
| `listenfd`, `tokio-listener` | 1.0, 0.5 | Accept socket-activated listeners |
| `single-instance` | 0.3 (last release 2021) | Not recommended: stale, and a lock plus socket covers it |

## 4. Implications for #2 (process topology)

1. **Both entry points can share one daemon.** The daemon listens on a
   per-user Unix socket for shims. Optionally, it also serves streamable HTTP
   on loopback for Clients configured with `type: http`. Remote mode already
   needs the HTTP server.
2. **The shim with auto-spawn is the lowest-friction local default** for
   Claude Code. It is a stdio entry, so Claude Code "starts" it every
   session, and it needs no service install or manual reconnect. Direct
   loopback HTTP is viable for users who install a launchd or systemd
   service, but on its own it has the startup-ordering gap described in §1.
3. **Open choices for #2:** the version-mismatch policy (§2.3 a/b/c); the
   idle timeout, and whether Quota state survives daemon exit (persist it, or
   never idle out); whether the loopback HTTP listener needs a bearer token;
   and where the socket lives on macOS.

## Not verified

- Whether a Claude Code `SessionStart` hook runs early enough to start a
  daemon before HTTP MCP servers connect. The docs read here do not say.
- The exact Claude Code behaviour when an HTTP server listed in `.mcp.json`
  is down for the whole session in non-interactive `-p` mode. The docs
  describe retries in the background but give no time bound.
