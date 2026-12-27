#!/usr/bin/env bash
set -euo pipefail

ROOT="${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"

mapfile -t yaml_files < <(
  find "$ROOT/.github/workflows" "$ROOT/.github/actions" \
    -type f \( -name '*.yml' -o -name '*.yaml' \) 2>/dev/null | sort
)

if [[ ${#yaml_files[@]} -eq 0 ]]; then
  echo "No workflow or composite action files found under $ROOT/.github" >&2
  exit 1
fi

if command -v ruby >/dev/null 2>&1; then
  ruby -ryaml -e 'ARGV.each { |f| YAML.parse_file(f) }' "${yaml_files[@]}"
elif command -v yq >/dev/null 2>&1; then
  for file in "${yaml_files[@]}"; do
    yq eval '.' "$file" >/dev/null
  done
elif python3 -c 'import yaml' >/dev/null 2>&1; then
  python3 - "${yaml_files[@]}" <<'PY'
import sys
import yaml

for path in sys.argv[1:]:
    with open(path, encoding="utf-8") as fh:
        yaml.safe_load(fh)
PY
else
  echo "No YAML parser found (need ruby, yq, or python3 PyYAML)" >&2
  exit 1
fi

python3 - "$ROOT" <<'PY'
from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

root = Path(sys.argv[1])
errors: list[str] = []

# Every `make <target>` invocation in CI must point at a real Makefile target.
makefile = (root / "Makefile").read_text(encoding="utf-8")
make_targets = set(re.findall(r"^([A-Za-z0-9_.-]+):", makefile, re.MULTILINE))
ci_files = sorted(
    [*(root / ".github/workflows").glob("*.yml"), *(root / ".github/actions").glob("*/action.yml")]
)
for path in ci_files:
    text = path.read_text(encoding="utf-8")
    for match in re.finditer(
        r"(?m)(?:^|[;&|(\s])(?:make|\$\(MAKE\))\s+([A-Za-z0-9_][A-Za-z0-9_.-]*)",
        text,
    ):
        target = match.group(1)
        if target not in make_targets:
            errors.append(f"{path.relative_to(root)}: unknown make target '{target}'")

# prek config_test hook must trigger on canonical redis-web config/schema files only.
with (root / "prek.toml").open("rb") as fh:
    prek = tomllib.load(fh)
hooks = [hook for repo in prek.get("repos", []) for hook in repo.get("hooks", [])]
hooks_by_id = {hook["id"]: hook for hook in hooks}
if len(hooks_by_id) != len(hooks):
    errors.append("prek.toml: duplicate hook ids")

config_hook = hooks_by_id.get("cargo-test-config")
if config_hook is None:
    errors.append("prek.toml: missing cargo-test-config hook")
else:
    pattern = config_hook.get("files", "")
    expected_matches = [
        "redis-web.json",
        "redis-web.min.json",
        "redis-web.prod.json",
        "redis-web.schema.json",
        "docs/examples/config/redis-web.grpc.json",
    ]
    expected_non_matches = [
        "webdis.json",
        "webdis.schema.json",
        "README.md",
    ]
    for candidate in expected_matches:
        if not re.search(pattern, candidate):
            errors.append(f"prek.toml: cargo-test-config trigger {pattern!r} must match {candidate}")
    for candidate in expected_non_matches:
        if re.search(pattern, candidate):
            errors.append(f"prek.toml: cargo-test-config trigger {pattern!r} must not match {candidate}")

if "cargo-check" in hooks_by_id:
    errors.append("prek.toml: redundant cargo-check hook is covered by cargo-clippy")

# The legacy CI fixture must stay deduplicated into a single canonical fixture.
ci_fixtures = sorted(path.name for path in (root / ".github/workflows").glob("*-ci.json"))
if ci_fixtures != ["redis-web-ci.json"]:
    errors.append(f".github/workflows: expected only redis-web-ci.json fixture, found {ci_fixtures}")

if errors:
    for error in errors:
        print(error, file=sys.stderr)
    sys.exit(1)

print("CI config checks passed: YAML parses, Makefile targets resolve, prek triggers are current.")
PY
