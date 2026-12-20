# Do the MCP Shuffle

An MCP server multiplexer: it presents one MCP server to a Client and serves each call from one of several Backends, chosen by Routing Rules.

## Language

**Client**:
The MCP consumer connected to Shuffle (e.g. a coding agent). Shuffle acts as an MCP server toward it.
_Avoid_: Consumer, downstream, frontend

**Backend**:
An MCP server that Shuffle connects to as an MCP client and forwards calls to.
_Avoid_: Upstream, provider, target, server (unqualified)

**Backend Pool**:
A set of interchangeable Backends exposed to the Client as one set of tools.
_Avoid_: Group, cluster, pool (unqualified)

**Routing Rule**:
The rule that decides which Backend in a Backend Pool serves a given call.
_Avoid_: Policy, strategy, route

**Local mode**:
Shuffle serving Clients on the same machine, all of them sharing one running Shuffle.
_Avoid_: Desktop mode, client mode

**Remote mode**:
Shuffle serving Clients over the network, from behind a reverse proxy.
_Avoid_: Server mode, hosted mode, cloud mode

**Quota**:
A Backend's usage allowance over a time window, after which it refuses further calls until the window resets.
_Avoid_: Limit, credits, budget

**Exhausted**:
The state of a Backend whose Quota is spent. It is skipped until Reset.
_Avoid_: Rate-limited, throttled, blocked, out of credits

**Unhealthy**:
The state of a Backend that recently failed to deliver or complete a call for a reason other than Quota. It is skipped for a short, growing interval, then tried again. Unlike Exhausted, it is a guess, not a known refusal.
_Avoid_: Down, tripped, dead, offline

**Reset**:
The moment an Exhausted Backend's Quota is expected back.
_Avoid_: Refill, renewal, expiry

**Backend Session ID**:
An opaque id that a Backend issues in one call's result and that a later call passes back to refer to state held by that Backend. An application-layer construct, distinct from the transport-layer MCP session.
_Avoid_: Handle, token, ref, MCP session id

**Affinity**:
The binding of a call that carries a Backend Session ID to the Backend that issued it.
_Avoid_: Stickiness, pinning
