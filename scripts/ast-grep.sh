#!/usr/bin/env bash
set -euo pipefail

MIN_VERSION="0.51.1"
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$ROOT"

if ! command -v ast-grep >/dev/null 2>&1; then
    echo "error: ast-grep >= $MIN_VERSION is required (install via 'brew install ast-grep' or 'npm install -g @ast-grep/cli@$MIN_VERSION')" >&2
    exit 1
fi

raw_version="$(ast-grep --version)"
# Extract leading semver from output like "ast-grep 0.51.3"
version="$(printf '%s\n' "$raw_version" | awk '{print $2}')"
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "error: could not parse ast-grep version from '$raw_version'" >&2
    exit 1
fi

version_ge() {
    local actual="$1" min="$2"
    local a1 a2 a3 m1 m2 m3
    IFS=. read -r a1 a2 a3 <<<"$actual"
    IFS=. read -r m1 m2 m3 <<<"$min"
    (( a1 > m1 )) && return 0
    (( a1 < m1 )) && return 1
    (( a2 > m2 )) && return 0
    (( a2 < m2 )) && return 1
    (( a3 >= m3 ))
}

if ! version_ge "$version" "$MIN_VERSION"; then
    echo "error: ast-grep $version is older than required minimum $MIN_VERSION" >&2
    exit 1
fi

ast-grep test --skip-snapshot-tests

file_list="$(mktemp)"
trap 'rm -f "$file_list"' EXIT

if git -c core.fsmonitor=false rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    git -c core.fsmonitor=false ls-files -z --cached --others --exclude-standard -- '*.rs' >"$file_list"

    rs_files=()
    while IFS= read -r -d '' file; do
        if [[ -f "$file" ]]; then
            rs_files+=("$file")
        fi
    done <"$file_list"

    if (( ${#rs_files[@]} > 0 )); then
        ast-grep scan --error=unused-suppression "${rs_files[@]}"
    fi
else
    find . -path './target' -prune -o -name '*.rs' -type f -print0 >"$file_list"

    if [[ -s "$file_list" ]]; then
        xargs -0 ast-grep scan --error=unused-suppression <"$file_list"
    fi
fi
