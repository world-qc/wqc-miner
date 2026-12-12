#!/usr/bin/env bash
# Usage: check-stark-lock.sh <Cargo.lock> <stark-engine commit>
#
# Fails unless every wqc-stark-engine git source in the lockfile pins the
# given commit. wqc-core and wqc-composer read the stark-engine checkout by
# path, but wqc-node takes it from git through its Cargo.lock, so `--locked`
# builds whatever commit that lock names. A release lists one stark-engine
# commit as built from; this keeps the node's from being another.
set -euo pipefail

lock="$1"
want="$2"
if [[ ! "$want" =~ ^[0-9a-f]{40}$ ]]; then
  echo "expected a 40-hex stark-engine commit, got '$want'" >&2
  exit 2
fi

revs="$( { grep -E '^source = "git\+https://github\.com/world-qc/wqc-stark-engine(\.git)?[?#]' "$lock" || true; } \
  | sed -E 's/.*#([0-9a-f]{40})"$/\1/' | sort -u)"
if [[ -z "$revs" ]]; then
  echo "$lock takes nothing from wqc-stark-engine by git"
  exit 0
fi

bad=0
while read -r rev; do
  if [[ "$rev" != "$want" ]]; then
    echo "$lock pins wqc-stark-engine $rev, but the release is built from $want." >&2
    echo "Update it (cargo update -p wqc-sv-stark) and merge that first." >&2
    bad=1
  fi
done <<< "$revs"
if [[ "$bad" -ne 0 ]]; then
  exit 1
fi
echo "$lock pins wqc-stark-engine $want"
