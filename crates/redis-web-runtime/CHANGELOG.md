# Changelog

## [0.2.0](https://github.com/elicore/redis-web/compare/redis-web-runtime-v0.1.0...redis-web-runtime-v0.2.0) (2026-12-28)


### Features

* add hiredis-compat session bridge, crate scaffolding, tests, and docs ([ad379ac](https://github.com/elicore/redis-web/commit/ad379aca971e423c158809b01e479a3d785bb0ac))
* **config:** add support for creating Config from a values object ([5518c80](https://github.com/elicore/redis-web/commit/5518c802aac0c5a7c7fe1588397dc48db4e44537))
* split into redis-web workspace crates with compatibility layer ([96221bb](https://github.com/elicore/redis-web/commit/96221bbb87965393aaaee5f76a84a0de3f6a3ff6))


### Bug Fixes

* **acl:** enforce ACL across all transports ([0eab456](https://github.com/elicore/redis-web/commit/0eab456f160ca7b77a5864af79ffd10e02419127))
* **acl:** fail closed and validate ACL rules at startup ([d461f54](https://github.com/elicore/redis-web/commit/d461f5421eddb969e84c81812cfcb6eedc09b60e))
* **acl:** gate compat websocket and document ACL actions ([66611fc](https://github.com/elicore/redis-web/commit/66611fca63f920e067099fc1676718c8e3ef3827))
* **compat:** close websocket tasks on Close and oversized frames ([c02d09a](https://github.com/elicore/redis-web/commit/c02d09ac30d0fe7bb41e212a82485bd54f66b387))
* **errors:** remove production unwraps and log swallowed send failures ([#66](https://github.com/elicore/redis-web/issues/66)) ([328d95f](https://github.com/elicore/redis-web/commit/328d95f6cb842e4b357d952eec15688430ca2c86))
* **http:** close CSRF gaps for same-site, compat routes, and wildcard CORS ([cf16c22](https://github.com/elicore/redis-web/commit/cf16c2256036503ef472376092ca9df138c7b09a))
* **http:** harden type overrides, JSONP, CSRF, and CORS defaults ([7239106](https://github.com/elicore/redis-web/commit/72391066ba070977723f2b2f68f93fb6b63a15ac))
* **http:** restore extension content types on success responses ([298b722](https://github.com/elicore/redis-web/commit/298b722067c29acf4304be2cc0d729d3fb9b769c))
* **pubsub:** clean up subscriptions and replay on reconnect ([8bcd07b](https://github.com/elicore/redis-web/commit/8bcd07b9c1621c70ccf0d2dec76c3b0f22329f63))
* **pubsub:** retry failed subscribe and unsubscribe operations ([264dbfd](https://github.com/elicore/redis-web/commit/264dbfd087aea42f1840dca3ac16710e6dc1636e))
* resolve security and maintainability audit issues ([#53](https://github.com/elicore/redis-web/issues/53)-[#69](https://github.com/elicore/redis-web/issues/69)) ([9457cb5](https://github.com/elicore/redis-web/commit/9457cb584cc547fb3e80c313cb45156a350a4da4))
* **runtime:** allow explicit WS origins, coalesce pubsub signals, silence test credential flags ([9052b29](https://github.com/elicore/redis-web/commit/9052b29aa91fefc342b5c4c07884102ef4dd2c85))
* **runtime:** harden CSRF, websocket limits, schema defaults, and CI coverage ([6bf77c1](https://github.com/elicore/redis-web/commit/6bf77c126bcd5ffd7a2c4442b1aa66fea880c2f4))
* **runtime:** keep error and 304 content types out of extension mapping ([67678d1](https://github.com/elicore/redis-web/commit/67678d176707552ddcb68956e42ff3f0258b74cf))
* **runtime:** lower default limits and add request timeouts ([8717ba4](https://github.com/elicore/redis-web/commit/8717ba4a83728be5146ce0b88cb5aeeb79e2ada1))
* **runtime:** map streaming gRPC limits and retry transient accepts ([c8a36e8](https://github.com/elicore/redis-web/commit/c8a36e8f9f109f79e0f04a4e6418649324694315))
* stabilize hiredis compat session creation in CI ([1a65a60](https://github.com/elicore/redis-web/commit/1a65a60a64864a0c59aa5c2c5ce185226583ca67))
* **tls:** reject unsupported Redis TLS config fields ([4be41aa](https://github.com/elicore/redis-web/commit/4be41aa2e7884ac684d65af3c160d2e559881748))
