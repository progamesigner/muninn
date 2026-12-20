#!/usr/bin/env bash
set -euo pipefail

if [[ $GITHUB_REF_TYPE == branch ]]; then
  echo "type=sha"
  exit 0
fi

# Resolve annotated tags to commits and compare stable versions numerically.
refs=$(git ls-remote origin 'refs/tags/v*')
current=$(awk -v ref="$GITHUB_REF" '$2 == ref {sha=$1} $2 == ref "^{}" {sha=$1} END {print sha}' <<< "$refs")
[[ $current == "$GITHUB_SHA" ]] || { echo "Tag moved or deleted" >&2; exit 1; }

version=${GITHUB_REF_NAME#v}
echo "type=raw,value=$version"
echo "type=sha"
[[ $version != *-* ]] || exit 0
stable=$(sed -nE 's@^.*[[:space:]]refs/tags/v((0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*))$@\1@p' <<< "$refs" | sort -V)
if [[ $version == "$(tail -1 <<< "$stable")" ]]; then echo "type=raw,value=latest"; fi
