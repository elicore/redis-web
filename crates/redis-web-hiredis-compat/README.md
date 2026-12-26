# redis-web-hiredis-compat

`redis-web-hiredis-compat` provides a C ABI compatibility surface for clients
that expect `hiredis` symbols.

Current status:
- Staged artifacts provide full upstream hiredis runtime behavior by building
  upstream hiredis C sources (core + async) in the harness pipeline.
- Exported symbol parity and public header API name parity are validated against
  pinned upstream hiredis in `make compat_redispy_audit`.
- redis-py/hiredis-py runtime behavior is validated in
  `make compat_redispy_test` and runtime matrix targets.

Build source selection:
- `build.rs` requires exactly one candidate source tree by default:
  `subprojects/redispy-hiredis-compat/vendor/hiredis-py/vendor/hiredis`
  (submodule) or `crates/redis-web-hiredis-compat/vendor/hiredis` (vendored).
- Zero candidates or both candidates present fail the build with a clear error;
  the build never picks a source implicitly from ambiguous checkout state.
- `REDIS_WEB_HIREDIS_SRC_DIR=/absolute/path` explicitly selects a source tree
  instead of the default candidates and fails if that tree lacks `hiredis.c`.
- The build warns with the resolved origin, path, and deterministic content
  digest of the selected tree.

Headers:
- `include/hiredis/hiredis.h`
- `include/hiredis/read.h`
- `include/hiredis/alloc.h`
- `include/hiredis/sds.h`
- `include/hiredis/async.h`
- `include/hiredis/net.h`
- `include/hiredis/sockcompat.h`
- `include/hiredis/hiredis_ssl.h`

pkg-config:
- `pkgconfig/hiredis.pc`
- `pkgconfig/redisweb-hiredis.pc`


Integration guide:
- `subprojects/redispy-hiredis-compat/USAGE.md`
  - redis-py integration flow
  - architecture diagrams
  - generic hiredis consumer integration steps
