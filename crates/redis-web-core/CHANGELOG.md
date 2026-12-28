# Changelog

## [0.2.0](https://github.com/elicore/redis-web/compare/redis-web-core-v0.1.0...redis-web-core-v0.2.0) (2026-12-28)


### Features

* add config benchmark comparison tool ([023344d](https://github.com/elicore/redis-web/commit/023344d32ed5f3c14eaea453851dbae6fdf25cdc))
* add hiredis-compat session bridge, crate scaffolding, tests, and docs ([ad379ac](https://github.com/elicore/redis-web/commit/ad379aca971e423c158809b01e479a3d785bb0ac))
* **config:** add support for creating Config from a values object ([5518c80](https://github.com/elicore/redis-web/commit/5518c802aac0c5a7c7fe1588397dc48db4e44537))
* split into redis-web workspace crates with compatibility layer ([96221bb](https://github.com/elicore/redis-web/commit/96221bbb87965393aaaee5f76a84a0de3f6a3ff6))


### Bug Fixes

* **acl:** enforce ACL across all transports ([0eab456](https://github.com/elicore/redis-web/commit/0eab456f160ca7b77a5864af79ffd10e02419127))
* **acl:** fail closed and validate ACL rules at startup ([d461f54](https://github.com/elicore/redis-web/commit/d461f5421eddb969e84c81812cfcb6eedc09b60e))
* **core:** bound RESP parser allocations from untrusted length headers ([0757a93](https://github.com/elicore/redis-web/commit/0757a939bfe6f1e3dc059c0a5449f3e6080656e1))
* **core:** redact secrets in config debug output ([0b30f7f](https://github.com/elicore/redis-web/commit/0b30f7f44bbd41265298e36ac3a607a2de4da921))
* **errors:** remove production unwraps and log swallowed send failures ([#66](https://github.com/elicore/redis-web/issues/66)) ([328d95f](https://github.com/elicore/redis-web/commit/328d95f6cb842e4b357d952eec15688430ca2c86))
* **http:** harden type overrides, JSONP, CSRF, and CORS defaults ([7239106](https://github.com/elicore/redis-web/commit/72391066ba070977723f2b2f68f93fb6b63a15ac))
* resolve security and maintainability audit issues ([#53](https://github.com/elicore/redis-web/issues/53)-[#69](https://github.com/elicore/redis-web/issues/69)) ([9457cb5](https://github.com/elicore/redis-web/commit/9457cb584cc547fb3e80c313cb45156a350a4da4))
* **runtime:** allow explicit WS origins, coalesce pubsub signals, silence test credential flags ([9052b29](https://github.com/elicore/redis-web/commit/9052b29aa91fefc342b5c4c07884102ef4dd2c85))
* **runtime:** harden CSRF, websocket limits, schema defaults, and CI coverage ([6bf77c1](https://github.com/elicore/redis-web/commit/6bf77c126bcd5ffd7a2c4442b1aa66fea880c2f4))
* **runtime:** lower default limits and add request timeouts ([8717ba4](https://github.com/elicore/redis-web/commit/8717ba4a83728be5146ce0b88cb5aeeb79e2ada1))
* **runtime:** map streaming gRPC limits and retry transient accepts ([c8a36e8](https://github.com/elicore/redis-web/commit/c8a36e8f9f109f79e0f04a4e6418649324694315))
* **tls:** reject unsupported Redis TLS config fields ([4be41aa](https://github.com/elicore/redis-web/commit/4be41aa2e7884ac684d65af3c160d2e559881748))
