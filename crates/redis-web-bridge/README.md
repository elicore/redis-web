# redis-web-bridge

HTTP bridge exposing the zedis-bridge `/v1/*` contract over Redis, as a separate
binary so the default `redis-web` HTTP/gRPC surfaces and dependency tree stay
unchanged.

## Contract decision (#73)

- **Pinned contract version:** zedis-bridge 0.20.0 (`ZEDIS_BRIDGE_CONTRACT` in
  `src/wire.rs`).
- **Route chosen: vendored wire types + fixtures** rather than depending on
  `zedis-connection`. Rationale: keeps the lean default workspace tree and avoids
  pulling SSH/Sentinel/cluster/SQL/graphical crates into a binary whose surface
  is the HTTP contract. The trade-off is upkeep when upstream moves; mitigate
  with the golden fixtures in `tests/fixtures/` and the scheduled drift guard
  (issue #109 / M4). The decision can be revisited: this crate only touches
  upstream types through `src/wire.rs`.

## Implemented (M1 + M2)

- `GET /v1/health`, `GET /v1/ready` (optional store probe; 2 s timeout → 503)
- `POST /v1/exec` — base64 RESP command frames, base64 RESP replies, pipelines
  with `PipelineSpec {offset, count, atomic}` framing, connection-state guard,
  danger confirmations / read-only / write-lock policy, per-account unlock
  windows (`POST|DELETE /v1/servers/{id}/unlock`), fan-out/node targeting
  (`node`, `fanout`, `fanout_nodes`, `nodes[]`)
- `POST /v1/session`, `DELETE /v1/session/{token}` — pinned connections,
  8 per account / 256 total / 10-minute idle sweep
- Server registry: `GET/POST /v1/servers`, `PUT/DELETE /v1/servers/{id}`,
  `POST /v1/servers/diagnose`, `POST /v1/servers/{id}/diagnose`,
  `POST /v1/servers/{id}/kill-script`; secrets encrypted at rest with
  `master.key` (0600) and never returned (only `secrets_set`)
- Accounts/auth: `POST /v1/login`, `POST /v1/logout`, cookie + HTTP Basic +
  Bearer token + trusted reverse-proxy header, login throttle (5 failures /
  15 min), Argon2id passwords, roles `admin`/`full`/`read_only`, per-account
  server rules (`prod-*`, `id:<id>`, `:ro`, write-wins), setup token flow,
  invitations, signup approval, admin account/invite/signup/token routes,
  audit JSONL lines (`--audit-log`)

## Not yet implemented (M3 + M4)

Watch/poll, page-data, trash, metrics/presence, audit webhooks/admin read,
static web build + `--base-path` UI routing, MCP `/v1/mcp`, SQL stores and
`import-local`/`setup-token` CLI subcommands, flag/env parity, conformance/e2e
suites, docs and drift guard. See the milestone issues.

## Local layout

State lives in `ZEDIS_CONFIG_DIR` (default `~/.config/zedis-bridge`):
`master.key`, `redis-servers.toml` (password encrypted), `accounts.json`,
`invites.json`, `signups.json`, `setup.json`, `logins.json`, `audit.jsonl` —
all written atomically with `0600` permissions.

## Running

```bash
cargo run -p redis-web-bridge -- --listen 127.0.0.1:7379 --audit-log
```

On first run the setup token is logged (`setup_token=...`) and consumed by
`POST /v1/setup` to seat the first administrator.

## Tests

```bash
cargo test -p redis-web-bridge
```

Tests use an in-memory fake backend where possible; the router flow test covers
setup → server CRUD → exec/pipeline/session → read-only → write-lock/unlock →
danger confirmation end to end.
