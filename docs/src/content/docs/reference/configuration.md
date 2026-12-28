---
title: Configuration
description: Canonical config files, schema, compatibility keys, and examples.
---

## Canonical files

- `redis-web.json`
- `redis-web.min.json`
- `redis-web.prod.json`
- `redis-web.schema.json`

## Compatibility files (transition)

- `webdis.json`
- `webdis.prod.json`
- `webdis.schema.json`
- `webdis.legacy.json`

Compatibility keys still accepted:

- `threads` alias for `http_threads`
- `pool_size` alias for `pool_size_per_thread`

Environment variable expansion supports exact `$VARNAME` string values.

## Minimal starter config

For the first run, use `redis-web.min.json`:

```json
{
  "$schema": "./redis-web.schema.json",
  "redis_host": "127.0.0.1",
  "redis_port": 6379,
  "http_host": "127.0.0.1",
  "http_port": 7379,
  "database": 0
}
```

This starter config keeps the server local-only and leaves the advanced knobs
unset. Generate the same file with:

```bash
redis-web --write-minimal-config
```

## Transport Selection

Use `transport_mode` to match the binary you are starting.

```json
{
  "transport_mode": "rest"
}
```

Supported values:

- `rest`: use `redis-web` for the HTTP, WebSocket, and compat surface.
- `grpc`: use `redis-web-grpc` for the gRPC surface.

The transport choice now lives in the binary name, and `transport_mode` keeps
the config aligned with that choice.

## Worker and Pool Sizing

Use `runtime_worker_threads` to override the Tokio runtime worker count for
either transport mode.

```json
{
  "runtime_worker_threads": 8
}
```

Attribute reference:

- `runtime_worker_threads`
  Default: unset
  When set, redis-web passes this value to Tokio's multi-thread runtime builder.
  This affects both REST and gRPC startup paths.
- `http_threads`
  Default: `4`
  This remains the HTTP-side concurrency setting used by redis-web for sizing
  Redis pool capacity and related HTTP runtime behavior. It is not the Tokio
  runtime worker-thread count.
- `pool_size_per_thread`
  Default: `10`
  redis-web multiplies this by `http_threads` to derive total Redis pool
  capacity.

When `transport_mode` is `grpc`, REST-only settings such as `websockets`,
`default_root`, and `compat_hiredis` remain in the config for compatibility but
are inactive in `redis-web-grpc`.

## Foreground-first Startup

The main `redis-web` binary now runs in the foreground and logs to stderr by
default. Use your service manager, container runtime, or shell redirection to
daemonize or capture output if you need those behaviors.

These legacy process-manager keys are no longer accepted in config files:

- `daemonize`
- `pidfile`
- `user`
- `group`
- `logfile`
- `log_fsync`

If an older config still uses them, remove them and move that behavior into the
surrounding runtime environment instead.

## TLS to Redis

```json
{
  "ssl": {
    "enabled": true
  }
}
```

Only `ssl.enabled` is currently implemented. When `true`, redis-web connects
over `rediss://` using native-tls with the system trust store.

Custom CA bundles (`ca_cert_bundle`, `path_to_certs`), client certificates
(`client_cert`, `client_key`), and SNI overrides (`redis_sni`) are declared in
the schema for compatibility but are **not implemented**. Setting any of them to
a non-empty value is rejected at startup with a clear error instead of being
silently ignored. Leave them empty or omitted.

`ssl.enabled=true` cannot be combined with `redis_socket`; TLS does not apply
to UNIX-domain socket connections.

## gRPC Surface

Use the `grpc` block to configure the gRPC listener and optional helper
services for `redis-web-grpc`.

Cargo feature requirement: the gRPC gateway and `redis-web-grpc` binary require
building `redis-web`/`redis-web-runtime` with the `grpc` feature
(`--features grpc`; `make test_grpc` enables it for tests).

```json
{
  "transport_mode": "grpc",
  "grpc": {
    "host": "0.0.0.0",
    "port": 7379,
    "enable_health_service": true,
    "enable_reflection": false,
    "max_decoding_message_size": 16777216
  }
}
```

Attribute reference:

- `host`
  Default: `0.0.0.0`
  This is the bind address for the gRPC listener. The current runtime parses it
  as an IP address, not a hostname, so use values such as `127.0.0.1`,
  `0.0.0.0`, or `::1`.
- `port`
  Default: `7379`
  This is the listening port for the gRPC server when `transport_mode` is
  `grpc` and the `redis-web-grpc` binary is in use.
