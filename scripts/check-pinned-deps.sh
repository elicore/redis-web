#!/usr/bin/env bash
set -euo pipefail

ROOT="${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
violations=()

check_workflows() {
  local -a search_dirs=()
  [[ -d "$ROOT/.github/workflows" ]] && search_dirs+=("$ROOT/.github/workflows")
  [[ -d "$ROOT/.github/actions" ]] && search_dirs+=("$ROOT/.github/actions")
  [[ ${#search_dirs[@]} -gt 0 ]] || return 0

  local file line_no line stripped value
  while IFS= read -r file; do
    [[ -f "$file" ]] || continue
    while IFS= read -r raw; do
      line_no="${raw%%:*}"
      line="${raw#*:}"
      stripped="${line%%#*}"
      if [[ "$stripped" =~ ^[[:space:]]*-?[[:space:]]*uses:[[:space:]]*([^[:space:]]+) ]]; then
        value="${BASH_REMATCH[1]}"
        [[ "$value" == ./* ]] && continue
        if [[ ! "$value" =~ @[0-9a-f]{40}$ ]]; then
          violations+=("${file#"$ROOT"/}:$line_no: action not pinned to a full commit SHA: $value")
        fi
      fi
      if [[ "$stripped" =~ ^[[:space:]]*image:[[:space:]]*([^[:space:]]+) ]]; then
        value="${BASH_REMATCH[1]}"
        value="${value%\"}"
        value="${value#\"}"
        [[ "$value" == *'${{'* ]] && continue
        if [[ ! "$value" =~ @sha256:[0-9a-f]{64}$ ]]; then
          violations+=("${file#"$ROOT"/}:$line_no: container image not pinned by digest: $value")
        fi
      fi
    done < <(grep -n '' "$file")
  done < <(find "${search_dirs[@]}" -type f \( -name '*.yml' -o -name '*.yaml' \) | sort)
}

check_dockerfile() {
  local file="$ROOT/docker/Dockerfile"
  [[ -f "$file" ]] || return 0

  local -a stages=()
  local line_no=0 line stripped image lower_image stage
  while IFS= read -r line || [[ -n "$line" ]]; do
    line_no=$((line_no + 1))
    stripped="${line%%#*}"
    stripped="${stripped#"${stripped%%[![:space:]]*}"}"
    [[ -z "$stripped" ]] && continue

    if [[ "${stripped^^}" =~ ^FROM[[:space:]]+ ]]; then
      read -ra tokens <<< "$stripped"
      local i=1
      while [[ $i -lt ${#tokens[@]} && "${tokens[$i]}" == --* ]]; do
        i=$((i + 1))
      done
      image="${tokens[$i]:-}"
      if [[ -z "$image" ]]; then
        violations+=("docker/Dockerfile:$line_no: FROM without image")
        continue
      fi

      lower_image="${image,,}"
      local is_stage=false
      for stage in "${stages[@]}"; do
        if [[ "$stage" == "$lower_image" ]]; then
          is_stage=true
          break
        fi
      done
      if [[ "$is_stage" != true && "$lower_image" != scratch ]] && [[ ! "$image" =~ @sha256:[0-9a-f]{64}$ ]]; then
        violations+=("docker/Dockerfile:$line_no: base image not pinned by digest: $image")
      fi

      local j=$((i + 1))
      while [[ $j -lt ${#tokens[@]} ]]; do
        if [[ "${tokens[$j]^^}" == AS && $((j + 1)) -lt ${#tokens[@]} ]]; then
          stages+=("${tokens[$((j + 1))],,}")
          break
        fi
        j=$((j + 1))
      done
    fi
  done < "$file"
}

check_workflows
check_dockerfile

if [[ ${#violations[@]} -gt 0 ]]; then
  echo "Found unpinned dependencies:" >&2
  for v in "${violations[@]}"; do
    echo "  $v" >&2
  done
  exit 1
fi

echo "Pinning guard passed: workflow/composite action uses full SHAs and container images use digests."
