#!/usr/bin/env bash
# `check.sh DIR KEY JOB`: DIR, restored from the cache under KEY, is what build.sh made under that key:
# DIR/KEY says KEY and every selected script has its binary. A mismatch names what is
# wrong and stops; nothing is rebuilt in its place (AGENTS.md no-fallback).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
die() { echo "::error::$*" >&2; echo "check.sh: $*" >&2; exit 1; }
[ $# = 3 ] || die "takes DIR, KEY and JOB, not: $*"
dir=$1 key=$2 job=$3
[ -f "$dir/KEY" ] && [ ! -L "$dir/KEY" ] || die "the built scripts restored at $dir have no regular KEY file"
[ "$(cat "$dir/KEY")" = "$key" ] || die "the built scripts at $dir are of key $(cat "$dir/KEY"), not $key"
rows=$("$here/bins.sh" "$job")
while read -r pkg target name; do
  [ -f "$dir/$name" ] && [ ! -L "$dir/$name" ] && [ -x "$dir/$name" ] || die "the built scripts at $dir (key $key) have no regular executable $name for $pkg/$target"
done <<< "$rows"
