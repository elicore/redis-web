#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

FORBIDDEN_DEPS_RE='(^| )(tonic|tonic-build|tonic-health|tonic-reflection|prost|protoc-bin-vendored|uuid) v'
ENABLED_FEATURE_RE='^redis-web-runtime feature "(compat|grpc)"$'

feature_tree() {
  cargo tree -p redis-web --edges normal,build -e features -i redis-web-runtime --prefix none "$@"
}

check_no_optional_features() {
  local features
  features="$(feature_tree "$@")"
  if printf '%s\n' "$features" | grep -Eq "$ENABLED_FEATURE_RE"; then
    return 1
  fi
  return 0
}

check_default_surface() {
  local tree
  tree="$(cargo tree -p redis-web --edges normal,build --prefix none "$@")"
  if printf '%s\n' "$tree" | grep -Eq "$FORBIDDEN_DEPS_RE"; then
    echo "default redis-web build unexpectedly includes gRPC/compat dependencies:" >&2
    printf '%s\n' "$tree" | grep -E "$FORBIDDEN_DEPS_RE" >&2
    return 1
  fi
  if ! check_no_optional_features "$@"; then
    echo "default redis-web build unexpectedly enables compat/grpc features:" >&2
    feature_tree "$@" | grep -E "$ENABLED_FEATURE_RE" >&2 || true
    return 1
  fi
  return 0
}

self_test() {
  if ! check_default_surface >/dev/null; then
    echo "self-test failed: default features were rejected" >&2
    return 1
  fi

  local feature tree
  for feature in compat grpc; do
    tree="$(feature_tree --features "$feature")"
    if ! printf '%s\n' "$tree" | grep -Eq "^redis-web-runtime feature \"${feature}\"$"; then
      echo "self-test failed: feature parser did not detect redis-web-runtime feature \"${feature}\"" >&2
      return 1
    fi
    if check_no_optional_features --features "$feature" >/dev/null 2>&1; then
      echo "self-test failed: check accepted enabled \"${feature}\" feature" >&2
      return 1
    fi
  done

  if check_no_optional_features --all-features >/dev/null 2>&1; then
    echo "self-test failed: check accepted --all-features" >&2
    return 1
  fi

  echo "self-test passed: default surface accepted; compat/grpc detection fires"
}

if [[ "${1:-}" == "--self-test" ]]; then
  self_test
else
  check_default_surface "$@"
  echo "default redis-web surface excludes compat and grpc"
fi