- `enable_health_service`
  Default: `true`
  Exposes the standard `grpc.health.v1.Health` service. Leave this enabled if
  you want load balancers, smoke tests, or `grpcurl` health checks to verify
  that the server is ready.
- `enable_reflection`
  Default: `false`
  Exposes gRPC server reflection. This is mainly a developer convenience for
  tools such as `grpcurl`, IDE plugins, or schema explorers. Keep it disabled
  unless you actively need service discovery.
- `max_decoding_message_size`
  Default: inherit `http_max_request_size`, then fall back to `16777216`
  bytes (16 MiB)
  Caps the size of inbound gRPC messages. Raise this when clients send large
  binary arguments or large command batches through `ExecuteStream`.
- `max_encoding_message_size`
  Default: tonic's server default
  Caps the size of outbound gRPC messages. Set this when replies can be large,
  such as `GET` of large values or array replies with many elements.

Practical guidance:

- If you only want local development access, use `127.0.0.1` for `grpc.host`.
- If you enable reflection in development, pair it with `grpcurl` for fast
  manual testing.
- If you raise `max_decoding_message_size`, consider whether large replies also
  require `max_encoding_message_size`.
- In gRPC mode, `http_host`, `http_port`, `websockets`, `default_root`, and
  `compat_hiredis` stay in the config for compatibility but are not used.

## HTTP Resource Limits and Timeouts

```json
{
  "http_max_request_size": 16777216,
  "http_request_timeout_sec": 30,
  "http_header_read_timeout_sec": 10
}
```

- `http_max_request_size` (default `16777216`, 16 MiB): maximum accepted HTTP
  request body size. It also caps the raw `/.raw` WebSocket command buffer and
  is inherited by gRPC decoding limits when `max_decoding_message_size` is
  unset. Requests exceeding the HTTP limit return `413 Payload Too Large`;
  WebSocket connections exceeding the buffer cap are closed with code `1009`.
- `http_request_timeout_sec` (minimum `1`, default `30`): maximum time to
  produce a response before returning `408 Request Timeout`. This prevents
  slow/trickled request bodies from holding handler resources indefinitely.
- `http_header_read_timeout_sec` (minimum `1`, default `10`): maximum time
  allowed to read complete HTTP request headers; slow header senders have their
  connection closed. This hyper setting also bounds idle HTTP/1.1 keep-alive
  connections while waiting for the next request, so idle keep-alive
  connections are closed after about 10 seconds by default.

## HTTP Security and CORS

HTTP responses always include `X-Content-Type-Options: nosniff`. By default
redis-web does not emit `Access-Control-Allow-Origin`; configure exact origins
to allow browser clients to read responses:

```json
{
  "cors": {
    "allowed_origins": ["https://app.example.com"]
  }
}
```

Attribute reference:

- `allowed_origins` (default `[]`)
  Exact `Origin` values allowed in `Access-Control-Allow-Origin`. An empty list
  disables CORS headers. Using `"*"` is an explicit opt-in to wildcard CORS and
  is not recommended. Whenever `allowed_origins` is non-empty, responses include
  `Vary: Origin`.

Cross-origin CSRF protection:

- A request is treated as cross-origin when `Sec-Fetch-Site` is present with any
  value other than `same-origin`/`none` (so `same-site`, `cross-site`, and
  `cross-origin` are all rejected), when `Origin` does not match the `Host`
  header, or when `Origin` is absent and `Referer` does not match `Host`.
  Comparison is host[:port]-only; TLS-terminating proxies that rewrite `Host`
  should preserve the original host header.
- Cross-origin state-changing requests are rejected with `403` unless they
  include a non-empty `X-Requested-With` header. POST/PUT command requests are
  always treated as state-changing.
