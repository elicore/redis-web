#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

tree="$(cargo tree -p redis-web --edges normal,build --prefix none)"
if printf '%s\n' "$tree" | grep -Eq '(^| )(tonic|tonic-build|tonic-health|tonic-reflection|prost|protoc-bin-vendored|uuid) v'; then
  echo "default redis-web build unexpectedly includes gRPC/compat dependencies:" >&2
  printf '%s\n' "$tree" | grep -E '(^| )(tonic|tonic-build|tonic-health|tonic-reflection|prost|protoc-bin-vendored|uuid) v' >&2
  exit 1
fi

features="$(cargo tree -p redis-web --edges normal,build -e features --prefix none)"
if printf '%s\n' "$features" | grep -Eq 'redis-web(-runtime)? feature "(compat|grpc)"'; then
  echo "default redis-web build unexpectedly enables compat/grpc features:" >&2
  printf '%s\n' "$features" | grep -E 'redis-web(-runtime)? feature "(compat|grpc)"' >&2
  exit 1
fi

echo "default redis-web surface excludes compat and grpc"
