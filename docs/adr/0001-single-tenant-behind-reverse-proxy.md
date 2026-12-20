# Single tenant; edge concerns belong to a reverse proxy

Shuffle is a personal utility serving one person's Clients, not a team tool or a hosted service. It therefore has no notion of tenants, users, or per-user Quota, and it does not implement TLS, inbound authentication, hosting, or operational tooling: in remote mode it is expected to sit behind a reverse proxy (or similar) that owns those concerns. Do not add multi-tenancy or built-in auth without revisiting this decision.