- GET/HEAD requests are state-changing unless the Redis command is in the
  read-only allowlist: `BITCOUNT`, `BITPOS`, `COMMAND`, `DBSIZE`,
  `DUMP`, `ECHO`, `EXISTS`, `GEODIST`, `GEOHASH`, `GEOPOS`, `GEORADIUS_RO`,
  `GEOSEARCH`, `GET`, `GETBIT`, `GETRANGE`, `HGET`, `HGETALL`, `HEXISTS`,
  `HKEYS`, `HLEN`, `HMGET`, `HRANDFIELD`, `HSCAN`, `HSTRLEN`, `HVALS`, `INFO`,
  `KEYS`, `LASTSAVE`, `LCS`, `LINDEX`, `LLEN`, `LPOS`, `LRANGE`,
  `MGET`, `OBJECT`, `PFCOUNT`, `PING`, `PTTL`, `PUBSUB`, `RANDOMKEY`,
  `ROLE`, `SCAN`, `SCARD`, `SDIFF`, `SINTER`, `SINTERCARD`, `SISMEMBER`,
  `SMEMBERS`, `SMISMEMBER`, `SRANDMEMBER`, `SSCAN`, `STRLEN`,
  `SUNION`, `TIME`, `TOUCH`, `TTL`, `TYPE`, `XINFO`, `XLEN`, `XPENDING`,
  `XRANGE`, `XREAD`, `XREVRANGE`, `ZCARD`, `ZCOUNT`, `ZDIFF`, `ZINTER`,
  `ZLEXCOUNT`, `ZMSCORE`, `ZRANDMEMBER`, `ZRANGE`, `ZRANGEBYLEX`,
  `ZRANGEBYSCORE`, `ZRANK`, `ZREVRANGE`, `ZREVRANGEBYLEX`,
  `ZREVRANGEBYSCORE`, `ZREVRANK`, `ZSCAN`, `ZSCORE`, `ZUNION`.
- When `allowed_origins` contains `"*"`, cross-origin state-changing requests
  are rejected unconditionally, even if `X-Requested-With` is present, so
  wildcard CORS cannot be combined with a browser CSRF bypass.
- Compat state-changing endpoints (`POST /__compat/session`,
  `DELETE /__compat/session/{id}`, `POST /__compat/cmd/{id}.raw`) apply the
  same cross-origin gate.
- WebSocket upgrades (`/.json`, `/.raw`, and `/__compat/ws/{id}`) allow
  cross-origin browser clients whose `Origin` matches an entry explicitly
  listed in `cors.allowed_origins`; browsers cannot attach
  `X-Requested-With` to a WebSocket handshake. `"*"` does not authorize
  cross-origin WebSocket upgrades, and same-origin or origin-less clients
  remain allowed.

## Hiredis Compat Bridge

Use `compat_hiredis` to opt in to the session endpoints used by
hiredis-compatible clients.

Cargo feature requirement: build `redis-web`/`redis-web-runtime` with the
`compat` feature (`--features compat`; `make test_compat` enables it for tests).
A build without `compat` fails startup with `ServerBuildError::CompatFeatureDisabled`
when `compat_hiredis.enabled` is true instead of silently ignoring it.

```json
{
  "compat_hiredis": {
    "enabled": true,
    "path_prefix": "/__compat",
    "session_ttl_sec": 300,
    "max_sessions": 1024,
    "max_pipeline_commands": 256,
    "max_session_creates_per_minute": 60
  }
}
```

Current behavior:

- The bridge is disabled unless you add an explicit `compat_hiredis` section and set `"enabled": true`.
- `path_prefix` is normalized by the runtime to a leading slash and used for all compat routes.
- `session_ttl_sec` controls idle cleanup and keeps stale sessions from leaking resources.
- `max_sessions` limits concurrent active sessions.
- `max_pipeline_commands` rejects oversized pipelined payloads in one request.
- `max_session_creates_per_minute` rate-limits session creation per client IP; excess
  attempts return `429`.
- Session create/delete endpoints require ACL permission for the `SESSION` action;
  stream endpoints require `SUBSCRIBE` permission. Commands executed on a session
  are checked individually against the ACL.

For v1, transport mode selection is handled by redis-web only; direct/HTTP/ws mode
switching and richer auth controls are currently not configured through `compat_hiredis`.

## Practical `compat_hiredis` runbook

### Mount route prefix

The prefix is normalized before route registration. This means these values are all
equivalent in config:

```json
{ "compat_hiredis": { "path_prefix": "__compat" } }
```

```json
{ "compat_hiredis": { "path_prefix": "compat" } }
```

```json
{ "compat_hiredis": { "path_prefix": "/compat/" } }
```

All normalize to `/compat`.

```bash
# verify mounted session endpoint
curl -i -X POST http://127.0.0.1:7379/compat/session
```

### Hardening knobs

Use these defaults when a hard limit is desired for embedded clients.

```json
{
  "compat_hiredis": {
    "enabled": true,
    "path_prefix": "/__compat",
    "session_ttl_sec": 30,
    "max_sessions": 64,
    "max_pipeline_commands": 4,
    "max_session_creates_per_minute": 10
  }
}
```

- `session_ttl_sec`: session cleanup happens on access, not per command heartbeat.
- `max_sessions`: create will return `429` when the pool is exhausted.
- `max_pipeline_commands`: command endpoint returns `400` when the request frame count
  exceeds this limit.
