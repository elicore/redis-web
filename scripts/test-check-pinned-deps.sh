#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CHECK="$ROOT/scripts/check-pinned-deps.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

SHA="$(printf 'a%.0s' {1..40})"
DIGEST="sha256:$(printf 'b%.0s' {1..64})"

write_fixture() {
  local name="$1" uses="$2" image="$3" dockerfile="$4"
  local dir="$TMP/$name"
  mkdir -p "$dir/.github/workflows" "$dir/docker"
  cat > "$dir/.github/workflows/test.yml" <<EOF
jobs:
  test:
    runs-on: ubuntu-latest
    services:
      redis:
        image: $image
    steps:
      - uses: $uses
EOF
  printf '%s\n' "$dockerfile" > "$dir/docker/Dockerfile"
}

expect_pass() {
  local dir="$TMP/$1"
  if ! "$CHECK" "$dir" >/dev/null; then
    echo "expected pass but failed: $1" >&2
    exit 1
  fi
}

expect_fail() {
  local dir="$TMP/$1"
  if "$CHECK" "$dir" >/dev/null 2>&1; then
    echo "expected failure but passed: $1" >&2
    exit 1
  fi
}

GOOD_DOCKERFILE="FROM rust:alpine3.20@$DIGEST AS chef
FROM chef AS builder
FROM alpine:3.20@$DIGEST"

write_fixture pass "actions/checkout@$SHA" "redis:8.2-alpine@$DIGEST" "$GOOD_DOCKERFILE"
write_fixture fail-action-tag "actions/checkout@v4" "redis:8.2-alpine@$DIGEST" "$GOOD_DOCKERFILE"
write_fixture fail-action-short-sha "actions/checkout@${SHA:0:7}" "redis:8.2-alpine@$DIGEST" "$GOOD_DOCKERFILE"
write_fixture fail-image-tag "actions/checkout@$SHA" "redis:8.2-alpine" "$GOOD_DOCKERFILE"
write_fixture fail-dockerfile-tag "actions/checkout@$SHA" "redis:8.2-alpine@$DIGEST" "FROM alpine:3.20"
write_fixture fail-composite-action-tag "actions/checkout@$SHA" "redis:8.2-alpine@$DIGEST" "$GOOD_DOCKERFILE"
mkdir -p "$TMP/fail-composite-action-tag/.github/actions/test"
cat > "$TMP/fail-composite-action-tag/.github/actions/test/action.yml" <<'EOF'
runs:
  using: composite
  steps:
    - uses: actions/checkout@v4
      shell: bash
      run: true
EOF

expect_pass pass
expect_fail fail-action-tag
expect_fail fail-action-short-sha
expect_fail fail-image-tag
expect_fail fail-dockerfile-tag
expect_fail fail-composite-action-tag

"$CHECK" "$ROOT" >/dev/null
echo "Pinning guard self-tests passed."