- `max_session_creates_per_minute`: create will return `429` when the per-IP limit
  is exceeded.

## ACL Rules

`acl` is an ordered list evaluated from top to bottom. When `acl` is configured,
a client must match at least one rule (by `ip`, `http_basic_auth`, or both) or
commands are denied. A matching rule allows commands by default, then applies
its `disabled` and `enabled` command lists; later matching entries and rules win.
Invalid `ip` values fail config load/startup instead of being ignored.

To build an allowlist, disable everything with a catch-all rule first and then
allow specific commands or authenticated clients:

```json
"acl": [
  { "disabled": ["*"] },
  { "http_basic_auth": "user:password", "disabled": ["*"], "enabled": ["GET", "SET"] }
]
```

The same ACL engine also authorizes non-command transport actions. Compat session
create/delete check the synthetic `SESSION` action, and compat stream/websocket
endpoints check `SUBSCRIBE`. Allowlist policies that restrict Redis commands to a
finite list must include `SESSION`/`SUBSCRIBE` when those compat endpoints are enabled.

With no `acl` section, all commands are allowed for backward compatibility.

### Troubleshooting map

If commands are unexpectedly failing with `-ERR forbidden`:

- Check `acl` policy for the command name.
- Confirm client auth header is what the server expects.
- Compare to REST mode behavior; compat endpoint and regular HTTP route both share the
  same ACL engine but return command-level RESP error text.

### Test ownership

- Static field defaults and config decoding coverage: `crates/redis-web/tests/config_test.rs`
- Runtime compat route behavior: `crates/redis-web/tests/integration_hiredis_compat_test.rs`

## Examples

Canonical files (repo root):

- `redis-web.json`
- `redis-web.min.json`
- `redis-web.prod.json`

gRPC example:

- `docs/examples/config/redis-web.grpc.json`

Compatibility examples (docs only):

- `docs/examples/config/webdis.json`
- `docs/examples/config/webdis.legacy.json`
- `docs/examples/config/webdis.prod.json`

Developer workflow:

- [gRPC Development](/guides/grpc-development/)

### `webdis.json`

```json
{
  "$schema": "https://raw.githubusercontent.com/elicore/redis-web/main/webdis.schema.json",
  "redis_host": "127.0.0.1",
  "redis_port": 6379,
  "http_host": "0.0.0.0",
  "http_port": 7379,
  "http_threads": 4,
  "pool_size_per_thread": 10,
  "database": 0,
  "websockets": false,
  "http_max_request_size": 16777216,
  "http_request_timeout_sec": 30,
  "http_header_read_timeout_sec": 10,
  "verbosity": 4,
  "acl": [
    {
      "disabled": [
        "DEBUG"
      ]
    },
    {
      "http_basic_auth": "user:password",
      "enabled": [
        "DEBUG"
      ]
    }
  ]
}
```

### `webdis.legacy.json`

```json
{
  "$schema": "https://raw.githubusercontent.com/elicore/redis-web/main/webdis.schema.json",
  "redis_host": "127.0.0.1",
  "redis_port": 6379,
  "redis_auth": null,
  "http_host": "0.0.0.0",
  "http_port": 7379,
  "threads": 5,
  "pool_size": 20,
  "websockets": false,
  "database": 0,
  "acl": [
    {
      "disabled": [
        "DEBUG"
      ]
    },
    {
      "http_basic_auth": "user:password",
      "enabled": [
        "DEBUG"
      ]
    }
  ],
  "hiredis": {
    "keep_alive_sec": 15
  },
  "verbosity": 4
}
```

Runtime troubleshooting example:

```text
# mute fallback pub/sub warning from HTTP stream mode
REDIS_WEB_COMPAT_MUTE_HTTP_PUBSUB_WARNING=1
```

### `webdis.prod.json`

```json
{
  "$schema": "https://raw.githubusercontent.com/elicore/redis-web/main/webdis.schema.json",
  "redis_host": "127.0.0.1",
  "redis_port": 6379,
  "redis_auth": [
    "user",
    "password"
  ],
  "http_host": "0.0.0.0",
  "http_port": 7379,
  "http_threads": 4,
  "database": 0,
  "acl": [
    {
      "disabled": [
        "DEBUG"
      ]
    },
    {
      "http_basic_auth": "user:password",
      "enabled": [
        "DEBUG"
      ]
    }
  ],
  "hiredis": {
    "keep_alive_sec": 15
  },
  "verbosity": 3
}
```
